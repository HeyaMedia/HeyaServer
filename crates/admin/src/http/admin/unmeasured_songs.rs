//! The songs whose file is damaged, found while their sound was measured. The
//! list only reads.

use super::*;
use chrono::{DateTime, Utc};

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/libraries/{id}/unmeasured-songs",
        get_with(list, |op| {
            errors::<404>(admin(op, "adminUnmeasuredSongs"), &["not_found"])
                .summary("List songs whose sound could not be measured because the file is damaged")
                .description(
                    "Songs of silence and very short ones are not listed. A song leaves the list when its file changes.",
                )
                .response::<200, Json<UnmeasuredSongs>>()
        }),
    )
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "UnmeasuredSongsPage")]
struct Page {
    offset: Option<i64>,
    /// Defaults to 50. Maximum 200.
    limit: Option<i64>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct UnmeasuredSong {
    /// The song. Null for a file that belongs to none.
    id: Option<Uuid>,
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    album_id: Option<Uuid>,
    file_id: Uuid,
    library_path_id: Uuid,
    path: String,
    /// `partly`: some of the song decodes. `unreadable`: too little to measure.
    #[schemars(extend("enum" = ["partly", "unreadable"]))]
    result: String,
    /// Sound that decodes, out of the first ten minutes.
    decoded_ms: i64,
    /// Length that the file states.
    duration_ms: Option<i64>,
    /// The words of FFmpeg, in English.
    reason: Option<String>,
    noted_at: DateTime<Utc>,
}

#[derive(Serialize, JsonSchema)]
struct UnmeasuredSongs {
    total: i64,
    songs: Vec<UnmeasuredSong>,
}

async fn list(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(page): Query<Page>,
) -> Result<Json<UnmeasuredSongs>> {
    let found: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM libraries WHERE id=$1 AND removed_at IS NULL)",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    if !found {
        return Err(hidden());
    }
    let total = sqlx::query_scalar(
        "SELECT count(*) FROM steps u
         JOIN library_files f ON f.id=u.file_id AND f.content_stamp=u.stamp AND f.status='ok'
         WHERE u.family='diagnosis' AND f.library_id=$1 AND u.result IN ('partly','unreadable')",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    let songs = sqlx::query_as(
        "SELECT t.id,t.title,t.artist,t.album,t.album_id,f.id AS file_id,f.library_path_id,f.path,
                u.result,u.decoded_ms,f.duration_ms,u.reason,u.done_at AS noted_at
         FROM steps u
         JOIN library_files f ON f.id=u.file_id AND f.content_stamp=u.stamp AND f.status='ok'
         LEFT JOIN LATERAL (
             SELECT e.id,coalesce(e.display_title,e.title) AS title,
                 coalesce(g.display_title,g.title) AS artist,
                 coalesce(a.display_title,a.title) AS album,a.id AS album_id
             FROM entity_files x JOIN entities e ON e.id=x.entity_id AND e.kind='track'
             LEFT JOIN entities a ON a.id=e.parent_id LEFT JOIN entities g ON g.id=a.parent_id
             WHERE x.file_id=f.id ORDER BY e.id LIMIT 1) t ON true
         WHERE u.family='diagnosis' AND f.library_id=$1 AND u.result IN ('partly','unreadable')
         ORDER BY t.artist NULLS LAST,t.album,f.path,f.id OFFSET $2 LIMIT $3",
    )
    .bind(id)
    .bind(offset(page.offset, None)?)
    .bind(limit(page.limit))
    .fetch_all(&pool)
    .await?;
    Ok(Json(UnmeasuredSongs { total, songs }))
}
