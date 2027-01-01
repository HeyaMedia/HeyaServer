//! Temporary guest access to the host's music queue.
mod catalog;
mod page;
mod preview;

use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    Json,
    extract::{
        Path, Query, Request, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, TimeDelta, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{
    ApiError, Problem,
    client::{Session, hidden, protected},
    profile,
    sign_in::Peer,
};
use crate::{account, smb::secret};

const SETTING: &str = "guest_party";
const LINK_PREFIX: &str = "guest_link:";
const WHAT: &str = "guest party link";
const DEFAULT_NAME: &str = "Heya party";
const DEFAULT_SONGS: u8 = 5;
const COOKIE: &str = "heya_guest";

#[derive(Default)]
pub struct SearchIds {
    pub artists: Vec<Uuid>,
    pub albums: Vec<Uuid>,
    pub songs: Vec<Uuid>,
}

pub type SongSearch =
    for<'a> fn(
        &'a PgPool,
        Uuid,
        &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<SearchIds, ApiError>>;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/account/guests",
            get_with(settings, |op| {
                protected(
                    op.id("guestSettings")
                        .tag("Guests")
                        .summary("Read the party link for guests"),
                )
                .response::<200, Json<Settings>>()
            })
            .put_with(open, |op| {
                protected(
                    op.id("setGuestSettings")
                        .tag("Guests")
                        .summary("Open or change the party link for guests"),
                )
                .response::<200, Json<Settings>>()
                .response::<400, Json<Problem>>()
            })
            .delete_with(close, |op| {
                protected(
                    op.id("closeGuestLink")
                        .tag("Guests")
                        .summary("Close the party link for guests"),
                )
                .response::<204, ()>()
            }),
        )
        .merge(public_routes())
        .layer(middleware::from_fn(private_response))
}

fn public_routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/guest/{secret}",
            get_with(page::get, |op| {
                op.id("guestPage")
                    .tag("Guests")
                    .summary("Open the guest page")
                    .response::<200, axum::response::Html<String>>()
                    .response::<404, axum::response::Html<String>>()
                    .response::<429, String>()
            }),
        )
        .api_route(
            "/v1/guest/{secret}",
            get_with(status, |op| {
                op.id("guestStatus")
                    .tag("Guests")
                    .summary("Read what plays at the party")
                    .response::<200, Json<Status>>()
                    .response::<404, Json<Problem>>()
                    .response::<429, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/guest/{secret}/search",
            get_with(search, |op| {
                op.id("guestSearch")
                    .tag("Guests")
                    .summary("Search artists, albums and songs guests can add")
                    .response::<200, Json<Results>>()
                    .response::<404, Json<Problem>>()
                    .response::<429, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/guest/{secret}/start",
            get_with(start, |op| {
                op.id("guestStart")
                    .tag("Guests")
                    .summary("Find new albums and artists to explore")
                    .response::<200, Json<Start>>()
                    .response::<404, Json<Problem>>()
                    .response::<429, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/guest/{secret}/artists/{id}",
            get_with(artist, |op| {
                op.id("guestArtist")
                    .tag("Guests")
                    .summary("Read the artist's releases in the library")
                    .response::<200, Json<ArtistPage>>()
                    .response::<404, Json<Problem>>()
                    .response::<429, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/guest/{secret}/albums/{id}",
            get_with(album, |op| {
                op.id("guestAlbum")
                    .tag("Guests")
                    .summary("Read the songs on an album")
                    .response::<200, Json<AlbumPage>>()
                    .response::<404, Json<Problem>>()
                    .response::<429, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/guest/{secret}/songs",
            aide::axum::routing::post_with(add, |op| {
                op.id("addGuestSong")
                    .tag("Guests")
                    .summary("Add a song to the host's queue")
                    .response::<204, ()>()
                    .response::<400, Json<Problem>>()
                    .response::<403, Json<Problem>>()
                    .response::<404, Json<Problem>>()
                    .response::<409, Json<Problem>>()
                    .response::<429, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/guest/{secret}/artwork/{id}",
            get_with(artwork, |op| {
                op.id("guestArtwork")
                    .tag("Guests")
                    .summary("Read artwork for a party artist, album or song")
                    .response::<200, axum::body::Bytes>()
                    .response::<404, Json<Problem>>()
                    .response::<429, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/guest/{secret}/preview/{id}",
            get_with(preview::get, |op| {
                op.id("guestPreview")
                    .tag("Guests")
                    .summary("Play a short preview without adding the song")
                    .response::<200, axum::body::Bytes>()
                    .response::<206, axum::body::Bytes>()
                    .response::<404, Json<Problem>>()
                    .response::<416, ()>()
                    .response::<429, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .layer(middleware::from_fn(public_request))
}

async fn private_response(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn public_request(request: Request, next: Next) -> Response {
    let (mut parts, body) = request.into_parts();
    let browser = Browser::from(&parts);
    // Limit expensive requests before they can use the database or a library.
    let path = parts.uri.path();
    let token = path
        .strip_prefix("/v1/guest/")
        .or_else(|| path.strip_prefix("/guest/"))
        .and_then(|path| path.split('/').next())
        .unwrap_or_default();
    let address = Peer::place(&parts);
    let place = address.as_deref().unwrap_or("unknown");
    let allowed = if path.contains("/artwork/") {
        super::sign_in::allow_guest_cover(place)
    } else if path.contains("/preview/") {
        super::sign_in::allow_guest_preview(place)
    } else if path.ends_with("/search") {
        super::sign_in::allow_guest_search(place)
    } else {
        super::sign_in::allow_guest(place)
    };
    if !allowed {
        let mut response = if path.starts_with("/guest/") {
            (StatusCode::TOO_MANY_REQUESTS, page::busy(&parts.headers)).into_response()
        } else {
            ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too_many_requests").into_response()
        };
        // Every guest bucket takes less than a second to recover one request.
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        return response;
    }
    if !token_shape(token) {
        return if path.starts_with("/guest/") {
            page::render(&parts.headers, false)
        } else {
            hidden().into_response()
        };
    }
    parts.extensions.insert(browser);
    next.run(Request::from_parts(parts, body)).await
}

#[derive(Clone)]
struct Browser {
    secure: bool,
    same_origin: bool,
}

impl Browser {
    fn from(parts: &axum::http::request::Parts) -> Self {
        let secure = super::network::client(parts).https;
        let host = parts
            .uri
            .authority()
            .map(|authority| authority.as_str())
            .or_else(|| parts.headers.get(header::HOST)?.to_str().ok());
        let scheme = if secure { "https" } else { "http" };
        let origin = parts
            .headers
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok());
        let same_origin = host.is_some_and(|host| {
            let ours = reqwest::Url::parse(&format!("{scheme}://{host}"));
            ours.is_ok_and(|ours| origin == Some(ours.origin().ascii_serialization().as_str()))
        });
        Self {
            secure,
            same_origin,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "GuestLink")]
struct Link {
    secret: String,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "GuestItemLink")]
struct ItemLink {
    secret: String,
    id: String,
}

impl ItemLink {
    fn id(&self) -> Result<Uuid, ApiError> {
        Uuid::parse_str(&self.id).map_err(|_| hidden())
    }
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "GuestArtworkSize")]
struct ArtworkSize {
    #[serde(default)]
    large: bool,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "GuestAccess")]
#[serde(deny_unknown_fields)]
struct Open {
    #[schemars(range(min = 1, max = 20))]
    songs_each: Option<u8>,
    name: Option<String>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "GuestSettings")]
#[serde(untagged)]
enum Settings {
    Open {
        #[schemars(schema_with = "open_flag")]
        open: bool,
        path: String,
        ends_at: DateTime<Utc>,
        songs_each: u8,
        added: Vec<Added>,
    },
    Closed {
        #[schemars(schema_with = "closed_flag")]
        open: bool,
    },
}

fn open_flag(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type": "boolean", "const": true})
}

fn closed_flag(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type": "boolean", "const": false})
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[schemars(rename = "GuestAddition")]
struct Added {
    item_id: Uuid,
    by: Option<String>,
    at: DateTime<Utc>,
}

#[derive(Deserialize, Serialize)]
struct Party {
    key: String,
    sealed: String,
    opened_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    songs_each: u8,
    name: String,
    added: Vec<Added>,
}

impl Party {
    fn start(host: Uuid, now: DateTime<Utc>) -> Result<Self, ApiError> {
        let token = account::token();
        Ok(Self {
            key: link_key(&token),
            sealed: secret::seal(host.as_bytes(), token.as_bytes(), WHAT)
                .map_err(ApiError::unavailable)?,
            opened_at: now,
            ends_at: now,
            songs_each: DEFAULT_SONGS,
            name: DEFAULT_NAME.into(),
            added: Vec::new(),
        })
    }

    fn touch(&mut self, now: DateTime<Utc>) {
        self.ends_at = (now + TimeDelta::hours(12)).min(self.opened_at + TimeDelta::hours(24));
    }

    fn answer(mut self, host: Uuid) -> Result<Json<Settings>, ApiError> {
        let token =
            secret::open(host.as_bytes(), &self.sealed, WHAT).map_err(ApiError::unavailable)?;
        let token = std::str::from_utf8(&token).map_err(ApiError::unavailable)?;
        Ok(Json(Settings::Open {
            open: true,
            path: format!("/guest/{token}"),
            ends_at: self.ends_at,
            songs_each: self.songs_each,
            added: std::mem::take(&mut self.added),
        }))
    }
}

fn token_shape(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn link_key(token: &str) -> String {
    format!("{LINK_PREFIX}{}", hex::encode(account::digest(token)))
}

fn text(value: &str, max: usize) -> Option<String> {
    let clean: String = value.chars().filter(|ch| !ch.is_control()).collect();
    let short: String = clean.trim().chars().take(max).collect();
    (!short.trim_end().is_empty()).then(|| short.trim_end().to_owned())
}

async fn clock(conn: &mut PgConnection) -> sqlx::Result<DateTime<Utc>> {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(conn)
        .await
}

async fn saved(conn: &mut PgConnection, host: Uuid) -> Result<Option<Party>, ApiError> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM config WHERE account_id=$1 AND key=$2")
            .bind(host)
            .bind(SETTING)
            .fetch_optional(conn)
            .await?;
    value
        .map(|value| serde_json::from_str(&value).map_err(ApiError::unavailable))
        .transpose()
}

async fn save(conn: &mut PgConnection, host: Uuid, party: &Party) -> Result<(), ApiError> {
    let value = serde_json::to_string(party).map_err(ApiError::unavailable)?;
    sqlx::query(
        "INSERT INTO config(account_id,key,value) VALUES($1,$2,$3)
                 ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=now()",
    )
    .bind(host)
    .bind(SETTING)
    .bind(value)
    .execute(conn)
    .await?;
    Ok(())
}

async fn unlink(conn: &mut PgConnection, key: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM config WHERE account_id IS NULL AND key=$1")
        .bind(key)
        .execute(conn)
        .await?;
    Ok(())
}

async fn lock(conn: &mut PgConnection, host: Uuid) -> Result<(), ApiError> {
    match profile::lock_revision(conn, host, profile::Section::Queue).await {
        Ok(_) => Ok(()),
        Err(sqlx::Error::RowNotFound) => Err(hidden()),
        Err(error) => Err(error.into()),
    }
}

async fn settings(
    session: Session,
    State(pool): State<PgPool>,
) -> Result<Json<Settings>, ApiError> {
    let host = session.user;
    let mut tx = pool.begin().await?;
    lock(&mut tx, host).await?;
    let now = clock(&mut tx).await?;
    let Some(mut party) = saved(&mut tx, host)
        .await?
        .filter(|party| now < party.ends_at)
    else {
        return Ok(Json(Settings::Closed { open: false }));
    };
    party.touch(now);
    save(&mut tx, host, &party).await?;
    tx.commit().await?;
    party.answer(host)
}

async fn open(
    session: Session,
    State(pool): State<PgPool>,
    Json(asked): Json<Open>,
) -> Result<Json<Settings>, ApiError> {
    if asked
        .songs_each
        .is_some_and(|count| !(1..=20).contains(&count))
    {
        return Err(profile::invalid());
    }
    let host = session.user;
    let mut tx = pool.begin().await?;
    lock(&mut tx, host).await?;
    let now = clock(&mut tx).await?;
    let mut party = match saved(&mut tx, host).await? {
        Some(party) if now < party.ends_at => party,
        old => {
            if let Some(old) = old {
                unlink(&mut tx, &old.key).await?;
                profile::ops::forget_guest_notes(&mut tx, host).await?;
            }
            let party = Party::start(host, now)?;
            sqlx::query("INSERT INTO config(key,value) VALUES($1,$2)")
                .bind(&party.key)
                .bind(host.to_string())
                .execute(&mut *tx)
                .await?;
            party
        }
    };
    if let Some(count) = asked.songs_each {
        party.songs_each = count;
    }
    if let Some(name) = asked.name {
        party.name = text(&name, 80).unwrap_or_else(|| DEFAULT_NAME.into());
    }
    party.touch(now);
    save(&mut tx, host, &party).await?;
    tx.commit().await?;
    party.answer(host)
}

async fn close(session: Session, State(pool): State<PgPool>) -> Result<StatusCode, ApiError> {
    let host = session.user;
    let mut tx = pool.begin().await?;
    lock(&mut tx, host).await?;
    if let Some(party) = saved(&mut tx, host).await? {
        sqlx::query("DELETE FROM config WHERE account_id=$1 AND key=$2")
            .bind(host)
            .bind(SETTING)
            .execute(&mut *tx)
            .await?;
        unlink(&mut tx, &party.key).await?;
        profile::ops::forget_guest_notes(&mut tx, host).await?;
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The session cleanup also clears expired party settings and their lookups.
pub async fn sweep(pool: &PgPool) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    // Lock host rows before deleting settings or touching the queue, as a guest edit does.
    let expired: Vec<Uuid> = sqlx::query_scalar(
        "SELECT a.id FROM accounts a JOIN config c ON c.account_id=a.id AND c.key=$1
         WHERE (CASE WHEN c.key=$1 THEN (c.value::jsonb->>'ends_at')::timestamptz END)<=now()
         ORDER BY a.id FOR NO KEY UPDATE OF a SKIP LOCKED",
    )
    .bind(SETTING)
    .fetch_all(&mut *tx)
    .await?;
    for host in expired {
        let key: Option<String> = sqlx::query_scalar(
            "DELETE FROM config WHERE account_id=$1 AND key=$2
             AND (CASE WHEN key=$2 THEN (value::jsonb->>'ends_at')::timestamptz END)<=now()
             RETURNING value::jsonb->>'key'",
        )
        .bind(host)
        .bind(SETTING)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(key) = key {
            unlink(&mut tx, &key).await?;
            profile::ops::forget_guest_notes(&mut tx, host).await?;
        }
    }
    // Also cover a deleted account, whose account-scoped config cascades.
    sqlx::query(
        "DELETE FROM config WHERE account_id IS NULL AND starts_with(key,$1)
                 AND updated_at<=now()-interval '24 hours'",
    )
    .bind(LINK_PREFIX)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

async fn owner(conn: &mut PgConnection, key: &str) -> Result<Uuid, ApiError> {
    sqlx::query_scalar(
        "SELECT a.id FROM accounts a WHERE NOT a.disabled AND a.id=(
                       SELECT value::uuid FROM config WHERE account_id IS NULL AND key=$1)",
    )
    .bind(key)
    .fetch_optional(conn)
    .await?
    .ok_or_else(hidden)
}

async fn party(conn: &mut PgConnection, host: Uuid, key: &str) -> Result<Party, ApiError> {
    let now = clock(conn).await?;
    saved(conn, host)
        .await?
        .filter(|party| party.key == key && now < party.ends_at)
        .ok_or_else(hidden)
}

fn lookup_key(token: &str) -> Result<String, ApiError> {
    token_shape(token)
        .then(|| link_key(token))
        .ok_or_else(hidden)
}

#[derive(Deserialize, Serialize)]
struct GuestNote {
    key: String,
    guest: String,
    by: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Queued {
    item_id: Uuid,
    current: bool,
    waiting: bool,
    note: Option<String>,
}

impl Queued {
    fn guest(&self, key: &str) -> Option<GuestNote> {
        let note: GuestNote = serde_json::from_str(self.note.as_deref()?).ok()?;
        (note.key == key).then_some(note)
    }
}

async fn queue(conn: &mut PgConnection, host: Uuid) -> sqlx::Result<Vec<Queued>> {
    sqlx::query_as("SELECT i.entity_id AS item_id, coalesce(i.id=l.current_item_id,false) AS current,
                       i.position>coalesce(p.position,-1) AS waiting, i.note
                    FROM lists l JOIN list_items i ON i.origin='saved' AND i.list_id=l.id
                    LEFT JOIN list_items p ON p.origin='saved' AND p.list_id=l.id AND p.id=l.current_item_id
                    WHERE l.origin='saved' AND l.type='queue' AND l.account_id=$1 AND NOT i.queue_removed
                    ORDER BY i.position")
        .bind(host).fetch_all(conn).await
}

fn guest_id(headers: &HeaderMap) -> Option<String> {
    let token = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|line| line.to_str().ok())
        .flat_map(|line| line.split(';'))
        .find_map(|part| part.trim().strip_prefix("heya_guest="))?;
    token_shape(token).then(|| hex::encode(account::digest(token)))
}

fn songs_left(queue: &[Queued], party: &Party, guest: Option<&str>) -> u8 {
    let count = queue
        .iter()
        .filter(|entry| {
            entry.waiting
                && entry
                    .guest(&party.key)
                    .is_some_and(|note| guest == Some(note.guest.as_str()))
        })
        .count();
    party
        .songs_each
        .saturating_sub(count.min(u8::MAX as usize) as u8)
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "GuestParty")]
struct Status {
    name: String,
    songs_left: u8,
    songs_each: u8,
    now: Option<catalog::Song>,
    next: Vec<catalog::Song>,
}

async fn status(
    State(pool): State<PgPool>,
    Path(Link { secret }): Path<Link>,
    axum::Extension(browser): axum::Extension<Browser>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let key = lookup_key(&secret)?;
    let mut tx = profile::snapshot(&pool).await?;
    let host = owner(&mut tx, &key).await?;
    let party = party(&mut tx, host, &key).await?;
    let queue = queue(&mut tx, host).await?;
    let ids: Vec<_> = queue
        .iter()
        .filter(|row| row.current || row.waiting)
        .map(|row| row.item_id)
        .collect();
    let visible = catalog::songs(&mut tx, host, &ids).await?;
    tx.commit().await?;
    let mut now = None;
    let mut next = Vec::new();
    for entry in &queue {
        if let Some(song) = visible.iter().find(|row| row.id == entry.item_id) {
            let mut song = song.song(&secret);
            song.queued = true;
            if entry.current {
                now = Some(song);
            } else if next.len() < 5 {
                song.by = entry.guest(&key).map(|note| note.by);
                next.push(song);
            }
        }
    }
    let guest = guest_id(&headers);
    let mut response = Json(Status {
        songs_left: songs_left(&queue, &party, guest.as_deref()),
        songs_each: party.songs_each,
        name: party.name,
        now,
        next,
    })
    .into_response();
    if guest.is_none() {
        let token = account::token();
        let secure = if browser.secure { "; Secure" } else { "" };
        let cookie = format!(
            "{COOKIE}={token}; Path=/v1/guest/{secret}; Max-Age=86400; HttpOnly; SameSite=Strict{secure}"
        );
        response.headers_mut().insert(
            header::SET_COOKIE,
            HeaderValue::from_str(&cookie).expect("guest cookie"),
        );
    }
    Ok(response)
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "GuestSearch")]
struct Search {
    q: Option<String>,
}

async fn search(
    State(pool): State<PgPool>,
    Path(Link { secret }): Path<Link>,
    query: Result<Query<Search>, QueryRejection>,
) -> Result<Json<Results>, ApiError> {
    let key = lookup_key(&secret)?;
    let mut tx = profile::snapshot(&pool).await?;
    let host = owner(&mut tx, &key).await?;
    party(&mut tx, host, &key).await?;
    let Query(query) = query.map_err(|_| profile::invalid())?;
    let Some(q) = query.q.as_deref().map(str::trim).filter(|q| !q.is_empty()) else {
        return Ok(Json(Results::default()));
    };
    if q.chars().count() > 120 || q.contains('\0') {
        return Err(profile::invalid());
    }
    tx.commit().await?;
    let ranked = (super::areas().guest_songs)(&pool, host, q).await?;
    let rows = catalog::songs(&mut *pool.acquire().await?, host, &ranked.songs).await?;
    let available = catalog::available(&pool, rows, std::time::Duration::from_millis(180)).await;
    let ids: Vec<_> = available.iter().map(|row| row.id).collect();
    // File checks can wait on storage. Read the link and grants again before replying.
    let mut tx = profile::snapshot(&pool).await?;
    let host = owner(&mut tx, &key).await?;
    party(&mut tx, host, &key).await?;
    let visible = catalog::songs(&mut tx, host, &ids).await?;
    let entries = catalog::entries(
        &mut tx,
        host,
        &[ranked.artists, ranked.albums].concat(),
        false,
    )
    .await?;
    let queued = queue(&mut tx, host).await?;
    tx.commit().await?;
    Ok(Json(Results {
        artists: entries
            .iter()
            .filter(|row| row.kind == "artist")
            .map(|row| row.artist(&secret))
            .collect(),
        albums: entries
            .iter()
            .filter(|row| row.kind == "album")
            .map(|row| row.album(&secret, None))
            .collect(),
        songs: visible
            .iter()
            .map(|row| song(row, &secret, &queued))
            .collect(),
    }))
}

fn song(row: &catalog::Row, secret: &str, queue: &[Queued]) -> catalog::Song {
    let mut song = row.song(secret);
    song.queued = queue.iter().any(|entry| entry.item_id == row.id);
    song
}

#[derive(Default, Serialize, JsonSchema)]
#[schemars(rename = "GuestSearchResults")]
struct Results {
    artists: Vec<catalog::Artist>,
    albums: Vec<catalog::Album>,
    songs: Vec<catalog::Song>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "GuestStart")]
struct Start {
    albums: Vec<catalog::Album>,
    artists: Vec<catalog::Artist>,
}

async fn start(
    State(pool): State<PgPool>,
    Path(Link { secret }): Path<Link>,
) -> Result<Json<Start>, ApiError> {
    let mut tx = profile::snapshot(&pool).await?;
    let host = public_host(&mut tx, &secret).await?;
    let ids = catalog::start(&mut tx, host).await?;
    let rows = catalog::entries(&mut tx, host, &ids, false).await?;
    tx.commit().await?;
    Ok(Json(Start {
        albums: rows
            .iter()
            .filter(|row| row.kind == "album")
            .map(|row| row.album(&secret, None))
            .collect(),
        artists: rows
            .iter()
            .filter(|row| row.kind == "artist")
            .map(|row| row.artist(&secret))
            .collect(),
    }))
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "GuestDiscographyPage")]
struct Discography {
    offset: Option<u32>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "GuestArtistPage")]
struct ArtistPage {
    artist: catalog::Artist,
    songs: Vec<catalog::Song>,
    albums: Vec<catalog::Album>,
    next: Option<u32>,
}

async fn artist(
    State(pool): State<PgPool>,
    Path(link): Path<ItemLink>,
    Query(query): Query<Discography>,
) -> Result<Json<ArtistPage>, ApiError> {
    use super::client::music_artist::{artist_copies, guest_chart, library_releases};

    const PAGE: usize = 120;
    let mut tx = profile::snapshot(&pool).await?;
    let host = public_host(&mut tx, &link.secret).await?;
    let id = link.id()?;
    let artist = catalog::entries(&mut tx, host, &[id], false)
        .await?
        .into_iter()
        .find(|row| row.kind == "artist")
        .ok_or_else(hidden)?
        .artist(&link.secret);
    let offset = query.offset.unwrap_or_default();
    let artists = artist_copies(&mut tx, host, id).await?;
    let releases = library_releases(
        &mut tx,
        host,
        &artists,
        true,
        (PAGE + 1) as i64,
        i64::from(offset),
    )
    .await?;
    let ids: Vec<_> = releases.iter().take(PAGE).map(|row| row.id).collect();
    let entries = catalog::entries(&mut tx, host, &ids, true).await?;
    tx.commit().await?;
    let albums = entries
        .iter()
        .filter_map(|row| {
            let release = releases.iter().find(|release| release.id == row.id)?;
            let group = catalog::Release::from_type(
                release.release_type.as_deref(),
                !artists.contains(&release.artist),
            );
            Some(row.album(&link.secret, Some(group)))
        })
        .collect();
    let next = (releases.len() > PAGE).then(|| offset.saturating_add(PAGE as u32));
    let mut songs = Vec::new();
    if offset == 0 {
        // Metadata is optional. A slow document should not hold up the discography.
        let chart = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            guest_chart(&pool, host, &artists),
        )
        .await;
        let mut tx = profile::snapshot(&pool).await?;
        public_host(&mut tx, &link.secret).await?;
        if let Ok(Ok(ids)) = chart
            && !ids.is_empty()
        {
            let visible = catalog::songs(&mut tx, host, &ids).await?;
            let queued = queue(&mut tx, host).await?;
            songs = visible
                .iter()
                .map(|row| song(row, &link.secret, &queued))
                .collect();
        }
        tx.commit().await?;
    }
    Ok(Json(ArtistPage {
        artist,
        songs,
        albums,
        next,
    }))
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "GuestAlbumPage")]
struct AlbumPage {
    album: catalog::Album,
    songs: Vec<catalog::Song>,
}

async fn album(
    State(pool): State<PgPool>,
    Path(link): Path<ItemLink>,
) -> Result<Json<AlbumPage>, ApiError> {
    let mut tx = profile::snapshot(&pool).await?;
    let host = public_host(&mut tx, &link.secret).await?;
    let id = link.id()?;
    let album = catalog::entries(&mut tx, host, &[id], true)
        .await?
        .into_iter()
        .find(|row| row.kind == "album")
        .ok_or_else(hidden)?
        .album(&link.secret, None);
    let rows = catalog::tracks(&mut tx, host, id).await?;
    let queued = queue(&mut tx, host).await?;
    tx.commit().await?;
    Ok(Json(AlbumPage {
        album,
        songs: rows
            .iter()
            .map(|row| song(row, &link.secret, &queued))
            .collect(),
    }))
}

async fn public_host(conn: &mut PgConnection, secret: &str) -> Result<Uuid, ApiError> {
    let key = lookup_key(secret)?;
    let host = owner(conn, &key).await?;
    party(conn, host, &key).await?;
    Ok(host)
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "GuestRequest")]
#[serde(deny_unknown_fields)]
struct Add {
    item_id: Uuid,
    by: Option<String>,
}

async fn add(
    State(pool): State<PgPool>,
    Path(Link { secret }): Path<Link>,
    axum::Extension(browser): axum::Extension<Browser>,
    headers: HeaderMap,
    input: Result<Json<Add>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let key = lookup_key(&secret)?;
    let mut conn = pool.acquire().await?;
    let host = owner(&mut conn, &key).await?;
    party(&mut conn, host, &key).await?;
    let guest = guest_id(&headers)
        .filter(|_| browser.same_origin)
        .ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "guest_origin"))?;
    let Json(input) = input.map_err(|error| ApiError::new(error.status(), "invalid_input"))?;
    let item = input.item_id;
    let rows = catalog::songs(&mut conn, host, &[item]).await?;
    drop(conn);
    if catalog::available(&pool, rows, std::time::Duration::from_secs(4))
        .await
        .is_empty()
    {
        return Err(hidden());
    }
    let mut tx = pool.begin().await?;
    lock(&mut tx, host).await?;
    let mut party = party(&mut tx, host, &key).await?;
    // Recheck the catalog and grant after the file check, under the account lock.
    if catalog::songs(&mut tx, host, &[item]).await?.is_empty() {
        return Err(hidden());
    }
    let queue = queue(&mut tx, host).await?;
    if queue.iter().any(|entry| entry.item_id == item) {
        return Err(ApiError::new(StatusCode::CONFLICT, "song_queued"));
    }
    if songs_left(&queue, &party, Some(&guest)) == 0 {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "guest_song_limit",
        ));
    }
    let from_guests: Vec<_> = queue
        .iter()
        .filter(|row| row.waiting && row.guest(&key).is_some())
        .map(|row| row.item_id)
        .collect();
    let by = input.by.as_deref().and_then(|by| text(by, 24));
    let note = serde_json::to_string(&GuestNote {
        key,
        guest,
        by: by.clone(),
    })
    .map_err(ApiError::unavailable)?;
    profile::ops::append_guest(&mut tx, host, item, &from_guests, &note).await?;
    party.added.insert(
        0,
        Added {
            item_id: item,
            by,
            at: clock(&mut tx).await?,
        },
    );
    party.added.truncate(50);
    save(&mut tx, host, &party).await?;
    tx.commit().await?;
    profile::ops::guest_appended(&pool, host);
    Ok(StatusCode::NO_CONTENT)
}

async fn artwork(
    State(pool): State<PgPool>,
    Path(link): Path<ItemLink>,
    Query(size): Query<ArtworkSize>,
) -> Result<Response, ApiError> {
    use super::client::{PictureFormat, picture};
    let mut tx = profile::snapshot(&pool).await?;
    let host = public_host(&mut tx, &link.secret).await?;
    let id = link.id()?;
    let entry = catalog::entries(&mut tx, host, &[id], false)
        .await?
        .pop()
        .ok_or_else(hidden)?;
    tx.commit().await?;
    let role = if entry.kind == "artist" {
        "portrait"
    } else {
        "cover"
    };
    let width = if size.large { 480 } else { 160 };
    let cover = picture(&pool, host, id, role, Some(width), PictureFormat::Older)
        .await?
        .ok_or_else(hidden)?;
    let mut conn = pool.acquire().await?;
    public_host(&mut conn, &link.secret).await?;
    if catalog::entries(&mut conn, host, &[id], false)
        .await?
        .is_empty()
    {
        return Err(hidden());
    }
    Ok((
        [
            (header::CONTENT_TYPE, cover.mime),
            (header::CACHE_CONTROL, "private, max-age=86400"),
        ],
        cover.data,
    )
        .into_response())
}
