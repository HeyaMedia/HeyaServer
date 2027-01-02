//! Only granted libraries are visible. Never serialize a local filesystem path.

// Playback can probe a newly published video on first play. Keep this rule
// identical for cards, details and the next episode. Progress writes still
// require a completed probe.
#[macro_export]
macro_rules! available_source {
    ($kind:literal) => {
        concat!(
            "(f.status='ok' AND NOT f.rescan_needed AND (f.probed_at IS NOT NULL OR (",
            $kind,
            " IN ('movie','episode','music_video') AND f.class='primary' AND f.inspection_pending
              AND f.last_error IS NULL AND f.size_bytes>=16)))"
        )
    };
}

/// The place in a film or an episode, in milliseconds, below which there is
/// nothing to resume: it starts from the beginning and does not stand in
/// Continue watching for it. 30 s, or 5 % of a video where that is less. The
/// stored place stays as it is. `episode_progress.sql` holds the same rule.
#[macro_export]
macro_rules! resume_floor {
    ($duration:literal) => {
        concat!("least(30000,coalesce(nullif(", $duration, ",0)/20,30000))")
    };
}
pub use crate::resume_floor;

/// [`resume_floor`] for a row that has been read.
pub fn resume_floor_ms(duration: Option<i64>) -> i64 {
    duration
        .filter(|ms| *ms > 0)
        .map_or(30_000, |ms| (ms / 20).min(30_000))
}

pub mod artwork;
pub use artwork::person_portrait;
pub(crate) use artwork::rejudge_covers;
#[cfg(unix)]
pub use artwork::shown as shown_pictures;
pub use artwork::{
    BesideFile, PreviewQuery, beside, cover_url, preview_url, prune_uploads, remote_poster,
    remote_poster_query, remote_poster_source, save_upload, upload_preview,
};
pub use artwork::{PictureQuery, credit_portraits, portrait};
pub(crate) use artwork::{in_use, item_pictures, sweep as sweep_artwork, warm as warm_artwork};
pub use artwork::{judge_covers, sweep_uploads};
pub mod display;
pub use display::audio_label;
pub use display::extras::{FURTHER, automatic, further};
pub mod lyrics;
pub(crate) use lyrics::kana_spelled;
pub use lyrics::{
    SERVICES as LYRICS_SERVICES, SETTING as LYRICS_SETTING, WORDS_FIRST as LYRICS_WORDS_FIRST,
    service_names as lyrics_services, translation as lyrics_translation,
    words_first as lyrics_words_first,
};
pub mod facts;
pub use facts::{watch_books, watch_places};
pub mod music_artist;
pub mod music_detail;
pub mod music_fact_filter;
pub mod music_files;
pub mod music_lookup;
pub mod waveform;
pub use music_detail::{preferred_file, preferred_files};
pub use music_files::{copy_files, picked_file, same_recording, with_pick};
pub use music_lookup::{LineUp, line_up};
pub use waveform::{Audible, audible, audible_of};
pub mod music_people;
pub(crate) use music_people::lists::{edited as credits_edited, follow as list_credits};
pub mod recording;
pub mod two_step;
use aide::{
    OperationInput,
    axum::{ApiRouter, routing::get_with},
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
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use tokio::sync::{Semaphore, SemaphorePermit};
use uuid::Uuid;

use super::{
    ApiError, Problem, files,
    sign_in::{Attempt, Peer},
};
use crate::account;

pub fn unauthorized() -> ApiError {
    ApiError::new(StatusCode::UNAUTHORIZED, "invalid_session")
}
pub fn hidden() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found")
}
pub fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_input")
}

#[derive(Clone)]
pub struct Session {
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
pub struct SignedIn(pub Session);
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
pub struct Identity {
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

pub fn protected(op: TransformOperation<'_>) -> TransformOperation<'_> {
    op.security_requirement("session")
        .response::<401, Json<Problem>>()
        .response::<404, Json<Problem>>()
}

/// [`protected`] for a route that takes [`SignedIn`].
pub fn signed_in(op: TransformOperation<'_>) -> TransformOperation<'_> {
    super::admin::errors::<403>(protected(op), &["sign_in_required"])
}

#[derive(Serialize, JsonSchema)]
pub struct Profile {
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

pub async fn profile(
    session: Session,
    State(pool): State<PgPool>,
) -> Result<Json<Profile>, ApiError> {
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

#[derive(Deserialize, JsonSchema)]
pub struct Credentials {
    /// User-facing client label. Omit for an unnamed device. Maximum 80 characters.
    client_name: Option<String>,
    username: String,
    password: String,
    /// Authenticator code or recovery code when the account uses two-step sign-in.
    #[serde(default, deserialize_with = "optional_code")]
    code: Option<String>,
}

fn optional_code<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Ok(
        Option::<Value>::deserialize(deserializer)?.map(|value| match value {
            Value::String(code) => code,
            _ => String::new(),
        }),
    )
}

#[derive(Serialize, JsonSchema)]
pub struct Login {
    token: String,
}

pub async fn login(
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
        input.code,
        input.client_name,
        None,
    )
    .await?;
    Ok(Json(Login { token }))
}

/// Check a password and start a sign-in, within the limits on wrong attempts.
pub async fn sign_in(
    pool: &PgPool,
    peer: &Peer,
    username: String,
    password: String,
    code: Option<String>,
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
    let result = if limited || impossible {
        account::Login::WrongPassword {
            known_account: false,
        }
    } else {
        account::login(pool, &username, password, code, client_name, app)
            .await
            .map_err(ApiError::unavailable)?
    };
    let known_account = match result {
        account::Login::SignedIn(token) => {
            attempt.accepted();
            return Ok(token);
        }
        account::Login::CodeRequired => {
            return Err(ApiError::new(StatusCode::UNAUTHORIZED, "code_required"));
        }
        account::Login::WrongCode => {
            attempt.refused(false, true);
            attempt.note(Some(username), false);
            return Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "two_step_code_wrong",
            ));
        }
        account::Login::CodeLimited => {
            attempt.refused(true, true);
            attempt.note(Some(username), true);
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_attempts",
            ));
        }
        account::Login::WrongPassword { known_account } => known_account,
    };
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

pub fn busy() -> ApiError {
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
pub struct PasswordChange {
    current_password: String,
    password: String,
    /// Also revoke the personal API tokens of this account.
    #[serde(default)]
    revoke_api_tokens: bool,
}

pub async fn change_password(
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

fn check_wait(attempt: &Attempt, username: &str) -> Result<(), ApiError> {
    if attempt.wait().is_some() {
        attempt.refused(true, true);
        attempt.note(Some(username.to_owned()), true);
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
        ));
    }
    Ok(())
}

async fn current_password(
    pool: &PgPool,
    session: &Session,
    attempt: &Attempt,
    password: String,
) -> Result<Transaction<'static, Postgres>, ApiError> {
    check_wait(attempt, &session.username)?;
    let _slot = password_slot()?;
    check_wait(attempt, &session.username)?;
    let password_hash = account::checked_password(pool, session.user, password)
        .await
        .map_err(ApiError::unavailable)?;
    let Some(password_hash) = password_hash else {
        attempt.refused(false, true);
        attempt.note(Some(session.username.clone()), false);
        let mut conn = pool.acquire().await?;
        crate::db::audit(
            &mut conn,
            Some(session.user),
            "account.password_refused",
            session.user,
        )
        .await?;
        return Err(ApiError::new(StatusCode::FORBIDDEN, "wrong_password"));
    };
    locked_account(pool, session, Some(&password_hash)).await
}

async fn locked_account(
    pool: &PgPool,
    session: &Session,
    password_hash: Option<&str>,
) -> Result<Transaction<'static, Postgres>, ApiError> {
    let mut tx = pool.begin().await?;
    let locked: Option<bool> = sqlx::query_scalar(
        "SELECT $2::text IS NULL OR password_hash=$2 FROM accounts
         WHERE id=$1 AND NOT disabled FOR NO KEY UPDATE",
    )
    .bind(session.user)
    .bind(password_hash)
    .fetch_optional(&mut *tx)
    .await?;
    let live: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM account_sessions WHERE id=$1 AND account_id=$2
         AND NOT api_token AND NOT read_only AND revoked_at IS NULL AND expires_at>clock_timestamp())",
    )
    .bind(session.id)
    .bind(session.user)
    .fetch_one(&mut *tx)
    .await?;
    match locked {
        Some(true) if live => Ok(tx),
        Some(false) if live => Err(ApiError::new(StatusCode::FORBIDDEN, "wrong_password")),
        _ => Err(unauthorized()),
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UsernameChange {
    username: String,
    password: String,
}

pub async fn change_username(
    SignedIn(session): SignedIn,
    peer: Peer,
    State(pool): State<PgPool>,
    Json(input): Json<UsernameChange>,
) -> Result<StatusCode, ApiError> {
    validate_username(&input.username)?;
    let attempt = Attempt::new(&peer, &session.username, None);
    let mut tx = current_password(&pool, &session, &attempt, input.password).await?;
    rename_account(
        &mut tx,
        session.user,
        session.user,
        &input.username,
        "account.username_changed",
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub fn validate_username(username: &str) -> Result<(), ApiError> {
    if !account::valid_username(username) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_username",
        ));
    }
    Ok(())
}

/// The caller has locked the account and checked who may change it.
pub async fn rename_account(
    conn: &mut PgConnection,
    account: Uuid,
    actor: Uuid,
    username: &str,
    action: &'static str,
) -> Result<(), ApiError> {
    let changed = sqlx::query("UPDATE accounts SET username=$2 WHERE id=$1 AND username<>$2")
        .bind(account)
        .bind(username)
        .execute(&mut *conn)
        .await
        .map_err(|error| {
            if error
                .as_database_error()
                .is_some_and(|db| db.is_unique_violation())
            {
                return ApiError::new(StatusCode::CONFLICT, "username_taken");
            }
            error.into()
        })?;
    if changed.rows_affected() != 0 {
        crate::db::audit(conn, Some(actor), action, account).await?;
        super::note_change(conn, Some(account), "/v1/sessions/current").await?;
        super::note_change(conn, None, "/v1/admin/users").await?;
    }
    Ok(())
}

#[derive(Serialize, JsonSchema)]
pub struct SignedOut {
    revoked: i64,
}

pub async fn sign_out_others(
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

pub async fn logout(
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
pub struct Library {
    pub id: Uuid,
    pub name: String,
    pub kind: String,
    pub roots: i64,
}

pub async fn libraries(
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
             LEFT JOIN library_deltas c ON c.measure='titles' AND c.library_id=l.id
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

/// The newest addition to a show: the files that arrived together.
#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub struct RecentlyAdded {
    /// series: the whole show is new. season: a season is new. episodes or
    /// episode: an existing season has more.
    #[schemars(extend("enum" = ["series", "season", "episodes", "episode"]))]
    pub kind: String,
    pub added_at: chrono::DateTime<chrono::Utc>,
    /// How many episodes arrived: of the whole show for series, else of the season.
    pub episodes: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season_number: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_number: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_title: Option<String>,
}

impl Item {
    pub fn is_track(&self) -> bool {
        self.kind == "track"
    }

    /// The album of a track, the season of an episode, and so on.
    pub fn parent(&self) -> Option<Uuid> {
        self.parent_id
    }
}

/// A local trailer. Ask for a ticket for the file as for any extra.
#[derive(Serialize, JsonSchema)]
pub struct Trailer {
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
pub struct Item {
    /// The local trailer of a Home banner title, null without one. Absent on
    /// every other row.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    trailer: Option<Option<Trailer>>,
    #[serde(flatten)]
    #[sqlx(skip)]
    pub display: display::Display,
    /// Use album gain and keep track boundaries in this album sequence.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub album_playback: bool,
    /// What is new in a show on a recently added shelf.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recently_added: Option<RecentlyAdded>,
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
    pub resume_position: Option<i64>,
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_id: Option<Uuid>,
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season: Option<i32>,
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
    pub id: Uuid,
    pub library_id: Uuid,
    pub parent_id: Option<Uuid>,
    pub kind: String,
    pub title: String,
    pub creator: Option<String>,
    /// The one visible library artist matching the credit of a local music video.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist_id: Option<Uuid>,
    /// Who performs a song, in the credited order, when that is not only the
    /// artist of its album.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    performers: Vec<SongPerformer>,
    pub year: Option<i32>,
    disc: Option<i32>,
    pub number: Option<i32>,
    children: i64,
    position: Option<i64>,
    continue_hidden: bool,
    unit: Option<String>,
    finished: Option<bool>,
    metadata_state: Option<String>,
    parent_title: Option<String>,
    pub series_title: Option<String>,
    /// Length of the first usable source or the known runtime.
    pub duration_ms: Option<i64>,
    /// Whether a media item has a non-retired, successfully inspected source.
    pub playable: Option<bool>,
}

use crate::rights::age_open;

#[macro_export]
macro_rules! visible {
    ($($filter:tt)+) => {concat!("SELECT i.id,i.library_id,i.parent_id,
    CASE WHEN i.kind='series' THEN CASE WHEN spec.anime THEN 'anime' ELSE 'tv' END ELSE i.kind END AS kind,
    i.display_title AS title,
    CASE WHEN i.kind='album' THEN parent.display_title WHEN i.kind='track' THEN artist.display_title
         WHEN i.kind='music_video' THEN (SELECT value FROM entity_fields d
             WHERE d.entity_id=i.id AND d.field_type='detail' AND d.key='music_video_artist' AND d.ordinal=0)
         END AS creator,
    i.year,
    CASE WHEN spec.kind='track' THEN spec.disc_number END AS disc,
    CASE spec.kind WHEN 'track' THEN spec.track_number WHEN 'episode' THEN spec.episode_number
         WHEN 'season' THEN spec.season_number END AS number,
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
    CASE WHEN i.kind IN ('movie','series','episode','music_video','book','audiobook','track') THEN
      CASE WHEN p.finished THEN 'watched'
           WHEN (i.kind<>'track' AND p.position>0) OR p.reading_progression>0 THEN 'in_progress'
           ELSE 'unwatched' END
    END AS watch_state,
    parent.display_title AS parent_title, series.display_title AS series_title,
    coalesce(source.duration_ms,i.duration_ms) AS duration_ms,
    CASE WHEN i.kind IN ('track','audiobook','movie','episode','music_video') THEN source.id IS NOT NULL END AS playable
    FROM entities i JOIN library_access a ON a.library_id=i.library_id AND a.account_id=$1
    JOIN libraries lib ON lib.id=i.library_id AND lib.removed_at IS NULL
    LEFT JOIN entities parent ON parent.id=i.parent_id AND parent.library_id=i.library_id AND parent.available
    LEFT JOIN entities series ON series.id=parent.parent_id AND i.kind='episode'
        AND series.library_id=i.library_id AND series.available
    LEFT JOIN entities artist ON artist.id=parent.parent_id AND i.kind='track'
        AND artist.library_id=i.library_id AND artist.available
    LEFT JOIN entity_specs spec ON spec.id=i.id AND spec.kind=i.kind
        AND spec.kind IN ('series','season','episode','track')
    LEFT JOIN entity_specs ps ON ps.kind='season' AND i.kind='episode' AND ps.id=parent.id
    LEFT JOIN account_items p ON p.position_unit IS NOT NULL AND p.entity_id=i.id AND p.account_id=$1
    LEFT JOIN entity_metadata m ON m.entity_id=i.id
    LEFT JOIN LATERAL (
      SELECT f.id,f.duration_ms FROM entity_files s JOIN library_files f ON f.id=s.file_id
      JOIN library_paths root ON root.id=f.library_path_id AND root.library_id=i.library_id
      WHERE i.kind IN ('track','audiobook','movie','episode','music_video') AND s.entity_id=i.id
        AND ",$crate::available_source!("i.kind"),"
      ORDER BY s.part_number,(f.probed_at IS NOT NULL) DESC,f.id LIMIT 1
    ) source ON true
    WHERE i.available ", $crate::rights::age_open!("i", "$1"), $($filter)+)};
}

/// The display records of songs, their albums and their artists, as
/// `POST /v1/browse/resolve` gives them.
pub async fn song_items(pool: &PgPool, user: Uuid, songs: &[Uuid]) -> Result<Vec<Item>, ApiError> {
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

pub mod browse;
mod compat;
pub use artwork::{
    address_source, cover_address, poster_address, slot_address, still_address, still_text_address,
};
pub use browse::{SmartRules, SongPage, album_copies};
pub use browse::{left_out, listed_songs, songs_by_rules};
pub use compat::{
    Picture, PictureFormat, artwork_of, next_episodes, picture, portrait_picture, show_places,
};
pub use display::art_address as artwork_address;
pub use display::choose as choose_artwork;
pub mod progress;
pub mod reading;

/// The items among these that the account may see, read in one statement. None
/// of their display facts, which playing a list does not need.
pub async fn seen_items(pool: &PgPool, account: Uuid, ids: &[Uuid]) -> sqlx::Result<Vec<Item>> {
    sqlx::query_as(visible!("AND i.id=ANY($2)"))
        .bind(account)
        .bind(ids)
        .fetch_all(pool)
        .await
}

pub async fn audio_item(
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

pub async fn play_item(pool: &PgPool, account: Uuid, item: Uuid) -> Result<Item, ApiError> {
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
pub async fn video_neighbors(pool: &PgPool, account: Uuid, item: &mut Item) -> sqlx::Result<()> {
    if item.kind == "season" {
        (item.previous_id, item.next_id) = sqlx::query_as(
            "SELECT previous,following FROM (
                SELECT s.id,lag(s.id) OVER listing AS previous,lead(s.id) OVER listing AS following
                FROM entities s JOIN library_access a USING(library_id)
                JOIN libraries lib ON lib.id=s.library_id AND lib.removed_at IS NULL
                JOIN entity_specs ts ON ts.kind='season' AND ts.id=s.id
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
            JOIN entity_specs ts ON ts.kind='season' AND ts.id=s.id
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
