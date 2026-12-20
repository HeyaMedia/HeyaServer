//! Only granted libraries are visible. Never serialize a local filesystem path.
mod artwork;
pub(crate) use artwork::sweep as sweep_artwork;
mod display;
pub(in crate::http) use display::audio_label;
mod lyrics;
use aide::{
    OperationInput,
    axum::{
        ApiRouter,
        routing::{delete_with, get_with, post_with, put_with},
    },
    transform::TransformOperation,
};
use axum::{
    Json,
    extract::{FromRequestParts, Path, Query, State},
    http::{StatusCode, header, request::Parts},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::{ApiError, Problem, files};
use crate::account;

pub(super) fn unauthorized() -> ApiError {
    ApiError::new(StatusCode::UNAUTHORIZED, "invalid_session")
}
pub(super) fn hidden() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found")
}
fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_input")
}

pub(super) struct Session {
    pub id: Uuid,
    pub user: Uuid,
    pub admin: bool,
    pub username: String,
    pub digest: Vec<u8>,
}
#[derive(Deserialize, JsonSchema)]
pub(super) struct Identity {
    pub id: Uuid,
}
impl OperationInput for Session {}
impl FromRequestParts<PgPool> for Session {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, pool: &PgPool) -> Result<Self, ApiError> {
        let (scheme, token) = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split_once(' '))
            .ok_or_else(unauthorized)?;
        if !scheme.eq_ignore_ascii_case("bearer") || token.len() != 64 {
            return Err(unauthorized());
        }
        let digest = account::digest(token);
        let (id, user, admin, username) = sqlx::query_as(
            "SELECT s.id,s.account_id,a.is_admin,a.username FROM login_session s JOIN account a ON a.id=s.account_id
            WHERE digest=$1 AND a.enabled AND s.expires_at>now()",
        )
        .bind(&digest)
        .fetch_optional(pool)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(unauthorized)?;
        Ok(Self {
            id,
            user,
            admin,
            username,
            digest,
        })
    }
}

pub(super) fn protected(op: TransformOperation<'_>) -> TransformOperation<'_> {
    op.security_requirement("session")
        .response::<401, Json<Problem>>()
        .response::<404, Json<Problem>>()
}

#[derive(Serialize, JsonSchema)]
struct Profile {
    id: Uuid,
    username: String,
    admin: bool,
}

async fn profile(session: Session) -> Json<Profile> {
    Json(Profile {
        id: session.user,
        username: session.username,
        admin: session.admin,
    })
}

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().merge(browse::routes()).merge(artwork::routes())
        .api_route("/v1/sessions",post_with(login,|op|{
            use super::admin::errors;
            let op=errors::<400>(op,&["invalid_input"]);
            let op=errors::<401>(op,&["invalid_credentials"]);
            let op=errors::<429>(op,&["busy"]);
            errors::<503>(op,&["service_unavailable"]).id("login").tag("Sessions").summary("Sign in for 30 days").response::<200,Json<Login>>()
        }))
        .api_route("/v1/sessions/current",get_with(profile,|op|protected(op).id("currentSession").tag("Sessions")
            .summary("Identify the signed-in user and server role").response::<200,Json<Profile>>()))
        .api_route("/v1/sessions/current",delete_with(logout,|op|protected(op).id("logout").tag("Sessions")
            .summary("Revoke this session and its file tickets").response::<204,()>()))
        .api_route("/v1/libraries",get_with(libraries,|op|protected(op).id("libraries").tag("Library")
            .summary("List libraries this user can read").response::<200,Json<Vec<Library>>>()))
        .api_route("/v1/items",get_with(items,|op|protected(op).id("items").tag("Library")
            .summary("Browse roots or children and search accessible items").response::<200,Json<Vec<Item>>>()))
        .api_route("/v1/items/{id}",get_with(detail,|op|protected(op).id("item").tag("Library")
            .summary("Get an item, its metadata and playback sources").response::<200,Json<Detail>>()))
        .api_route("/v1/items/{id}/lyrics",get_with(lyrics::read,|op|protected(op).id("trackLyrics").tag("Playback")
            .summary("Read scanned local lyrics for a granted track")
            .response::<200,Json<Vec<lyrics::LyricLine>>>().response::<409,Json<Problem>>().response::<422,Json<Problem>>()))
        .api_route("/v1/items/{id}/chapters",get_with(reading::chapters,|op|protected(op).id("audiobookChapters").tag("Library")
            .summary("Read a page of audiobook chapters and account progress")
            .response::<200,Json<reading::ChapterPage>>().response::<404,Json<Problem>>()))
        .api_route("/v1/items/{id}/progress",put_with(progress::save,|op|protected(op).id("progress").tag("Playback")
            .summary("Save the current user's playback or reading position").response::<200,Json<Item>>().response::<204,()>().response::<400,Json<Problem>>()))
        .api_route("/v1/files/{id}/artwork",get_with(files::artwork,|op|protected(op).id("localArtwork").tag("Library")
            .summary("Read an image from a granted library").response::<200,axum::body::Bytes>()))
        .api_route("/v1/files/{id}/ticket",post_with(files::ticket,|op|protected(op).id("ticket").tag("Playback")
            .summary("Create a URL for a player that cannot set authorization headers").response::<200,Json<files::Ticket>>()))
        .api_route("/v1/files/{id}/content",get_with(files::content,|op|protected(op).id("content").tag("Playback")
            .summary("Stream a local file or a single byte range")
            .description("Send a bearer token or a file ticket. GET and HEAD support the Range header.")
            .response::<200,axum::body::Bytes>().response::<206,axum::body::Bytes>()
            .response::<409,Json<Problem>>().response::<416,()>()))
}

#[derive(Deserialize, JsonSchema)]
struct Credentials {
    /// User-facing client label. Omit for an unnamed device. Maximum 80 characters.
    client_name: Option<String>,
    username: String,
    password: String,
}
#[derive(Serialize, JsonSchema)]
struct Login {
    token: String,
}

async fn login(
    State(pool): State<PgPool>,
    Json(input): Json<Credentials>,
) -> Result<Json<Login>, ApiError> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let _slot = SLOTS
        .try_acquire()
        .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy"))?;
    if input.client_name.as_ref().is_some_and(|s| {
        s.trim() != s || s.is_empty() || s.chars().count() > 80 || s.chars().any(char::is_control)
    }) {
        return Err(invalid());
    }
    let token = account::login(&pool, &input.username, input.password, input.client_name)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "invalid_credentials"))?;
    Ok(Json(Login { token }))
}

async fn logout(session: Session, State(pool): State<PgPool>) -> Result<StatusCode, ApiError> {
    sqlx::query("DELETE FROM login_session WHERE digest=$1")
        .bind(session.digest)
        .execute(&pool)
        .await
        .map_err(ApiError::unavailable)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Library {
    id: Uuid,
    name: String,
    kind: String,
    roots: i64,
}

async fn libraries(
    session: Session,
    State(pool): State<PgPool>,
) -> Result<Json<Vec<Library>>, ApiError> {
    sqlx::query_as("SELECT l.id,l.name,l.kind,count(i.id) roots FROM library_access g JOIN library l ON l.id=g.library_id
        LEFT JOIN media_item i ON i.library_id=l.id AND i.parent_id IS NULL AND i.available
        WHERE g.account_id=$1 GROUP BY l.id ORDER BY l.name")
        .bind(session.user).fetch_all(&pool).await.map(Json).map_err(ApiError::unavailable)
}

#[derive(Deserialize, JsonSchema, Default)]
struct Filter {
    /// Include all levels and compact playback sources for native catalog browsing.
    flat: Option<bool>,
    library_id: Option<Uuid>,
    parent_id: Option<Uuid>,
    kind: Option<String>,
    /// Case-insensitive title and creator search, including children.
    q: Option<String>,
    /// Only unfinished items with saved progress.
    continuing: Option<bool>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(in crate::http) struct Item {
    #[serde(flatten)]
    #[sqlx(skip)]
    display: display::Display,
    /// Use album gain and keep track boundaries in this album sequence.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    album_playback: bool,
    progress_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    play_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_played_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    added_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    viewed_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_rating: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolution: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    hdr: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    dolby_vision: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    hdr10_plus: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    atmos: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    watch_state: Option<String>,
    #[sqlx(skip)]
    progress_fraction: Option<f64>,
    #[sqlx(skip)]
    pub(in crate::http) resume_position: Option<i64>,
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_id: Option<Uuid>,
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    next_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    season: Option<i32>,
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    total_count: Option<i64>,
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    watched_count: Option<i64>,
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    started_count: Option<i64>,
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<progress::NextItem>,
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    locator: Option<reading::Locator>,
    #[serde(skip)]
    reading_state: Option<sqlx::types::Json<reading::ReadingState>>,
    id: Uuid,
    library_id: Uuid,
    parent_id: Option<Uuid>,
    kind: String,
    title: String,
    creator: Option<String>,
    year: Option<i32>,
    disc: Option<i32>,
    number: Option<i32>,
    children: i64,
    position: Option<i64>,
    continue_hidden: bool,
    unit: Option<String>,
    finished: Option<bool>,
    metadata_state: Option<String>,
    parent_title: Option<String>,
    series_title: Option<String>,
    /// Length of the first usable source or the known runtime.
    duration_ms: Option<i64>,
    /// Whether a media item has a non-retired, successfully inspected source.
    playable: Option<bool>,
}

macro_rules! visible {
    ($filter:literal) => {concat!("SELECT i.id,i.library_id,i.parent_id,i.kind,
    coalesce(nullif(m.local_edits->>'title',''),i.title) title,i.creator,i.year,i.disc,i.number,
    CASE WHEN i.kind IN ('artist','album','tv','anime','season') THEN
        (SELECT count(*) FROM media_item child WHERE child.parent_id=i.id AND child.available) ELSE 0 END children,
    p.position,p.unit,coalesce(p.continue_hidden,false) AS continue_hidden,
    p.finished,CASE WHEN i.kind='episode' THEN parent.number END AS season,
    p.updated_at AS progress_at,m.state metadata_state,
    CASE WHEN i.kind='track' THEN coalesce((p.reading_state#>>'{music,play_count}')::bigint,0) END AS play_count,
    CASE WHEN i.kind='track' THEN (p.reading_state#>>'{music,last_played_at}')::timestamptz END AS last_played_at,
    b.added_at,b.content_rating,b.resolution::text||'p' resolution,
    coalesce(b.hdr,false) hdr,coalesce(b.dolby_vision,false) dolby_vision,
    coalesce(b.hdr10_plus,false) hdr10_plus,coalesce(b.atmos,false) atmos,
    CASE WHEN i.kind IN ('book','audiobook') THEN p.reading_state END AS reading_state,
    CASE WHEN p.finished OR p.position>0 OR p.reading_state->'active'='true'::jsonb THEN p.updated_at END viewed_at,
    CASE WHEN i.kind IN ('movie','tv','anime','episode','book','audiobook','track') THEN
      CASE WHEN p.finished THEN 'watched'
           WHEN p.position>0 OR p.reading_state->'active'='true'::jsonb THEN 'in_progress'
           ELSE 'unwatched' END
    END AS watch_state,
    coalesce(nullif(pm.local_edits->>'title',''),parent.title) parent_title,
    coalesce(nullif(sm.local_edits->>'title',''),series.title) series_title,
    coalesce(CASE WHEN i.kind IN ('track','audiobook','movie','episode') THEN (
      SELECT CASE WHEN f.probe#>>'{format,duration}' ~ '^[0-9]{1,9}([.][0-9]+)?$'
          THEN round((f.probe#>>'{format,duration}')::numeric*1000)::bigint END
      FROM media_source s JOIN library_file f ON f.id=s.file_id
      WHERE s.item_id=i.id AND f.missing_since IS NULL AND NOT f.retired
        AND NOT (f.probe ? 'error') AND f.probe->>'encrypted' IS DISTINCT FROM 'true'
      ORDER BY s.position,f.id LIMIT 1
    ) END,b.duration_ms,b.runtime_ms) AS duration_ms,
    CASE WHEN i.kind IN ('track','audiobook','movie','episode') THEN EXISTS(
      SELECT FROM media_source s JOIN library_file f ON f.id=s.file_id
      WHERE s.item_id=i.id AND f.missing_since IS NULL AND NOT f.retired
        AND NOT (f.probe ? 'error') AND f.probe->>'encrypted' IS DISTINCT FROM 'true'
    ) END AS playable
    FROM media_item i JOIN library_access a ON a.library_id=i.library_id AND a.account_id=$1
    LEFT JOIN browse_item b ON b.id=i.id
    LEFT JOIN media_item parent ON parent.id=i.parent_id AND parent.library_id=i.library_id AND parent.available
    LEFT JOIN metadata_item pm ON pm.local_id=parent.id::text
    LEFT JOIN media_item series ON series.id=parent.parent_id AND i.kind='episode'
        AND series.library_id=i.library_id AND series.available
    LEFT JOIN metadata_item sm ON sm.local_id=series.id::text
    LEFT JOIN media_progress p ON p.item_id=i.id AND p.account_id=$1
    LEFT JOIN metadata_item m ON m.local_id=i.id::text
    WHERE i.available ",$filter)};
}

mod browse;
pub(super) use browse::{SongPage, queue_page};
mod progress;
pub(in crate::http) mod reading;

pub(in crate::http) async fn audio_item(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    album: Option<Uuid>,
    album_playback: bool,
) -> Result<(Item, reading::ChapterSequence), ApiError> {
    let mut row: Item = sqlx::query_as(visible!("AND i.id=$2 AND i.kind IN ('track','audiobook')"))
        .bind(account)
        .bind(id)
        .fetch_one(pool)
        .await?;
    if album.is_some() && row.parent_id != album {
        return Err(hidden());
    }
    row.album_playback = row.kind == "track" && album_playback;
    let mut selection = reading::Selection {
        playback: Some(Default::default()),
        ..Default::default()
    };
    display::decorate_selection(
        pool,
        account,
        std::slice::from_mut(&mut row),
        false,
        &mut selection,
    )
    .await?;
    Ok((row, selection.playback.unwrap_or_default()))
}

pub(in crate::http) async fn play_item(
    pool: &PgPool,
    account: Uuid,
    item: Uuid,
) -> Result<Item, ApiError> {
    let mut row: Item = sqlx::query_as(visible!("AND i.id=$2"))
        .bind(account)
        .bind(item)
        .fetch_one(pool)
        .await?;
    display::decorate(pool, account, std::slice::from_mut(&mut row), false).await?;
    video_neighbors(pool, account, &mut row).await?;
    Ok(row)
}

// Restrict navigation to the granted series. An explicit special stays
// within its season so the regular series order never crosses season zero.
async fn video_neighbors(pool: &PgPool, account: Uuid, item: &mut Item) -> sqlx::Result<()> {
    if item.kind == "season" {
        (item.previous_id, item.next_id) = sqlx::query_as(
            "SELECT previous,following FROM (
                SELECT s.id,lag(s.id) OVER listing AS previous,lead(s.id) OVER listing AS following
                FROM media_item s JOIN library_access a USING(library_id)
                JOIN browse_item b ON b.id=s.id
                WHERE a.account_id=$1 AND s.parent_id=$2 AND s.library_id=$3 AND s.kind='season'
                WINDOW listing AS (ORDER BY s.disc,s.number,b.title,b.id)
            ) ordered WHERE id=$4",
        )
        .bind(account)
        .bind(item.parent_id)
        .bind(item.library_id)
        .bind(item.id)
        .fetch_optional(pool)
        .await?
        .unwrap_or_default();
        return Ok(());
    }
    if item.kind != "episode" {
        return Ok(());
    }
    let neighbors = sqlx::query_as::<_, (Option<Uuid>, Option<Uuid>)>(concat!(
        "WITH viewer AS (SELECT $1::uuid AS account_id),
         roots AS (
            SELECT CASE WHEN s.number=0 THEN s.id ELSE s.parent_id END AS id,
                   s.library_id, CASE WHEN s.number=0 THEN 'season' ELSE 'tv' END AS kind
            FROM media_item s JOIN library_access a USING(library_id)
            JOIN media_item r ON r.id=s.parent_id AND r.available AND r.library_id=s.library_id
            WHERE a.account_id=$1 AND s.id=$2 AND s.kind='season' AND s.available AND r.kind IN ('tv','anime')
         ), ",
        include_str!("client/episode_progress.sql"),
        " SELECT (SELECT id FROM ordered_members WHERE following=$3), following FROM ordered_members WHERE id=$3"
    ))
    .bind(account).bind(item.parent_id).bind(item.id).fetch_optional(pool).await?;
    (item.previous_id, item.next_id) = neighbors.unwrap_or_default();
    Ok(())
}

async fn items(
    session: Session,
    State(pool): State<PgPool>,
    Query(f): Query<Filter>,
) -> Result<Json<Vec<Item>>, ApiError> {
    let q = f.q.as_deref().unwrap_or("").trim();
    if q.len() > 256 {
        return Err(invalid());
    }
    let sql=visible!("
        AND ($2::uuid IS NULL OR i.library_id=$2)
        AND (CASE WHEN $3::uuid IS NOT NULL THEN i.parent_id=$3
              ELSE i.parent_id IS NULL OR $4<>'' OR $5::text IS NOT NULL OR $6 OR $9 END)
        AND ($4='' OR position(lower($4) in lower(concat_ws(' ',m.local_edits->>'title',i.title,i.creator)))>0)
        AND ($5 IS NULL OR i.kind=$5) AND (NOT $6 OR ((p.position>0 OR p.reading_state->'active'='true'::jsonb)
            AND NOT p.finished AND NOT p.continue_hidden
            AND (i.kind NOT IN ('movie','episode') OR p.position>=1000)))
        ORDER BY CASE WHEN $6 THEN p.updated_at END DESC,
            CASE WHEN $3 IS NOT NULL AND i.kind='album' THEN i.year END DESC NULLS LAST,
            CASE WHEN $3 IS NOT NULL THEN i.disc END,
            CASE WHEN $3 IS NOT NULL THEN i.number END,title,i.id LIMIT $7 OFFSET $8");
    let flat = f.flat.unwrap_or(false);
    let mut rows: Vec<Item> = sqlx::query_as(sql)
        .bind(session.user)
        .bind(f.library_id)
        .bind(f.parent_id)
        .bind(q)
        .bind(f.kind)
        .bind(f.continuing.unwrap_or(false))
        .bind(f.limit.unwrap_or(50).clamp(1, 200))
        .bind(f.offset.unwrap_or_default().max(0))
        .bind(flat)
        .fetch_all(&pool)
        .await?;
    display::decorate(&pool, session.user, &mut rows, flat).await?;
    Ok(Json(rows))
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Source {
    #[sqlx(skip)]
    markers: Vec<crate::library::markers::Marker>,
    id: Uuid,
    position: i32,
    size_bytes: i64,
    extension: String,
    /// Full format, stream and chapter information, or document inspection results.
    probe: Option<Value>,
    available: bool,
}
#[derive(Serialize, JsonSchema)]
struct Detail {
    item: Item,
    sources: Vec<Source>,
    metadata: Option<Value>,
    local_edits: Value,
}

async fn detail(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Detail>, ApiError> {
    let mut item: Item = sqlx::query_as(visible!("AND i.id=$2"))
        .bind(session.user)
        .bind(id)
        .fetch_optional(&pool)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(hidden)?;
    let mut sources: Vec<Source> = if matches!(
        item.kind.as_str(),
        "tv" | "anime" | "season" | "artist" | "album"
    ) {
        Vec::new()
    } else {
        sqlx::query_as("SELECT f.id,s.position,f.size_bytes,lower(reverse(split_part(reverse(path),'.',1))) AS extension,
            f.probe,coalesce(NOT(f.probe ? 'error') AND f.probe->>'encrypted' IS DISTINCT FROM 'true',false) AS available
            FROM media_source s JOIN library_file f ON f.id=s.file_id
            WHERE item_id=$1 AND f.missing_since IS NULL AND NOT f.retired ORDER BY s.position,f.id")
            .bind(id).fetch_all(&pool).await.map_err(ApiError::unavailable)?
    };
    if matches!(item.kind.as_str(), "episode" | "movie") {
        for src in sources.iter_mut().filter(|s| s.available) {
            if let Some(probe) = &src.probe {
                src.markers = crate::library::markers::for_file(&pool, src.id, probe).await?;
            }
        }
    }
    let (metadata, local_edits) = sqlx::query_as(
        "SELECT s.edition,m.local_edits FROM metadata_item m
        LEFT JOIN metadata_snapshot s USING(entity_id,language) WHERE m.local_id=$1",
    )
    .bind(id.to_string())
    .fetch_optional(&pool)
    .await
    .map_err(ApiError::unavailable)?
    .unwrap_or((None, serde_json::json!({})));
    display::decorate(&pool, session.user, std::slice::from_mut(&mut item), false).await?;
    video_neighbors(&pool, session.user, &mut item).await?;
    if item.kind == "track"
        && let Some(file) = item.display.best_audio
    {
        sources.sort_by_key(|src| src.id != file);
    }
    if let Value::Object(details) = crate::metadata::display_links(&pool, id).await?
        && let Some(fields) = item.display.details.as_object_mut()
    {
        fields.extend(details);
    }
    Ok(Json(Detail {
        item,
        sources,
        metadata,
        local_edits,
    }))
}
