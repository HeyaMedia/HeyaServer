//! Only granted libraries are visible. Never serialize a local filesystem path.

// Playback can probe a newly published video on first play. Keep this rule
// identical for cards, details and the next episode. Progress writes still
// require a completed probe.
macro_rules! available_source {
    ($kind:literal) => {
        concat!(
            "(f.status='ok' AND NOT f.rescan_needed AND (f.probed_at IS NOT NULL OR (",
            $kind,
            " IN ('movie','episode') AND f.class='primary' AND f.inspection_pending
              AND f.last_error IS NULL AND f.size_bytes>=16)))"
        )
    };
}

/// The place in a film or an episode, in milliseconds, below which there is
/// nothing to resume: it starts from the beginning and does not stand in
/// Continue watching for it. 30 s, or 5 % of a video where that is less. The
/// stored place stays as it is. `episode_progress.sql` holds the same rule.
macro_rules! resume_floor {
    ($duration:literal) => {
        concat!("least(30000,coalesce(nullif(", $duration, ",0)/20,30000))")
    };
}
pub(in crate::http) use resume_floor;

/// [`resume_floor`] for a row that has been read.
pub(in crate::http) fn resume_floor_ms(duration: Option<i64>) -> i64 {
    duration
        .filter(|ms| *ms > 0)
        .map_or(30_000, |ms| (ms / 20).min(30_000))
}

mod artwork;
use artwork::extra_pictures;
#[cfg(unix)]
pub(crate) use artwork::shown as shown_pictures;
pub(in crate::http) use artwork::{
    BesideFile, PreviewQuery, beside, cover_url, preview_url, prune_uploads, remote_poster,
    remote_poster_query, remote_poster_source, save_upload, upload_preview,
};
pub(in crate::http) use artwork::{PictureQuery, credit_portraits, portrait};
pub(crate) use artwork::{
    in_use, item_pictures, person_portrait, sweep as sweep_artwork, warm as warm_artwork,
};
pub(crate) use artwork::{judge_covers, rejudge_covers, sweep_uploads};
mod display;
pub(in crate::http) use display::audio_label;
pub(in crate::http) use display::extras::{FURTHER, automatic, further};
mod lyrics;
pub(crate) use lyrics::kana_spelled;
pub(in crate::http) use lyrics::{
    SERVICES as LYRICS_SERVICES, SETTING as LYRICS_SETTING, WORDS_FIRST as LYRICS_WORDS_FIRST,
    service_names as lyrics_services, translation as lyrics_translation,
    words_first as lyrics_words_first,
};
mod biography;
mod concerts;
mod facts;
pub(in crate::http) use facts::{watch_books, watch_places};
mod music_artist;
mod music_detail;
pub(in crate::http) mod music_fact_filter;
mod music_files;
mod music_lookup;
mod music_releases;
mod waveform;
pub(in crate::http) use music_detail::{preferred_file, preferred_files};
pub(in crate::http) use music_files::{copy_files, picked_file, same_recording, with_pick};
pub(in crate::http) use music_lookup::{LineUp, line_up};
pub(in crate::http) use waveform::{Audible, audible, audible_of};
mod music_people;
pub(crate) use music_people::lists::{edited as credits_edited, follow as list_credits};
mod recording;
mod share;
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
    body::Bytes,
    extract::{FromRequestParts, Path, Query, State},
    http::{StatusCode, header, request::Parts},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::{Semaphore, SemaphorePermit};
use uuid::Uuid;

use super::{
    ApiError, Problem, files,
    openapi::{TICKET_SECURITY, media_types, request_header, response_header},
    sign_in::{Attempt, Peer},
};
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

#[derive(Clone)]
pub(super) struct Session {
    /// What the account may do.
    pub rights: crate::rights::Rights,
    pub id: Uuid,
    pub user: Uuid,
    pub admin: bool,
    pub username: String,
    pub digest: Vec<u8>,
    /// The bearer token is a personal API token, not a sign-in.
    pub api_token: bool,
    /// The token may read and change nothing.
    pub read_only: bool,
}
/// A session that came from a password sign-in. Take this, not [`Session`],
/// for anything that manages credentials, so that an API token cannot.
pub(super) struct SignedIn(pub Session);
impl OperationInput for SignedIn {}
impl FromRequestParts<PgPool> for SignedIn {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, pool: &PgPool) -> Result<Self, ApiError> {
        let session = Session::from_request_parts(parts, pool).await?;
        if session.api_token {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "sign_in_required"));
        }
        Ok(Self(session))
    }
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
        let bearer = crate::rights::bearer(pool, &digest)
            .await
            .map_err(ApiError::unavailable)?
            .ok_or_else(unauthorized)?;
        // The one check for all routes: a token that may only read gets no
        // further with a request that changes something.
        if bearer.read_only && !only_reads(&parts.method, parts.uri.path()) {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "read_only"));
        }
        if let Some(asker) = parts.extensions.get::<super::events::Asker>() {
            asker.is(bearer.rights.account);
        }
        Ok(Self {
            id: bearer.session,
            user: bearer.rights.account,
            admin: bearer.rights.admin,
            username: bearer.username,
            digest,
            api_token: bearer.api_token,
            read_only: bearer.read_only,
            rights: bearer.rights,
        })
    }
}

/// Whether a request changes nothing. These ask with a body, and the tools of
/// MCP look at the token themselves.
fn only_reads(method: &axum::http::Method, path: &str) -> bool {
    method.is_safe()
        || matches!(
            path,
            "/v1/browse/resolve"
                | "/v1/artwork/palettes"
                | "/v1/music/query"
                | "/v1/music/mix/preview"
                | super::mcp::PATH
        )
}

pub(super) fn protected(op: TransformOperation<'_>) -> TransformOperation<'_> {
    op.security_requirement("session")
        .response::<401, Json<Problem>>()
        .response::<404, Json<Problem>>()
}

/// [`protected`] for a route that takes [`SignedIn`].
pub(super) fn signed_in(op: TransformOperation<'_>) -> TransformOperation<'_> {
    super::admin::errors::<403>(protected(op), &["sign_in_required"])
}

#[derive(Serialize, JsonSchema)]
struct Profile {
    id: Uuid,
    username: String,
    admin: bool,
    /// What to offer: the server refuses the rest.
    permissions: crate::rights::Permissions,
    /// When this sign-in ends. Use of it moves the end, so ask again later.
    expires_at: crate::Timestamp,
    /// Music apps can use this server, so the account can make app passwords.
    subsonic: bool,
}

async fn profile(session: Session, State(pool): State<PgPool>) -> Result<Json<Profile>, ApiError> {
    let expires_at = sqlx::query_scalar("SELECT expires_at FROM account_sessions WHERE id=$1")
        .bind(session.id)
        .fetch_one(&pool)
        .await?;
    Ok(Json(Profile {
        id: session.user,
        username: session.username,
        admin: session.admin,
        permissions: session.rights.permissions,
        expires_at,
        subsonic: super::subsonic::SWITCH.enabled(&pool).await?,
    }))
}

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().merge(browse::routes()).merge(artwork::routes()).merge(music_people::routes()).merge(music_files::routes())
        .api_route("/v1/sessions",post_with(login,|op|{
            use super::admin::errors;
            let op=errors::<400>(op,&["invalid_input"]);
            let op=errors::<401>(op,&["invalid_credentials"]);
            let op=errors::<429>(op,&["busy","too_many_attempts"]);
            errors::<503>(op,&["service_unavailable"]).id("login").tag("Sessions").summary("Sign in for 30 days").response::<200,Json<Login>>()
        }))
        .api_route("/v1/sessions/current",get_with(profile,|op|protected(op).id("currentSession").tag("Sessions")
            .summary("Identify the signed-in user and server role").response::<200,Json<Profile>>()))
        .api_route("/v1/sessions/current",delete_with(logout,|op|signed_in(op).id("logout").tag("Sessions")
            .summary("Revoke this session and its file tickets").response::<204,()>()))
        .api_route("/v1/sessions/others",delete_with(sign_out_others,|op|signed_in(op).id("signOutOtherSessions").tag("Sessions")
            .summary("Revoke every other session of this account and their file tickets").response::<200,Json<SignedOut>>()))
        .api_route("/v1/account/password",put_with(change_password,|op|{
            use super::admin::errors;
            let op=errors::<400>(protected(op),&["invalid_input"]);
            let op=errors::<403>(op,&["sign_in_required","wrong_password"]);
            let op=errors::<429>(op,&["busy","too_many_attempts"]);
            errors::<503>(op,&["service_unavailable"]).id("changeOwnPassword").tag("Sessions")
                .summary("Change your own password and end your other sign-ins").response::<204,()>()
        }))
        .api_route("/v1/libraries",get_with(libraries,|op|protected(op).id("libraries").tag("Library")
            .summary("List libraries this user can read").response::<200,Json<Vec<Library>>>()))
        .api_route("/v1/items",get_with(items,|op|protected(op).id("items").tag("Library")
            .summary("Browse roots or children and search accessible items").response::<200,Json<Vec<Item>>>()))
        .api_route("/v1/items/{id}",get_with(detail,|op|protected(op).id("item").tag("Library")
            .summary("Get an item, its metadata and playback sources").response::<200,Json<Detail>>()))
        .api_route("/v1/items/{id}/lyrics",get_with(lyrics::read,|op|protected(op).id("trackLyrics").tag("Playback")
            .summary("Read lyrics for a granted track: its own, else found online")
            .response::<200,Json<Vec<lyrics::LyricLine>>>().response::<409,Json<Problem>>().response::<422,Json<Problem>>()))
        .api_route("/v1/items/{id}/lyrics/sheet",get_with(lyrics::sheet,|op|protected(op).id("songLyrics").tag("Playback")
            .summary("Read the lyrics of a granted track with word times, thanks and what else there is")
            .response::<200,Json<lyrics::Sheet>>().response::<409,Json<Problem>>().response::<503,Json<Problem>>()))
        .api_route("/v1/items/{id}/lyrics/choice",put_with(lyrics::choose,|op|protected(op).id("chooseSongLyrics").tag("Playback")
            .summary("Choose, hide or shift the lyrics of a track for this account")
            .response::<200,Json<lyrics::Sheet>>().response::<400,Json<Problem>>().response::<503,Json<Problem>>()))
        .api_route("/v1/items/{id}/share",get_with(share::read,|op|protected(op).id("shareLink").tag("Library")
            .summary("Read the public address of music, a film or a part of a series at heya.media")
            .response::<200,Json<share::ShareLink>>().response::<404,Json<Problem>>()))
        .api_route("/v1/items/{id}/waveform",get_with(waveform::read,|op|protected(op).id("trackWaveform").tag("Playback")
            .summary("Read the loudness shape of a granted track; 202 while the server reads it")
            .response::<200,Json<waveform::Waveform>>().response::<202,Json<waveform::Waveform>>().response::<404,Json<Problem>>()))
        .api_route("/v1/music/artists/{id}/catalog",get_with(music_artist::read,|op|protected(op).id("musicArtistCatalog").tag("Library")
            .summary("Match an artist's popular songs and releases to the library")
            .response::<200,Json<music_artist::ArtistCatalog>>()))
        .api_route("/v1/music/releases",get_with(music_releases::read,|op|protected(op).id("musicReleases").tag("Library")
            .summary("Read new and coming releases of the artists that this account plays or loves")
            .response::<200,Json<music_releases::MusicReleases>>()))
        .api_route("/v1/music/artists/{id}/members",get_with(music_lookup::members,|op|protected(op).id("musicArtistMembers").tag("Library")
            .summary("Read an artist's band members and groups")
            .description("Asks the metadata service on first use and keeps the answer. Send the request again while `state` is `pending`.")
            .response::<200,Json<music_lookup::ArtistBand>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/music/artists/{id}/biography",get_with(biography::read,|op|protected(op).id("musicArtistBiography").tag("Library")
            .summary("Read an artist's biography in one language")
            .description("Ask beside the artist's page when `overview_language` is another language than the reader's. Without a `text` the one of the page stays. Send the request again after a few seconds while `state` is `pending`, a few times at most.")
            .response::<200,Json<biography::Biography>>()
            .response::<400,Json<Problem>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/music/artists/{id}/concerts",get_with(concerts::read,|op|protected(op).id("musicArtistConcerts").tag("Library")
            .summary("Read an artist's concerts")
            .description("Coming concerts, and what was played at past ones with the library's own songs. Ask only when somebody opens the artist. Send the request again after a few seconds while `state` is `pending`, a few times at most.")
            .response::<200,Json<concerts::Concerts>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/items/{id}/facts",get_with(facts::read,|op|protected(op).id("itemFacts").tag("Library")
            .summary("Read what links an item to others")
            .description("Film and series facts include soundtracks, prizes, source works and places. Music facts include credits, labels, studios, song families and memberships. Ask beside the page. A group without entries is left out. Send the request again after `retry_after` seconds while `state` is `pending`, a few times at most.")
            .response::<200,Json<facts::Facts>>()
            .response::<404,Json<Problem>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/people/{id}/facts",get_with(facts::person,|op|protected(op).id("personFacts").tag("Library")
            .summary("Read the prizes of a person")
            .description("With the titles of the library that they were for. It is the answer of `/v1/items/{id}/facts` and works like it.")
            .response::<200,Json<facts::Facts>>()
            .response::<404,Json<Problem>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/music/artists/{id}/news",get_with(concerts::news,|op|protected(op).id("musicArtistNews").tag("Library")
            .summary("Read titles of music papers about an artist")
            .description("Stories of the last 30 days. Ask only when somebody opens the artist.")
            .response::<200,Json<concerts::News>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/music/artists/{id}/videos",get_with(music_lookup::videos,|op|protected(op).id("musicArtistVideos").tag("Library")
            .summary("Read an artist's official videos")
            .description("Asks the metadata service on first use and keeps the answer. Send the request again while `state` is `pending`.")
            .response::<200,Json<music_lookup::MusicVideos>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/items/{id}/chapters",get_with(reading::chapters,|op|protected(op).id("audiobookChapters").tag("Library")
            .summary("Read a page of audiobook chapters and account progress")
            .response::<200,Json<reading::ChapterPage>>().response::<404,Json<Problem>>()))
        .api_route("/v1/listens",put_with(progress::listens::save,|op|protected(op).id("reportListens").tag("Playback")
            .summary("Report plays of songs, such as ones made without the server").response::<200,Json<progress::listens::ListenResults>>()))
        .api_route("/v1/items/{id}/progress",put_with(progress::save,|op|protected(op).id("progress").tag("Playback")
            .summary("Save the current user's playback or reading position").response::<200,Json<Item>>().response::<204,()>().response::<400,Json<Problem>>()))
        .api_route("/v1/files/{id}/artwork", get_with(files::artwork, |op| {
            protected(op).id("localArtwork").tag("Library")
                .summary("Read an image from a granted library")
                .response_with::<200, Bytes, _>(|r| {
                    media_types(r, &["image/jpeg", "image/png", "image/webp", "image/gif"])
                })
                .response::<409, Json<Problem>>()
                .response::<503, Json<Problem>>()
        }))
        .api_route("/v1/files/{id}/ticket",post_with(files::ticket,|op|protected(op).id("ticket").tag("Playback")
            .summary("Create a URL for a player that cannot set authorization headers").response::<200,Json<files::Ticket>>()))
        .api_route("/v1/files/{id}/ticket",delete_with(files::release,|op|protected(op).id("releaseTicket").tag("Playback")
            .summary("End a file ticket of this sign-in before it expires").response::<204,()>()))
        .api_route("/v1/files/{id}/content", get_with(files::content, |op| {
            request_header(op, "Range", "A single byte range, for example bytes=0-4095.")
                .with(protected)
                .security_requirement(TICKET_SECURITY)
                .id("content").tag("Playback")
                .summary("Stream a local file or a single byte range")
                .description("GET and HEAD support Range. A file ticket takes precedence over a bearer token when both are supplied. The response media type depends on the file.")
                .response_with::<200, Bytes, _>(|r| {
                    response_header(media_types(r, &["*/*"]), "Accept-Ranges", "bytes")
                })
                .response_with::<206, Bytes, _>(|r| {
                    response_header(media_types(r, &["*/*"]), "Accept-Ranges", "bytes")
                        .with(|r| response_header(r, "Content-Range", "The served byte range and full file length."))
                })
                .response::<409, Json<Problem>>()
                .response_with::<416, (), _>(|r| {
                    response_header(r, "Content-Range", "The full file length, in the form bytes */length.")
                        .description("Invalid or unsatisfiable byte range")
                })
                .response::<503, Json<Problem>>()
        }))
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
    peer: Peer,
    State(pool): State<PgPool>,
    Json(input): Json<Credentials>,
) -> Result<Json<Login>, ApiError> {
    if input.client_name.as_ref().is_some_and(|s| {
        s.trim() != s || s.is_empty() || s.chars().count() > 80 || s.chars().any(char::is_control)
    }) {
        return Err(invalid());
    }
    let token = sign_in(
        &pool,
        &peer,
        input.username,
        input.password,
        input.client_name,
        None,
    )
    .await?;
    Ok(Json(Login { token }))
}

/// Check a password and start a sign-in, within the limits on wrong attempts.
pub(super) async fn sign_in(
    pool: &PgPool,
    peer: &Peer,
    username: String,
    password: String,
    client_name: Option<String>,
    app: Option<account::App>,
) -> Result<String, ApiError> {
    let attempt = Attempt::new(peer, &username, client_name.as_deref());
    // PostgreSQL refuses to look for such a name. Other control characters are
    // refused for new accounts only: an older one may have them.
    let impossible = username.contains('\0');
    let mut limited = attempt.wait().is_some();
    let mut slot = None;
    if !limited {
        slot = Some(match app {
            Some(_) => app_slot().await?,
            None => (password_slot()?, None),
        });
        // Others can have failed while this one waited for its place.
        limited = attempt.wait().is_some();
    }
    let (token, known_account) = if limited || impossible {
        (None, false)
    } else {
        account::login(pool, &username, password, client_name, app)
            .await
            .map_err(ApiError::unavailable)?
    };
    if let Some(token) = token {
        attempt.accepted();
        return Ok(token);
    }
    // Counted before the place is free, so that the next one sees it.
    attempt.refused(limited, known_account);
    drop(slot);
    let username = (!impossible).then_some(username);
    // Afterwards, so the answer takes as long for a name that does not exist.
    let pool = pool.clone();
    tokio::spawn(async move {
        if let Err(error) = note_refusal(&pool, username.as_deref(), attempt, limited).await {
            tracing::warn!(%error, "could not record a refused sign-in");
        }
    });
    Err(if limited {
        ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too_many_attempts")
    } else {
        ApiError::new(StatusCode::UNAUTHORIZED, "invalid_credentials")
    })
}

async fn note_refusal(
    pool: &PgPool,
    name: Option<&str>,
    attempt: Attempt,
    limited: bool,
) -> sqlx::Result<()> {
    let account: Option<(Uuid, String)> = match name {
        Some(name) => {
            sqlx::query_as("SELECT id,username FROM accounts WHERE username=$1")
                .bind(name)
                .fetch_optional(pool)
                .await?
        }
        None => None,
    };
    if let (Some((id, _)), false) = (&account, limited) {
        let mut conn = pool.acquire().await?;
        crate::db::audit(&mut conn, Some(*id), "account.sign_in_failed", id).await?;
    }
    attempt.note(account.map(|(_, name)| name), limited);
    Ok(())
}

/// Sign-in and password changes share this limit on password checks.
static SLOTS: Semaphore = Semaphore::const_new(4);

fn busy() -> ApiError {
    ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy")
}

fn password_slot() -> Result<SemaphorePermit<'static>, ApiError> {
    SLOTS.try_acquire().map_err(|_| busy())
}

/// Some apps sign in several times at once, so theirs wait for a place. Only
/// two of them reach the shared places, so that Heya's own sign-ins get one.
async fn app_slot() -> Result<(SemaphorePermit<'static>, Option<SemaphorePermit<'static>>), ApiError>
{
    static WAITING: Semaphore = Semaphore::const_new(16);
    static APPS: Semaphore = Semaphore::const_new(2);
    const WAIT: std::time::Duration = std::time::Duration::from_secs(10);
    let _waiting = WAITING.try_acquire().map_err(|_| busy())?;
    let places = async {
        let app = APPS.acquire().await.ok()?;
        Some((SLOTS.acquire().await.ok()?, Some(app)))
    };
    tokio::time::timeout(WAIT, places)
        .await
        .ok()
        .flatten()
        .ok_or_else(busy)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PasswordChange {
    current_password: String,
    password: String,
    /// Also revoke the personal API tokens of this account.
    #[serde(default)]
    revoke_api_tokens: bool,
}

async fn change_password(
    SignedIn(session): SignedIn,
    peer: Peer,
    State(pool): State<PgPool>,
    Json(input): Json<PasswordChange>,
) -> Result<StatusCode, ApiError> {
    account::validate_new_password(&input.password).map_err(|_| invalid())?;
    // A wrong current password counts like a wrong sign-in: a stolen session
    // must not be a way around the limit.
    let attempt = Attempt::new(&peer, &session.username, None);
    let mut limited = attempt.wait().is_some();
    let mut slot = None;
    if !limited {
        slot = Some(password_slot()?);
        // Others can have failed before this one got its place.
        limited = attempt.wait().is_some();
    }
    if limited {
        attempt.refused(true, true);
        attempt.note(Some(session.username), true);
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
        ));
    }
    let changed = account::change_password(
        &pool,
        session.user,
        session.id,
        input.current_password,
        input.password,
        input.revoke_api_tokens,
    )
    .await
    .map_err(ApiError::unavailable)?;
    // Not 401: the session itself is still valid.
    if !changed {
        // Counted before the place is free, so that the next one sees it.
        attempt.refused(false, true);
        drop(slot);
        attempt.note(Some(session.username), false);
        // The list of attempts is in memory. This line stays after a restart,
        // so a stolen session leaves a trace.
        let mut conn = pool.acquire().await?;
        let user = session.user;
        crate::db::audit(&mut conn, Some(user), "account.password_refused", user).await?;
        return Err(ApiError::new(StatusCode::FORBIDDEN, "wrong_password"));
    }
    attempt.forget_failures();
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, JsonSchema)]
struct SignedOut {
    revoked: i64,
}

async fn sign_out_others(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<Json<SignedOut>, ApiError> {
    let mut tx = pool.begin().await?;
    let revoked = account::revoke(
        &mut *tx,
        account::Revoke::Others {
            user: session.user,
            keep: session.id,
            tokens: false,
        },
    )
    .await?;
    crate::db::audit(
        &mut tx,
        Some(session.user),
        "account.sessions_revoked",
        session.user,
    )
    .await?;
    tx.commit().await?;
    Ok(Json(SignedOut { revoked }))
}

async fn logout(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<StatusCode, ApiError> {
    account::revoke(
        &pool,
        account::Revoke::One {
            id: session.id,
            owner: Some(session.user),
        },
    )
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
    counted_libraries(&pool, session.user, session.rights.age, None)
        .await
        .map(Json)
}

/// The account's libraries, or those of some kinds, with how many titles each
/// has. A title counts once in its library, as browsing that library shows it.
async fn counted_libraries(
    pool: &PgPool,
    user: Uuid,
    age: crate::rights::Age,
    kinds: Option<&[&str]>,
) -> Result<Vec<Library>, ApiError> {
    let libraries: Vec<Uuid> = sqlx::query_scalar(
        "SELECT g.library_id FROM library_access g JOIN libraries l ON l.id=g.library_id
         WHERE g.account_id=$1 AND l.removed_at IS NULL AND ($2::text[] IS NULL OR l.kind=ANY($2))",
    )
    .bind(user)
    .bind(kinds)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)?;
    let copies = browse::left_out_titles(pool, &libraries, age).await?;
    sqlx::query_as(
        // The kept counts know nothing of ages.
        concat!(
            // The copies are counted once. A long list, looked up for each
            // library, costs more than the rest of the query.
            "WITH hidden AS MATERIALIZED (SELECT library_id,count(*) AS roots FROM entities
                 WHERE id IN (SELECT unnest($2::uuid[])) AND parent_id IS NULL
                 GROUP BY library_id)
             SELECT l.id,l.name,l.kind,
                CASE WHEN (SELECT age_ceiling($1))=32767 THEN coalesce(sum(c.roots),0)::bigint
                    -coalesce((SELECT h.roots FROM hidden h WHERE h.library_id=l.id),0)
                ELSE (SELECT count(*) FROM entities b
                      WHERE b.library_id=l.id AND b.parent_id IS NULL AND b.available
                        AND b.id NOT IN (SELECT unnest($2::uuid[]))",
            age_open!("b", "$1"),
            ") END AS roots
             FROM library_access g JOIN libraries l ON l.id=g.library_id
             LEFT JOIN library_counts c ON c.library_id=l.id
             WHERE g.account_id=$1 AND l.id=ANY($3) AND l.removed_at IS NULL
             GROUP BY l.id ORDER BY lower(l.name),l.id"
        ),
    )
    .bind(user)
    .bind(&copies)
    .bind(&libraries)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)
}

#[derive(Deserialize, JsonSchema, Default)]
struct Filter {
    /// Include all levels and compact playback sources for native catalog browsing.
    flat: Option<bool>,
    library_id: Option<Uuid>,
    parent_id: Option<Uuid>,
    kind: Option<String>,
    /// Music facts: `label:<id>`, `place:<id>`, `person:<id>:<role>` or `covers:owned`.
    fact: Option<String>,
    /// Case-insensitive title and creator search, including children.
    q: Option<String>,
    /// Only unfinished items with saved progress.
    continuing: Option<bool>,
    limit: Option<i64>,
    offset: Option<i64>,
}

/// The newest addition to a show: the files that arrived together.
#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(in crate::http) struct RecentlyAdded {
    /// series: the whole show is new. season: a season is new. episodes or
    /// episode: an existing season has more.
    #[schemars(extend("enum" = ["series", "season", "episodes", "episode"]))]
    pub(in crate::http) kind: String,
    pub(in crate::http) added_at: chrono::DateTime<chrono::Utc>,
    /// How many episodes arrived: of the whole show for series, else of the season.
    pub(in crate::http) episodes: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::http) season_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::http) season_number: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::http) episode_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::http) episode_number: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::http) episode_title: Option<String>,
}

impl Item {
    pub(in crate::http) fn is_track(&self) -> bool {
        self.kind == "track"
    }

    /// The album of a track, the season of an episode, and so on.
    pub(in crate::http) fn parent(&self) -> Option<Uuid> {
        self.parent_id
    }
}

/// A local trailer. Ask for a ticket for the file as for any extra.
#[derive(Serialize, JsonSchema)]
pub(in crate::http) struct Trailer {
    id: Uuid,
    duration_ms: Option<i64>,
}

/// An artist who performs a song.
#[derive(Serialize, JsonSchema)]
struct SongPerformer {
    id: Uuid,
    title: String,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(in crate::http) struct Item {
    /// The local trailer of a Home banner title, null without one. Absent on
    /// every other row.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    trailer: Option<Option<Trailer>>,
    #[serde(flatten)]
    #[sqlx(skip)]
    display: display::Display,
    /// Use album gain and keep track boundaries in this album sequence.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    album_playback: bool,
    /// What is new in a show on a recently added shelf.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::http) recently_added: Option<RecentlyAdded>,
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
    /// The country that the rating is from. Absent for one set by hand.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    content_rating_country: Option<String>,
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
    /// An episode's position across all regular seasons, where one is known.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    absolute_number: Option<i32>,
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
    pub(in crate::http) id: Uuid,
    library_id: Uuid,
    parent_id: Option<Uuid>,
    kind: String,
    title: String,
    creator: Option<String>,
    /// Who performs a song, in the credited order, when that is not only the
    /// artist of its album.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    performers: Vec<SongPerformer>,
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

use crate::rights::age_open;

macro_rules! visible {
    ($($filter:tt)+) => {concat!("SELECT i.id,i.library_id,i.parent_id,
    CASE WHEN i.kind='series' THEN CASE WHEN tv.anime THEN 'anime' ELSE 'tv' END ELSE i.kind END AS kind,
    i.display_title AS title,
    CASE WHEN i.kind='album' THEN parent.display_title WHEN i.kind='track' THEN artist.display_title END AS creator,
    i.year,
    tr.disc_number AS disc,
    coalesce(tr.track_number,ep.episode_number,se.season_number) AS number,
    CASE WHEN i.kind IN ('artist','album','series','season') THEN
        (SELECT count(*) FROM entities child WHERE child.parent_id=i.id AND child.available) ELSE 0 END children,
    p.position*(i.kind<>'track')::int AS position,
    CASE WHEN p.reading_spine_item IS NOT NULL THEN 'chapter' ELSE p.position_unit END AS unit,
    coalesce(p.continue_hidden,false) AS continue_hidden, p.finished, ps.season_number AS season,
    p.updated_at AS progress_at,
    CASE WHEN m.match_state='needs_review' THEN 'needs_selection' ELSE m.match_state END AS metadata_state,
    CASE WHEN i.kind='track' THEN coalesce(p.play_count,0)::bigint END AS play_count,
    CASE WHEN i.kind='track' THEN p.last_played_at END AS last_played_at,
    i.added_at, NULL::text AS content_rating, NULL::text AS resolution,
    i.hdr, false AS dolby_vision, false AS hdr10_plus, false AS atmos,
    CASE WHEN i.kind='book' AND p.reading_file_id IS NOT NULL THEN jsonb_build_object(
        'reader', jsonb_build_object('file',p.reading_file_id,'locator',
            CASE WHEN p.reading_spine_item IS NOT NULL AND p.reading_progression IS NOT NULL
            THEN jsonb_build_object('href',p.reading_spine_item,'progression',p.reading_progression) END))
    END AS reading_state,
    CASE WHEN p.finished OR (i.kind<>'track' AND p.position>0) OR p.reading_progression>0 THEN p.updated_at
        WHEN i.kind='track' THEN p.last_played_at END AS viewed_at,
    CASE WHEN i.kind IN ('movie','series','episode','book','audiobook','track') THEN
      CASE WHEN p.finished THEN 'watched'
           WHEN (i.kind<>'track' AND p.position>0) OR p.reading_progression>0 THEN 'in_progress'
           ELSE 'unwatched' END
    END AS watch_state,
    parent.display_title AS parent_title, series.display_title AS series_title,
    coalesce(source.duration_ms,i.duration_ms) AS duration_ms,
    CASE WHEN i.kind IN ('track','audiobook','movie','episode') THEN source.id IS NOT NULL END AS playable
    FROM entities i JOIN library_access a ON a.library_id=i.library_id AND a.account_id=$1
    JOIN libraries lib ON lib.id=i.library_id AND lib.removed_at IS NULL
    LEFT JOIN entities parent ON parent.id=i.parent_id AND parent.library_id=i.library_id AND parent.available
    LEFT JOIN entities series ON series.id=parent.parent_id AND i.kind='episode'
        AND series.library_id=i.library_id AND series.available
    LEFT JOIN entities artist ON artist.id=parent.parent_id AND i.kind='track'
        AND artist.library_id=i.library_id AND artist.available
    LEFT JOIN tv_series tv ON tv.id=i.id
    LEFT JOIN tv_seasons se ON se.id=i.id
    LEFT JOIN tv_seasons ps ON i.kind='episode' AND ps.id=parent.id
    LEFT JOIN tv_episodes ep ON ep.id=i.id
    LEFT JOIN music_tracks tr ON tr.id=i.id
    LEFT JOIN entity_progress p ON p.entity_id=i.id AND p.account_id=$1
    LEFT JOIN entity_metadata m ON m.entity_id=i.id
    LEFT JOIN LATERAL (
      SELECT f.id,f.duration_ms FROM entity_files s JOIN library_files f ON f.id=s.file_id
      JOIN library_paths root ON root.id=f.library_path_id AND root.library_id=i.library_id
      WHERE i.kind IN ('track','audiobook','movie','episode') AND s.entity_id=i.id
        AND ",available_source!("i.kind"),"
      ORDER BY s.part_number,(f.probed_at IS NOT NULL) DESC,f.id LIMIT 1
    ) source ON true
    WHERE i.available ", crate::rights::age_open!("i", "$1"), $($filter)+)};
}

/// The display records of songs, their albums and their artists, as
/// `POST /v1/browse/resolve` gives them.
pub(in crate::http) async fn song_items(
    pool: &PgPool,
    user: Uuid,
    songs: &[Uuid],
) -> Result<Vec<Item>, ApiError> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT k FROM entities t JOIN entities a ON a.id=t.parent_id
         CROSS JOIN LATERAL unnest(ARRAY[t.id,a.id,a.parent_id]) k
         WHERE t.id=ANY($1) AND k IS NOT NULL",
    )
    .bind(songs)
    .fetch_all(pool)
    .await?;
    let mut items: Vec<Item> = sqlx::query_as(visible!("AND i.id=ANY($2)"))
        .bind(user)
        .bind(ids)
        .fetch_all(pool)
        .await?;
    display::decorate_selection(
        pool,
        user,
        &mut items,
        true,
        display::Facts::Of(None),
        &mut Default::default(),
    )
    .await?;
    Ok(items)
}

mod browse;
mod compat;
pub(super) use artwork::{
    address_source, cover_address, poster_address, slot_address, still_address, still_text_address,
};
pub(super) use browse::{SmartRules, SongPage, album_copies, queue_page};
pub(in crate::http) use browse::{
    VideoMatches, left_out, listed_songs, page_of, songs_by_rules, stats_of, video_matches,
};
pub(super) use compat::{
    Picture, PictureFormat, artwork_of, next_episodes, picture, portrait_picture, show_places,
};
pub(crate) use display::art_address as artwork_address;
pub(crate) use display::choose as choose_artwork;
mod progress;
pub(in crate::http) mod reading;

/// The items among these that the account may see, read in one statement. None
/// of their display facts, which playing a list does not need.
pub(in crate::http) async fn seen_items(
    pool: &PgPool,
    account: Uuid,
    ids: &[Uuid],
) -> sqlx::Result<Vec<Item>> {
    sqlx::query_as(visible!("AND i.id=ANY($2)"))
        .bind(account)
        .bind(ids)
        .fetch_all(pool)
        .await
}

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
    if let Some(requested) = album.filter(|_| row.parent_id != album) {
        let (albums, _) = album_copies(pool, account, requested).await?;
        if !row.parent_id.is_some_and(|id| albums.contains(&id)) {
            return Err(hidden());
        }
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
        display::Facts::All,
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
                FROM entities s JOIN library_access a USING(library_id)
                JOIN libraries lib ON lib.id=s.library_id AND lib.removed_at IS NULL
                JOIN tv_seasons ts ON ts.id=s.id
                WHERE a.account_id=$1 AND s.parent_id=$2 AND s.library_id=$3 AND s.kind='season' AND s.available
                WINDOW listing AS (ORDER BY ts.season_number,s.sort_title,s.id)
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
            SELECT CASE WHEN ts.season_number=0 THEN s.id ELSE s.parent_id END AS id,
                   s.library_id, CASE WHEN ts.season_number=0 THEN 'season' ELSE 'series' END AS kind
            FROM entities s JOIN library_access a USING(library_id)
            JOIN libraries lib ON lib.id=s.library_id AND lib.removed_at IS NULL
            JOIN tv_seasons ts ON ts.id=s.id
            JOIN entities r ON r.id=s.parent_id AND r.available AND r.library_id=s.library_id
            WHERE a.account_id=$1 AND s.id=$2 AND s.kind='season' AND s.available AND r.kind='series'
         ), ",
        include_str!("client/episode_progress.sql"),
        ", ",
        include_str!("client/episode_order.sql"),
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
    let fact = f
        .fact
        .as_deref()
        .map(music_fact_filter::Filter::parse)
        .transpose()?
        .unwrap_or_default();
    // A list of one kind by title is picked first and built after: building
    // every song of a large library to keep fifty takes many seconds.
    if f.parent_id.is_none()
        && fact.kind.is_none()
        && q.is_empty()
        && !f.continuing.unwrap_or(false)
        && let Some(kind) = f.kind.as_deref()
    {
        let ids = titled(&pool, session.user, &f, kind).await?;
        let mut rows: Vec<Item> =
            sqlx::query_as(visible!("AND i.id=ANY($2) ORDER BY i.sort_title,i.id"))
                .bind(session.user)
                .bind(ids)
                .fetch_all(&pool)
                .await?;
        display::decorate(&pool, session.user, &mut rows, f.flat.unwrap_or(false)).await?;
        return Ok(Json(rows));
    }
    let sql=visible!("
        AND ($2::uuid IS NULL OR i.library_id=$2)
        AND (CASE WHEN $3::uuid IS NOT NULL THEN i.parent_id=$3
              ELSE i.parent_id IS NULL OR $4<>'' OR $5::text IS NOT NULL OR $6 OR $9 OR $10::text IS NOT NULL END)
        AND ($4='' OR i.search_terms ILIKE $4 ESCAPE '!' OR i.display_title ILIKE $4 ESCAPE '!')
        AND ($5 IS NULL OR CASE WHEN i.kind='series'
            THEN CASE WHEN tv.anime THEN 'anime' ELSE 'tv' END ELSE i.kind END=$5)
        AND ($10::text IS NULL OR i.id IN (
            WITH fact_input(account,kind,id,role) AS (VALUES ($1::uuid,$10::text,$11::uuid,$12::text)) ",
        include_str!("client/music_fact_items.sql"),
        "))
        AND (NOT $6 OR ((p.position>0 OR p.reading_progression>0) AND i.kind<>'track'
            AND NOT p.finished AND NOT p.continue_hidden
            AND (i.kind NOT IN ('movie','episode') OR p.position>=",
            resume_floor!("coalesce(source.duration_ms,i.duration_ms)"),
            ")))
        ORDER BY CASE WHEN $6 THEN p.updated_at END DESC NULLS LAST,
            CASE WHEN $3 IS NOT NULL AND i.kind='album' THEN i.year END DESC NULLS LAST,
            CASE WHEN $3 IS NOT NULL THEN tr.disc_number END,
            CASE WHEN $3 IS NOT NULL THEN coalesce(tr.track_number,ep.episode_number,se.season_number) END,
            i.sort_title,i.id LIMIT $7 OFFSET $8");
    let flat = f.flat.unwrap_or(false);
    let pattern = if q.is_empty() {
        String::new()
    } else {
        format!(
            "%{}%",
            q.replace('!', "!!").replace('%', "!%").replace('_', "!_")
        )
    };
    let mut rows: Vec<Item> = sqlx::query_as(sql)
        .bind(session.user)
        .bind(f.library_id)
        .bind(f.parent_id)
        .bind(pattern)
        .bind(f.kind)
        .bind(f.continuing.unwrap_or(false))
        .bind(f.limit.unwrap_or(50).clamp(1, 200))
        .bind(f.offset.unwrap_or_default().max(0))
        .bind(flat)
        .bind(fact.kind)
        .bind(fact.id)
        .bind(fact.role)
        .fetch_all(&pool)
        .await?;
    display::decorate(&pool, session.user, &mut rows, flat).await?;
    Ok(Json(rows))
}

/// The IDs of one page of a kind, by title: each library's own first ones from
/// its title index, then merged.
async fn titled(pool: &PgPool, account: Uuid, f: &Filter, kind: &str) -> sqlx::Result<Vec<Uuid>> {
    let limit = f.limit.unwrap_or(50).clamp(1, 200);
    let offset = f.offset.unwrap_or_default().clamp(0, i64::MAX / 2);
    sqlx::query_scalar(concat!(
        "SELECT x.id FROM libraries lib
         JOIN library_access a ON a.library_id=lib.id AND a.account_id=$1
         CROSS JOIN LATERAL (
            SELECT i.id,i.sort_title FROM entities i
            WHERE i.library_id=lib.id AND i.available
                AND i.kind=CASE WHEN $3 IN ('tv','anime') THEN 'series' ELSE $3 END
                -- A series is asked for as `tv` or `anime`. No join, so that
                -- the rows keep the order of the index.
                AND $3<>'series' AND (i.kind<>'series' OR $3=CASE WHEN
                    (SELECT tv.anime FROM tv_series tv WHERE tv.id=i.id)
                    THEN 'anime' ELSE 'tv' END) ",
        age_open!("i", "$1"),
        " ORDER BY i.sort_title,i.id LIMIT $4+$5
         ) x
         WHERE lib.removed_at IS NULL AND ($2::uuid IS NULL OR lib.id=$2)
         ORDER BY x.sort_title,x.id LIMIT $4 OFFSET $5"
    ))
    .bind(account)
    .bind(f.library_id)
    .bind(kind)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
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
    #[sqlx(skip)]
    probe: Option<Value>,
    available: bool,
}
#[derive(Serialize, JsonSchema)]
struct Detail {
    item: Item,
    sources: Vec<Source>,
    /// Trailers and other extra videos of a movie, series or season. They are not playback
    /// sources. Play one with `POST /v1/files/{id}/ticket`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    extras: Vec<crate::library::extras::Extra>,
    /// Song credits, release tags and recording identifiers. Only present for tracks.
    #[serde(skip_serializing_if = "Option::is_none")]
    recording: Option<recording::RecordingInfo>,
    /// Album credits and per-track credits and works. Only expanded on music detail pages.
    #[serde(skip_serializing_if = "Option::is_none")]
    music: Option<music_detail::MusicDetail>,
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
        sqlx::query_as(concat!(
            "SELECT f.id,s.part_number AS position,f.size_bytes,
                    coalesce(lower(substring(f.path from '[.]([^/.]+)$')),'') AS extension,",
            available_source!("$3::text"),
            " AS available
             FROM entity_files s JOIN library_files f ON f.id=s.file_id
             JOIN library_paths root ON root.id=f.library_path_id AND root.library_id=$2
             WHERE s.entity_id=$1 AND f.status<>'missing'
             ORDER BY s.part_number,(f.probed_at IS NOT NULL) DESC,f.id",
        ))
        .bind(id)
        .bind(item.library_id)
        .bind(&item.kind)
        .fetch_all(&pool)
        .await
        .map_err(ApiError::unavailable)?
    };
    let source_ids: Vec<_> = sources.iter().map(|source| source.id).collect();
    let mut facts = display::load_facts(&pool, &source_ids).await?;
    for source in &mut sources {
        source.probe = facts.remove(&source.id).map(|facts| facts.probe);
    }
    if matches!(item.kind.as_str(), "episode" | "movie") {
        for src in sources.iter_mut().filter(|s| s.available) {
            if let Some(probe) = &src.probe {
                src.markers = crate::library::markers::for_file(&pool, src.id, probe).await?;
            }
        }
    }
    let document_key = sqlx::query_scalar::<_, String>(
        "SELECT document_key FROM entity_metadata WHERE entity_id=$1 AND document_key IS NOT NULL",
    )
    .bind(id)
    .fetch_optional(&pool)
    .await?;
    let mut metadata = match document_key {
        Some(key) => Some(
            crate::metadata::document(&key)
                .await
                .map_err(ApiError::unavailable)?,
        ),
        None => None,
    };
    let links = metadata
        .as_mut()
        .and_then(Value::as_object_mut)
        .and_then(|edition| edition.remove("display_links"));
    let edits = sqlx::query_as::<_, (String, String)>(
        "SELECT key,value FROM entity_overrides WHERE entity_id=$1 ORDER BY key",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    let local_edits = Value::Object(
        edits
            .into_iter()
            .map(|(key, value)| {
                let value = if key == "year" {
                    value
                        .parse::<i32>()
                        .map(Value::from)
                        .unwrap_or_else(|_| Value::String(value))
                } else {
                    Value::String(value)
                };
                (key, value)
            })
            .collect(),
    );
    display::decorate(&pool, session.user, std::slice::from_mut(&mut item), false).await?;
    let record = metadata
        .as_ref()
        .and_then(|edition| edition.get("record"))
        .unwrap_or(&Value::Null);
    display::apply(&mut item, record, &local_edits);
    display::extras::add(&mut item, record, &local_edits);
    display::detail_credits(&pool, &mut item).await?;
    if let Some(Value::Object(links)) = links
        && let Some(details) = item.display.details.as_object_mut()
    {
        for (key, value) in links {
            details.entry(key).or_insert(value);
        }
    }
    video_neighbors(&pool, session.user, &mut item).await?;
    if item.kind == "track"
        && let Some(file) = item.display.best_audio
    {
        sources.sort_by_key(|src| src.id != file);
    }
    let recording = (item.kind == "track").then(|| {
        let probe = sources
            .iter()
            .find(|src| src.available)
            .and_then(|src| src.probe.as_ref())
            .unwrap_or(&Value::Null);
        recording::RecordingInfo::new(probe, record)
    });
    let music = music_detail::load(&pool, session.user, id, item.library_id, &item.kind).await?;
    let extras_of = match item.kind.as_str() {
        "movie" => Some((item.id, false, None)),
        "tv" | "anime" => Some((item.id, true, None)),
        "season" => item
            .parent_id
            .zip(item.number)
            .map(|(series, number)| (series, true, Some(number))),
        _ => None,
    };
    let extras = match extras_of {
        Some((owner, series, season)) => {
            let mut extras =
                crate::library::extras::list(&pool, item.library_id, owner, series, season).await?;
            if !extras.is_empty() {
                let ids: Vec<_> = extras.iter().map(|extra| extra.id).collect();
                let mut pictures = extra_pictures(&pool, session.user, owner, &ids).await?;
                for extra in &mut extras {
                    extra.picture = pictures.remove(&extra.id);
                }
            }
            extras
        }
        None => Vec::new(),
    };
    Ok(Json(Detail {
        item,
        sources,
        extras,
        recording,
        music,
        metadata,
        local_edits,
    }))
}
