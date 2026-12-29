//! Everything in one library, file by file, for a program that keeps its own
//! list, such as HeyArr. Read from the database only: no file is opened.

use std::collections::HashMap;

use super::*;

#[derive(Serialize, JsonSchema)]
struct InventoryPage {
    /// In an order that never changes. Missing files are left out.
    files: Vec<InventoryFile>,
    /// Ask again with this as `after`. None at the end.
    next: Option<Uuid>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct InventoryFile {
    id: Uuid,
    /// The folder of the library, as `adminLibraries` lists it.
    path_id: Uuid,
    /// Below that folder.
    path: String,
    size_bytes: i64,
    modified_at: crate::Timestamp,
    /// When it came into the library, if that is known.
    added_at: Option<crate::Timestamp>,
    /// `ok`, `error` or `encrypted`.
    state: String,
    /// Whether the file was looked into. Without that, nothing below is known.
    read: bool,
    duration_ms: Option<i64>,
    video_codec: Option<String>,
    audio_codec: Option<String>,
    width: Option<i32>,
    height: Option<i32>,
    hdr: bool,
    /// The languages of its tracks in their order.
    audio: Vec<String>,
    subtitles: Vec<String>,
    /// What the file holds. Empty while nobody knows.
    #[sqlx(skip)]
    items: Vec<InventoryItem>,
}

/// A movie, or one episode of a series, one song of an album, one part of a book.
#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct InventoryItem {
    #[serde(skip)]
    file_id: Uuid,
    id: Uuid,
    /// The movie, series, album or book itself.
    title_id: Uuid,
    kind: String,
    title: String,
    /// Of an album.
    artist: Option<String>,
    release_date: Option<chrono::NaiveDate>,
    year: Option<i32>,
    /// The record of the title at heya.media.
    record: Option<Uuid>,
    /// The numbers of the title at other places, as they stand there. An album
    /// has the one of its release group.
    tmdb: Option<String>,
    tvdb: Option<String>,
    musicbrainz: Option<String>,
    /// Of the match of the title, such as `ready` or `no_match`.
    match_state: Option<String>,
    season: Option<i32>,
    /// Of the episode or the song.
    number: Option<i32>,
    disc: Option<i32>,
    /// The name of the episode or the song.
    name: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct InventoryQuery {
    library_id: Uuid,
    after: Option<Uuid>,
    /// Up to 2000. Usually 1000.
    limit: Option<i64>,
}

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/inventory",
        get_with(read, |op| {
            admin(op, "adminInventory")
                .summary("Read all files of a library with what they hold")
                .description("Page after page, for a program that keeps its own list. Each page costs the same, however far one is.")
                .response::<200, Json<InventoryPage>>()
        }),
    )
}

async fn read(
    _: Admin,
    State(pool): State<PgPool>,
    Query(query): Query<InventoryQuery>,
) -> Result<Json<InventoryPage>> {
    let limit = query.limit.unwrap_or(1000).clamp(1, 2000);
    // The page of files comes first and alone, so that nothing else decides
    // how it is read.
    let mut files: Vec<InventoryFile> = sqlx::query_as(
        "WITH page AS MATERIALIZED (
             SELECT f.* FROM library_files f JOIN libraries l ON l.id=f.library_id
             WHERE f.library_id=$1 AND f.id>$2 AND f.class='primary' AND f.status<>'missing'
                 AND l.removed_at IS NULL
             ORDER BY f.id LIMIT $3)
         SELECT p.id,p.library_path_id AS path_id,p.path,p.size_bytes,p.modified_at,
             coalesce(p.arrived_at,p.created_at) AS added_at,p.status AS state,
             p.probed_at IS NOT NULL AS read,p.duration_ms,
             s.video_codec,s.audio_codec,s.width,s.height,coalesce(s.hdr,false) AS hdr,
             coalesce(s.audio,'{}') AS audio,coalesce(s.subtitles,'{}') AS subtitles
         FROM page p CROSS JOIN LATERAL (
             SELECT (array_agg(codec ORDER BY stream_index) FILTER (WHERE kind='video'))[1]
                     AS video_codec,
                 (array_agg(codec ORDER BY stream_index) FILTER (WHERE kind='audio'))[1]
                     AS audio_codec,
                 max(width) FILTER (WHERE kind='video') AS width,
                 max(height) FILTER (WHERE kind='video') AS height,bool_or(hdr) AS hdr,
                 array_agg(language ORDER BY stream_index)
                     FILTER (WHERE kind='audio' AND language IS NOT NULL) AS audio,
                 array_agg(language ORDER BY source,stream_index)
                     FILTER (WHERE kind='subtitle' AND language IS NOT NULL) AS subtitles
             FROM file_streams WHERE file_id=p.id) s
         ORDER BY p.id",
    )
    .bind(query.library_id)
    .bind(query.after.unwrap_or(Uuid::nil()))
    .bind(limit)
    .fetch_all(&pool)
    .await?;
    let ids: Vec<Uuid> = files.iter().map(|file| file.id).collect();
    let next = ids
        .last()
        .copied()
        .filter(|_| i64::try_from(ids.len()).is_ok_and(|n| n == limit));
    let items: Vec<InventoryItem> = sqlx::query_as(
        "SELECT ef.file_id,e.id,t.id AS title_id,t.kind,t.display_title AS title,
             CASE WHEN t.kind='album' THEN a.display_title END AS artist,t.release_date,t.year,
             m.provider_entity_key AS record,m.match_state,n.tmdb,n.tvdb,n.musicbrainz,
             s.season_number AS season,
             coalesce(ep.episode_number,mt.track_number) AS number,mt.disc_number AS disc,
             CASE WHEN t.id<>e.id THEN e.display_title END AS name
         FROM entity_files ef JOIN entities e ON e.id=ef.entity_id
         LEFT JOIN entities up ON up.id=e.parent_id
         JOIN entities t ON t.id=CASE e.kind WHEN 'episode' THEN up.parent_id
             WHEN 'track' THEN up.id ELSE e.id END
         LEFT JOIN entities a ON a.id=t.parent_id
         LEFT JOIN entity_metadata m ON m.entity_id=t.id
         LEFT JOIN entity_specs ep ON ep.kind='episode' AND ep.id=e.id LEFT JOIN entity_specs s ON s.kind='season' AND s.id=up.id
         LEFT JOIN entity_specs mt ON mt.kind='track' AND mt.id=e.id
         CROSS JOIN LATERAL (SELECT min(value) FILTER (WHERE key='tmdb') AS tmdb,
                 min(value) FILTER (WHERE key='tvdb') AS tvdb,
                 min(value) FILTER (WHERE key='musicbrainz') AS musicbrainz
             FROM entity_fields
             WHERE field_type='detail' AND entity_id=t.id AND ordinal=0 AND key IN ('tmdb','tvdb','musicbrainz')) n
         WHERE ef.file_id=ANY($1)
         ORDER BY ef.file_id,s.season_number,mt.disc_number,number,e.id",
    )
    .bind(&ids)
    .fetch_all(&pool)
    .await?;
    let places: HashMap<Uuid, usize> = ids.into_iter().zip(0..).collect();
    for item in items {
        if let Some(at) = places.get(&item.file_id) {
            files[*at].items.push(item);
        }
    }
    Ok(Json(InventoryPage { files, next }))
}
