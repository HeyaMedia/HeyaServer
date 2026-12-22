//! Assigning files to a movie, episode or song by hand.

use std::{collections::HashMap, time::Duration};

use heya_metadata_client::{
    Client, Read, Submission,
    api::{
        Detail, Discovery, Hints, Hit, LinkQuery, Lookup as ProviderLookup, LookupState, Record,
        Search,
    },
};

use super::{
    cache::{self, Key},
    review::year,
    *,
};
use crate::library::{
    Kind,
    assigned::{self, Choice as Assignment, Parsed, reason_text},
};
use crate::metadata::{pin, review_client};
use tokio::time::Instant;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/libraries/{id}/files",
            get_with(files, |op| {
                admin(op, "adminLibraryFiles")
                    .summary("List the files that can be assigned by hand")
                    .response::<200, Json<FilePage>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/files/matches",
            get_with(search, |op| {
                admin(op, "adminSearchFileMatches")
                    .summary("Search movies, series or albums to assign files to")
                    .response::<200, Json<Vec<Found>>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/files/matches/{record}/parts",
            get_with(parts, |op| {
                errors::<409>(
                    admin(op, "adminFileMatchParts")
                        .summary("List the seasons, episodes, editions or songs of a record")
                        .response::<200, Json<Vec<MatchPart>>>()
                        .response::<404, Json<Problem>>(),
                    &["record_pending"],
                )
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/files/assign",
            post_with(assign, |op| {
                errors::<409>(
                    admin(op, "adminAssignFiles")
                        .summary("Assign files to a movie, episodes or songs")
                        .response::<200, Json<Assigned>>()
                        .response::<404, Json<Problem>>(),
                    &["record_pending", "wrong_record_kind", "file_unavailable"],
                )
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/files/unassign",
            post_with(unassign, |op| {
                admin(op, "adminUnassignFiles")
                    .summary("Undo assignments and read the files by their names again")
                    .response::<200, Json<Unassigned>>()
                    .response::<404, Json<Problem>>()
            }),
        )
}

async fn library_kind(pool: &PgPool, id: Uuid) -> Result<Kind> {
    let kind: Kind =
        sqlx::query_scalar("SELECT kind FROM libraries WHERE id=$1 AND removed_at IS NULL")
            .bind(id)
            .fetch_one(pool)
            .await?;
    if matches!(kind, Kind::Books | Kind::Audiobooks) {
        return Err(invalid());
    }
    Ok(kind)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FileFilter {
    /// unrecognized (default), assigned or all.
    state: Option<String>,
    /// Text in the path.
    q: Option<String>,
    /// Files of this item and of what it holds. Use with state=all.
    item_id: Option<Uuid>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
struct FileItem {
    id: Uuid,
    kind: String,
    /// The title with its series and number, or with its album.
    label: String,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct FileRow {
    file_id: Uuid,
    /// Relative to the library folder.
    path: String,
    #[sqlx(skip)]
    folder: String,
    size_bytes: i64,
    duration_ms: Option<i64>,
    /// Why the file has no item, or what is wrong with it.
    reason: Option<String>,
    #[sqlx(skip)]
    reason_text: Option<String>,
    assigned: bool,
    #[sqlx(skip)]
    parsed: Parsed,
    #[sqlx(skip)]
    items: Vec<FileItem>,
    #[serde(skip)]
    total: i64,
}

#[derive(Serialize, JsonSchema)]
struct FilePage {
    total: i64,
    files: Vec<FileRow>,
}

async fn files(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(filter): Query<FileFilter>,
) -> Result<Json<FilePage>> {
    let kind = library_kind(&pool, id).await?;
    let state = filter.state.as_deref().unwrap_or("unrecognized");
    if !matches!(state, "unrecognized" | "assigned" | "all") {
        return Err(invalid());
    }
    let mut rows: Vec<FileRow> = sqlx::query_as(
        "WITH RECURSIVE tree(id) AS (
             SELECT id FROM entities WHERE id=$4 AND library_id=$1
             UNION ALL SELECT e.id FROM tree t JOIN entities e ON e.parent_id=t.id
         ), listed AS (
             SELECT f.id AS file_id,f.path,f.size_bytes,f.duration_ms,f.last_error AS reason,
                    EXISTS (SELECT FROM library_files_details d
                            WHERE d.file_id=f.id AND d.key='assigned') AS assigned,
                    EXISTS (SELECT FROM entity_files ef WHERE ef.file_id=f.id) AS linked,
                    f.inspection_pending
             FROM library_files f WHERE f.library_id=$1 AND f.class='primary' AND f.status<>'missing'
               AND ($3::text IS NULL OR strpos(lower(f.path),lower($3))>0)
               AND ($4::uuid IS NULL OR EXISTS (SELECT FROM entity_files ef JOIN tree t ON t.id=ef.entity_id
                                                WHERE ef.file_id=f.id))
         )
         SELECT file_id,path,size_bytes,duration_ms,reason,assigned,count(*) OVER() AS total
         FROM listed WHERE CASE $2
             WHEN 'unrecognized' THEN NOT linked AND (reason IS NOT NULL OR NOT inspection_pending)
             WHEN 'assigned' THEN assigned ELSE true END
         ORDER BY path,file_id LIMIT $5 OFFSET $6",
    )
    .bind(id)
    .bind(state)
    .bind(filter.q.as_deref().map(str::trim).filter(|q| !q.is_empty()))
    .bind(filter.item_id)
    .bind(limit(filter.limit))
    .bind(offset(filter.offset, None)?)
    .fetch_all(&pool)
    .await?;
    let ids: Vec<_> = rows.iter().map(|row| row.file_id).collect();
    let linked: Vec<(Uuid, Uuid, String, String)> = sqlx::query_as(
        "SELECT ef.file_id,e.id,e.kind,CASE e.kind
             WHEN 'episode' THEN concat_ws(' · ',g.display_title,
                 'S'||s.season_number||' E'||ep.episode_number,e.display_title)
             WHEN 'track' THEN concat_ws(' · ',p.display_title,
                 t.disc_number||'-'||t.track_number,e.display_title)
             ELSE concat_ws(' · ',e.display_title,e.year::text) END
         FROM entity_files ef JOIN entities e ON e.id=ef.entity_id
         LEFT JOIN entities p ON p.id=e.parent_id LEFT JOIN entities g ON g.id=p.parent_id
         LEFT JOIN tv_seasons s ON s.id=p.id LEFT JOIN tv_episodes ep ON ep.id=e.id
         LEFT JOIN music_tracks t ON t.id=e.id
         WHERE ef.file_id=ANY($1) ORDER BY ef.file_id,4",
    )
    .bind(ids)
    .fetch_all(&pool)
    .await?;
    let total = rows.first().map_or(0, |row| row.total);
    for row in &mut rows {
        row.folder = row
            .path
            .rsplit_once('/')
            .map(|(folder, _)| folder.to_owned())
            .unwrap_or_default();
        row.reason_text = row
            .reason
            .as_deref()
            .map(|code| reason_text(code).to_owned());
        row.parsed = assigned::parsed(kind, &row.path);
        row.items = linked
            .iter()
            .filter(|link| link.0 == row.file_id)
            .map(|(_, id, kind, label)| FileItem {
                id: *id,
                kind: kind.clone(),
                label: label.clone(),
            })
            .collect();
    }
    Ok(Json(FilePage { total, files: rows }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FileSearch {
    q: String,
    year: Option<i32>,
    /// The album artist, in a music library.
    artist: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct Found {
    provider_id: Uuid,
    kind: String,
    title: String,
    year: Option<i32>,
    artist: Option<String>,
    poster: Option<String>,
    runtime_minutes: Option<i32>,
    /// The item of this library that already has this record.
    item_id: Option<Uuid>,
}

fn client() -> Result<Client> {
    review_client().map_err(ApiError::unavailable)
}

fn upstream(error: heya_metadata_client::Error) -> ApiError {
    ApiError::unavailable(anyhow::Error::from(error))
}

/// The record kind that a library holds, and the local kind of the item.
fn kinds(kind: Kind) -> (&'static str, &'static str) {
    match kind {
        Kind::Movies => ("movie", "movie"),
        Kind::Tv => ("tv", "series"),
        Kind::Anime => ("anime", "series"),
        _ => ("release_group", "album"),
    }
}

/// Ask the providers when no saved record has the text. Returns what they
/// have said by `until`. The lookup goes on in the metadata service.
async fn providers(
    client: &Client,
    kind: &str,
    q: &str,
    year: Option<i32>,
    artist: Option<String>,
    until: Instant,
) -> Result<Vec<Hit>> {
    let request = ProviderLookup {
        key: Uuid::now_v7(),
        evidence: Discovery {
            kind: kind.to_owned(),
            query: Some(q.to_owned()),
            year,
            language: Some("en-US".into()),
            hints: artist.map(|artist| Hints {
                artist: Some(artist),
                ..Default::default()
            }),
            ..Default::default()
        },
        sections: Vec::new(),
        candidate: None,
        entity_id: None,
    };
    let mut hits = Vec::new();
    let answer = tokio::time::timeout_at(until, async {
        let mut result = match client.lookup(&request).await? {
            Submission::Complete(result) => result,
            Submission::Pending(receipt) => client.lookup_status(receipt.id).await?,
        };
        loop {
            hits.clone_from(&result.candidates);
            if !matches!(result.state, LookupState::Pending) {
                return Ok::<_, heya_metadata_client::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            result = client.lookup_status(result.request_id).await?;
        }
    })
    .await;
    if let Ok(Err(error)) = answer {
        return Err(upstream(error));
    }
    Ok(hits)
}

// A search answers within this time with what it has.
const SEARCH_WAIT: Duration = Duration::from_millis(4500);

async fn search(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(filter): Query<FileSearch>,
) -> Result<Json<Vec<Found>>> {
    let q = filter.q.trim();
    if q.is_empty() || q.len() > 256 || q.chars().any(char::is_control) {
        return Err(invalid());
    }
    let until = Instant::now() + SEARCH_WAIT;
    let (record_kind, item_kind) = kinds(library_kind(&pool, id).await?);
    let client = client()?;
    let request = Search {
        q: q.to_owned(),
        kind: Some(record_kind.into()),
        year: filter.year,
        limit: Some(20),
        ..Default::default()
    };
    let mut hits = match tokio::time::timeout_at(until, client.search(&request)).await {
        Ok(found) => found.map_err(upstream)?,
        Err(_) => Vec::new(),
    };
    let artist = text(filter.artist.as_deref())?;
    if hits.is_empty() || artist.is_some() {
        // Saved records are searched by title alone. Put the answers for this
        // artist first. Leave time to read the records.
        let by = until - Duration::from_millis(700);
        match providers(&client, record_kind, q, filter.year, artist, by).await {
            Ok(mut found) => {
                found.append(&mut hits);
                hits = found;
            }
            Err(error) if hits.is_empty() => return Err(error),
            Err(_) => {}
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    hits.retain(|hit| hit.id.is_some_and(|id| !id.is_nil() && seen.insert(id)));
    hits.truncate(20);
    let ids: Vec<_> = hits.iter().filter_map(|hit| hit.id).collect();
    let keys: Vec<_> = ids.iter().copied().map(Key::Record).collect();
    for key in &keys {
        cache::want(&pool, key.clone());
    }
    cache::wait(&keys, until).await;
    let local: HashMap<Uuid, Uuid> = sqlx::query_as(
        "SELECT m.provider_entity_key,e.id FROM entity_metadata m
         JOIN entities e ON e.id=m.entity_id AND e.available AND e.library_id=$1 AND e.kind=$3
         WHERE m.provider_entity_key=ANY($2)",
    )
    .bind(id)
    .bind(ids)
    .bind(item_kind)
    .fetch_all(&pool)
    .await?
    .into_iter()
    .collect();
    Ok(Json(
        hits.into_iter()
            .filter_map(|hit| {
                let provider_id = hit.id?;
                let known = cache::record(provider_id).flatten();
                let known = known.as_deref();
                Some(Found {
                    provider_id,
                    year: year(hit.date.as_deref()).or_else(|| known.and_then(|d| d.year)),
                    kind: hit.kind,
                    title: hit.title,
                    artist: hit
                        .artist
                        .or_else(|| known.and_then(|d| d.artists.first().cloned())),
                    poster: known.and_then(|d| d.poster.clone()),
                    runtime_minutes: known.and_then(|d| d.runtime),
                    item_id: local.get(&provider_id).copied(),
                })
            })
            .collect(),
    ))
}

#[derive(Deserialize, JsonSchema)]
struct RecordPath {
    id: Uuid,
    record: Uuid,
}

#[derive(Serialize, JsonSchema)]
struct MatchPart {
    /// season, episode, release or song.
    kind: &'static str,
    /// Read the parts of a season or release with this.
    provider_id: Option<Uuid>,
    title: String,
    season: Option<i32>,
    disc: Option<i32>,
    /// The season, episode or track number.
    number: Option<i32>,
    date: Option<String>,
    duration_ms: Option<i64>,
}

async fn record(client: &Client, id: Uuid) -> Result<Record> {
    match client.record(id, None, None).await {
        Ok(Read::Found { value, .. }) => Ok(value.record),
        Ok(Read::Pending(_)) => Err(conflict("record_pending")),
        Ok(_) => Err(hidden()),
        Err(error) => Err(upstream(error)),
    }
}

async fn parts(
    _: Admin,
    State(pool): State<PgPool>,
    Path(RecordPath { id, record: target }): Path<RecordPath>,
) -> Result<Json<Vec<MatchPart>>> {
    library_kind(&pool, id).await?;
    let client = client()?;
    let parent = record(&client, target).await?;
    let (kind, relations): (_, &[&str]) = match &parent.detail {
        Detail::Tv(_) | Detail::Anime(_) => ("season", &["season"]),
        Detail::Season(_) | Detail::AnimeSeason(_) => ("episode", &["episode"]),
        Detail::ReleaseGroup(_) => ("release", &["release", "store_release"]),
        Detail::Release(_) => ("song", &["track", "store_track"]),
        _ => return Err(invalid()),
    };
    let season = match &parent.detail {
        Detail::Season(season) | Detail::AnimeSeason(season) => Some(season.number),
        _ => None,
    };
    let mut parts = Vec::new();
    for relation in relations {
        let mut offset = 0;
        // Long seasons and box sets fit in five pages.
        for _ in 0..5 {
            let page = client
                .links(
                    target,
                    &LinkQuery {
                        relation: Some((*relation).into()),
                        offset: Some(offset),
                        limit: Some(100),
                        ..Default::default()
                    },
                )
                .await
                .map_err(upstream)?;
            parts.extend(page.links.into_iter().map(|link| {
                let number = link.position.or_else(|| {
                    link.track_number
                        .as_deref()
                        .and_then(|number| number.parse().ok())
                });
                MatchPart {
                    kind,
                    provider_id: link.entity_id,
                    title: link.title,
                    season: if kind == "season" { number } else { season },
                    disc: link.medium,
                    number,
                    date: link.date,
                    duration_ms: link.duration_ms,
                }
            }));
            match page.next {
                Some(next) if next > offset => offset = next,
                _ => break,
            }
        }
    }
    Ok(Json(parts))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Target {
    /// A movie, series or album that the library already has.
    item_id: Option<Uuid>,
    /// A movie, series or album record from the file match search.
    provider_id: Option<Uuid>,
    /// The album artist of a record that the library does not have.
    artist: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FileChoice {
    file_id: Uuid,
    season: Option<i32>,
    #[serde(default)]
    episodes: Vec<i32>,
    disc: Option<i32>,
    track: Option<i32>,
    /// The episode or song title, when the library has no such item yet.
    title: Option<String>,
    track_artist: Option<String>,
    /// The part of a film that spans several files.
    part: Option<i32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Assign {
    target: Target,
    files: Vec<FileChoice>,
}

#[derive(Serialize, JsonSchema)]
struct Placed {
    file_id: Uuid,
    item_id: Uuid,
}

#[derive(Serialize, JsonSchema)]
struct Assigned {
    files: Vec<Placed>,
    /// The picked record was queued for an item that did not have it.
    match_queued: bool,
}

fn text(value: Option<&str>) -> Result<Option<String>> {
    let value = value.map(str::trim).filter(|value| !value.is_empty());
    if value.is_some_and(|v| v.len() > 512 || v.chars().any(char::is_control)) {
        return Err(invalid());
    }
    Ok(value.map(str::to_owned))
}

/// An item of the library that a choice puts files in.
#[derive(sqlx::FromRow)]
struct Existing {
    id: Uuid,
    title: String,
    year: Option<i32>,
    entity_key: String,
    provider: Option<Uuid>,
    artist_key: Option<String>,
    artist: Option<String>,
}

const EXISTING: &str = "SELECT e.id,e.title,e.year,e.entity_key,m.provider_entity_key AS provider,
        p.entity_key AS artist_key,p.title AS artist
    FROM entities e LEFT JOIN entities p ON p.id=e.parent_id
    LEFT JOIN entity_metadata m ON m.entity_id=e.id
    WHERE e.library_id=$1 AND e.kind=$2";

async fn album_artist(client: &Client, id: Uuid) -> Result<Option<String>> {
    let query = LinkQuery {
        relation: Some("artist_credit".into()),
        ..Default::default()
    };
    let page = client.links(id, &query).await.map_err(upstream)?;
    Ok(page.links.into_iter().next().map(|link| link.title))
}

/// The part of a choice that all files share.
async fn top(
    pool: &PgPool,
    library: Uuid,
    kind: Kind,
    target: &Target,
) -> Result<(Assignment, Option<Uuid>)> {
    let (record_kind, item_kind) = kinds(kind);
    let existing: Option<Existing> = match (target.item_id, target.provider_id) {
        (Some(item), None) => Some(
            sqlx::query_as(sqlx::AssertSqlSafe(format!("{EXISTING} AND e.id=$3")))
                .bind(library)
                .bind(item_kind)
                .bind(item)
                .fetch_one(pool)
                .await?,
        ),
        (None, Some(provider)) => {
            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "{EXISTING} AND m.provider_entity_key=$3 ORDER BY e.available DESC,e.id LIMIT 1"
            )))
            .bind(library)
            .bind(item_kind)
            .bind(provider)
            .fetch_optional(pool)
            .await?
        }
        _ => return Err(invalid()),
    };
    if let Some(item) = existing {
        let choice = Assignment {
            title: item.title,
            year: item.year,
            album: (item_kind == "album").then(|| String::new()),
            album_artist: item.artist,
            provider: item.provider.or(target.provider_id),
            anchor: assigned::Anchor {
                artist: item.artist_key,
                top: Some(item.entity_key),
                ..Default::default()
            },
            ..Default::default()
        };
        return Ok((choice, Some(item.id)));
    }
    let provider = target.provider_id.ok_or_else(invalid)?;
    let client = client()?;
    let found = record(&client, provider).await?;
    let fits = match &found.detail {
        Detail::Movie(_) => record_kind == "movie",
        Detail::Tv(_) => record_kind == "tv",
        Detail::Anime(_) => record_kind == "anime",
        Detail::ReleaseGroup(_) | Detail::Release(_) => item_kind == "album",
        _ => false,
    };
    if !fits {
        return Err(conflict("wrong_record_kind"));
    }
    let release = matches!(found.detail, Detail::Release(_));
    let ids = found
        .ids
        .iter()
        .filter_map(|(key, value)| {
            let name = match (item_kind, key.as_str()) {
                ("album", "musicbrainz") if release => "musicbrainz_album",
                ("album", "musicbrainz") => "musicbrainz_release_group",
                ("album", "apple") => "itunes_album",
                ("movie" | "series", "tmdb" | "imdb" | "tvdb" | "tvmaze" | "anidb") => key,
                _ => return None,
            };
            Some((name.to_owned(), value.clone()))
        })
        .collect();
    let mut choice = Assignment {
        title: found.title.clone(),
        year: year(found.date.as_deref()),
        ids,
        provider: Some(provider),
        ..Default::default()
    };
    if item_kind == "album" {
        let artist = match text(target.artist.as_deref())? {
            Some(artist) => artist,
            None => album_artist(&client, provider).await?.ok_or_else(invalid)?,
        };
        choice.album = Some(found.title);
        choice.album_artist = Some(artist);
    }
    Ok((choice, None))
}

/// The part of a choice that differs between files.
async fn leaf(
    pool: &PgPool,
    kind: Kind,
    item: Option<Uuid>,
    mut choice: Assignment,
    file: &FileChoice,
    path: &str,
) -> Result<Assignment> {
    let title = text(file.title.as_deref())?;
    match kind {
        Kind::Movies => {
            choice.part = file.part.filter(|part| *part > 0);
        }
        Kind::Tv | Kind::Anime => {
            let season = file
                .season
                .filter(|n| (0..=9999).contains(n))
                .ok_or_else(invalid)?;
            if file.episodes.is_empty()
                || file.episodes.len() > 100
                || file.episodes.iter().any(|n| !(0..=99999).contains(n))
            {
                return Err(invalid());
            }
            choice.season = Some(season);
            choice.episodes.clone_from(&file.episodes);
            choice.episode_title = title;
            let found: Option<(Uuid, String)> = sqlx::query_as(
                "SELECT e.id,e.entity_key FROM entities e JOIN tv_seasons s ON s.id=e.id
                 WHERE e.parent_id=$1 AND s.season_number=$2
                 ORDER BY e.available DESC,e.id LIMIT 1",
            )
            .bind(item)
            .bind(season)
            .fetch_optional(pool)
            .await?;
            if let Some((season, key)) = found {
                choice.anchor.season = Some(key);
                if let [number] = file.episodes[..] {
                    let found: Option<(String, String)> = sqlx::query_as(
                        "SELECT e.entity_key,e.title FROM entities e JOIN tv_episodes t ON t.id=e.id
                         WHERE e.parent_id=$1 AND t.episode_number=$2
                         ORDER BY e.available DESC,e.id LIMIT 1",
                    )
                    .bind(season)
                    .bind(number)
                    .fetch_optional(pool)
                    .await?;
                    if let Some((key, name)) = found {
                        choice.anchor.leaf = Some(key);
                        choice.episode_title = Some(name);
                    }
                }
            }
        }
        _ => {
            let disc = file.disc.unwrap_or(1);
            let number = file.track.filter(|n| *n > 0).ok_or_else(invalid)?;
            if disc < 1 {
                return Err(invalid());
            }
            let album = choice.title.clone();
            choice.album = Some(album);
            choice.disc = Some(disc);
            choice.track = Some(number);
            choice.track_artist = text(file.track_artist.as_deref())?;
            let found: Option<(String, String)> = sqlx::query_as(
                "SELECT e.entity_key,e.title FROM entities e JOIN music_tracks t ON t.id=e.id
                 WHERE e.parent_id=$1 AND t.disc_number=$2 AND t.track_number=$3
                 ORDER BY e.available DESC,e.id LIMIT 1",
            )
            .bind(item)
            .bind(disc)
            .bind(number)
            .fetch_optional(pool)
            .await?;
            let stem = path
                .rsplit('/')
                .next()
                .and_then(|name| name.rsplit_once('.'))
                .map_or(path, |(stem, _)| stem);
            choice.title = match found {
                Some((key, name)) => {
                    choice.anchor.leaf = Some(key);
                    name
                }
                None => title.unwrap_or_else(|| stem.to_owned()),
            };
        }
    }
    Ok(choice)
}

async fn assign(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Assign>,
) -> Result<Json<Assigned>> {
    let kind = library_kind(&pool, id).await?;
    let ids: Vec<_> = input.files.iter().map(|file| file.file_id).collect();
    let unique: std::collections::BTreeSet<_> = ids.iter().collect();
    if ids.is_empty() || ids.len() > 200 || unique.len() != ids.len() {
        return Err(invalid());
    }
    let paths: HashMap<Uuid, String> = sqlx::query_as(
        "SELECT id,path FROM library_files
         WHERE library_id=$1 AND id=ANY($2) AND class='primary' AND status<>'missing'",
    )
    .bind(id)
    .bind(&ids)
    .fetch_all(&pool)
    .await?
    .into_iter()
    .collect();
    if paths.len() != ids.len() || !paths.values().all(|path| assigned::assignable(kind, path)) {
        return Err(conflict("file_unavailable"));
    }
    let (shared, item) = top(&pool, id, kind, &input.target).await?;
    let provider = shared.provider;
    let mut choices = Vec::with_capacity(ids.len());
    for file in &input.files {
        let choice = leaf(
            &pool,
            kind,
            item,
            shared.clone(),
            file,
            &paths[&file.file_id],
        )
        .await?;
        choices.push((file.file_id, choice));
    }

    let mut tx = pool.begin().await?;
    assigned::assign(&mut tx, id, &choices)
        .await
        .map_err(ApiError::unavailable)?;
    let placed: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT DISTINCT ON (file_id) file_id,entity_id FROM entity_files
         WHERE file_id=ANY($1) ORDER BY file_id,entity_id",
    )
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await?;
    let mut match_queued = false;
    if let Some(provider) = provider
        && library_enabled(&mut tx, id).await?
    {
        let tops: Vec<Uuid> = sqlx::query_scalar(
            "WITH RECURSIVE lineage(id) AS (
                 SELECT entity_id FROM entity_files WHERE file_id=ANY($1)
                 UNION
                 SELECT e.parent_id FROM lineage l JOIN entities e ON e.id=l.id
                 WHERE e.parent_id IS NOT NULL
             )
             SELECT e.id FROM lineage l JOIN entities e ON e.id=l.id WHERE e.kind=$2",
        )
        .bind(&ids)
        .bind(kinds(kind).1)
        .fetch_all(&mut *tx)
        .await?;
        if let [top] = tops[..] {
            match_queued = pin(&mut tx, top, provider).await?;
        }
    }
    for file in &ids {
        audit(&mut tx, &actor, "library.file_assigned", file).await?;
    }
    tx.commit().await?;
    Ok(Json(Assigned {
        files: placed
            .into_iter()
            .map(|(file_id, item_id)| Placed { file_id, item_id })
            .collect(),
        match_queued,
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Unassign {
    file_ids: Vec<Uuid>,
}

#[derive(Serialize, JsonSchema)]
struct Unassigned {
    /// The files that had an assignment.
    file_ids: Vec<Uuid>,
}

async fn unassign(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Unassign>,
) -> Result<Json<Unassigned>> {
    library_kind(&pool, id).await?;
    if input.file_ids.is_empty() || input.file_ids.len() > 200 {
        return Err(invalid());
    }
    let mut tx = pool.begin().await?;
    let file_ids = assigned::unassign(&mut tx, id, &input.file_ids)
        .await
        .map_err(ApiError::unavailable)?;
    for file in &file_ids {
        audit(&mut tx, &actor, "library.file_unassigned", file).await?;
    }
    tx.commit().await?;
    Ok(Json(Unassigned { file_ids }))
}
