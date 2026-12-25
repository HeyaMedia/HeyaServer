//! An account's ListenBrainz and Last.fm connections, its synced playlists and
//! the server's Last.fm application. Tokens, keys and secrets are write-only.
use aide::axum::{
    ApiRouter,
    routing::{get_with, post_with},
};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    super::{
        ApiError,
        admin::{self, Admin, errors},
        client::SignedIn,
    },
    signed_in,
};
use crate::scrobble::{self, Failure, Token, history, lastfm, playlists};

#[derive(Serialize, JsonSchema)]
pub(super) struct Scrobbling {
    /// Null until the account stores a token.
    listenbrainz: Option<scrobble::Connection>,
    /// Null until the account allows this server at Last.fm.
    lastfm: Option<lastfm::Connection>,
    /// Whether an administrator entered the server's Last.fm API key.
    lastfm_available: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ConnectListenBrainz {
    /// The user token from the ListenBrainz settings page.
    #[schemars(with = "String")]
    token: Token,
}

fn not_connected() -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "not_connected")
}

pub(super) async fn read(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<Json<Scrobbling>, ApiError> {
    Ok(Json(Scrobbling {
        listenbrainz: scrobble::status(&pool, session.user).await?,
        lastfm: lastfm::status(&pool, session.user).await?,
        lastfm_available: lastfm::configured(&pool).await?,
    }))
}

pub(super) async fn connect(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Json(input): Json<ConnectListenBrainz>,
) -> Result<Json<Scrobbling>, ApiError> {
    let user_name = scrobble::validate(&input.token)
        .await
        .map_err(|failure| match failure {
            Failure::Refused | Failure::Rejected => {
                ApiError::new(StatusCode::BAD_REQUEST, "token_refused")
            }
            Failure::Later(_) => {
                ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable")
            }
        })?;
    scrobble::connect(&pool, session.user, &input.token, &user_name)
        .await
        .map_err(ApiError::unavailable)?;
    read(SignedIn(session), State(pool)).await
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ListenBrainzSettings {
    /// Send loved and unloved songs.
    loves: bool,
}

pub(super) async fn settings(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Json(input): Json<ListenBrainzSettings>,
) -> Result<Json<Scrobbling>, ApiError> {
    if !scrobble::set_loves(&pool, session.user, input.loves).await? {
        return Err(not_connected());
    }
    read(SignedIn(session), State(pool)).await
}

pub(super) async fn disconnect(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<StatusCode, ApiError> {
    scrobble::disconnect(&pool, session.user).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, JsonSchema)]
pub(super) struct HistoryImport {
    /// Null before the first import since the server started.
    import: Option<history::Import>,
}

pub(super) async fn import_status(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<Json<HistoryImport>, ApiError> {
    Ok(Json(HistoryImport {
        import: history::progress(&pool, session.user).await?,
    }))
}

fn started(
    import: anyhow::Result<Option<history::Import>>,
) -> Result<(StatusCode, Json<HistoryImport>), ApiError> {
    let import = import
        .map_err(ApiError::unavailable)?
        .ok_or_else(not_connected)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(HistoryImport {
            import: Some(import),
        }),
    ))
}

pub(super) async fn start_import(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<(StatusCode, Json<HistoryImport>), ApiError> {
    started(history::start(&pool, session.user).await)
}

#[derive(Serialize, JsonSchema)]
struct LastFmAuthorization {
    /// The Last.fm page where the listener allows this server.
    url: String,
    /// Send this back after the listener allowed it. It works once.
    token: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ConnectLastFm {
    /// The token of `authorizeLastFm`, after the listener allowed it.
    token: String,
}

fn lastfm_failed(failure: Failure) -> ApiError {
    match failure {
        Failure::Refused | Failure::Rejected => {
            ApiError::new(StatusCode::BAD_REQUEST, "token_refused")
        }
        Failure::Later(_) => ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
}

fn not_configured() -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "not_configured")
}

async fn authorize(
    SignedIn(_): SignedIn,
    State(pool): State<PgPool>,
) -> Result<Json<LastFmAuthorization>, ApiError> {
    let (url, token) = lastfm::authorize(&pool)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(not_configured)?
        .map_err(lastfm_failed)?;
    Ok(Json(LastFmAuthorization { url, token }))
}

async fn connect_lastfm(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Json(input): Json<ConnectLastFm>,
) -> Result<Json<Scrobbling>, ApiError> {
    if input.token.is_empty()
        || input.token.len() > 128
        || !input.token.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_input"));
    }
    lastfm::connect(&pool, session.user, &input.token)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(not_configured)?
        .map_err(lastfm_failed)?;
    read(SignedIn(session), State(pool)).await
}

async fn lastfm_settings(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Json(input): Json<ListenBrainzSettings>,
) -> Result<Json<Scrobbling>, ApiError> {
    if !lastfm::set_loves(&pool, session.user, input.loves).await? {
        return Err(not_connected());
    }
    read(SignedIn(session), State(pool)).await
}

async fn disconnect_lastfm(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<StatusCode, ApiError> {
    lastfm::disconnect(&pool, session.user).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn lastfm_import_status(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<Json<HistoryImport>, ApiError> {
    Ok(Json(HistoryImport {
        import: history::lastfm_progress(&pool, session.user).await?,
    }))
}

async fn start_lastfm_import(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<(StatusCode, Json<HistoryImport>), ApiError> {
    started(history::start_lastfm(&pool, session.user).await)
}

#[derive(Serialize, JsonSchema)]
struct LastFmApplication {
    /// Whether an API key and secret are stored. They are never returned.
    configured: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LastFmKeys {
    /// The API key of the server's Last.fm API account.
    #[schemars(with = "String")]
    api_key: Token,
    /// Its shared secret.
    #[schemars(with = "String")]
    secret: Token,
}

async fn application(
    _: Admin,
    State(pool): State<PgPool>,
) -> Result<Json<LastFmApplication>, ApiError> {
    Ok(Json(LastFmApplication {
        configured: lastfm::configured(&pool).await?,
    }))
}

async fn store_application(
    pool: &PgPool,
    actor: &Admin,
    keys: Option<(&Token, &Token)>,
) -> Result<(), ApiError> {
    let mut tx = pool.begin().await?;
    lastfm::set_app(&mut tx, keys)
        .await
        .map_err(ApiError::unavailable)?;
    let action = if keys.is_some() {
        "lastfm.configured"
    } else {
        "lastfm.removed"
    };
    admin::audit(&mut tx, actor, action, "lastfm").await?;
    tx.commit().await?;
    Ok(())
}

async fn configure_application(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(input): Json<LastFmKeys>,
) -> Result<Json<LastFmApplication>, ApiError> {
    if !input.api_key.application() || !input.secret.application() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_input"));
    }
    store_application(&pool, &actor, Some((&input.api_key, &input.secret))).await?;
    application(actor, State(pool)).await
}

async fn remove_application(
    actor: Admin,
    State(pool): State<PgPool>,
) -> Result<StatusCode, ApiError> {
    store_application(&pool, &actor, None).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn sync_failed(error: anyhow::Error) -> ApiError {
    let Some(code) = playlists::code(&error) else {
        return ApiError::unavailable(error);
    };
    let status = match code {
        "not_found" | "remote_missing" => StatusCode::NOT_FOUND,
        "token_refused" => StatusCode::BAD_REQUEST,
        "service_unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::CONFLICT,
    };
    ApiError::new(status, code)
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "ScrobblePlaylistPath")]
struct PlaylistPath {
    id: Uuid,
}

#[derive(Serialize, JsonSchema)]
struct PlaylistSyncState {
    /// Null when the playlist is not synced.
    sync: Option<playlists::Status>,
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
struct LinkPlaylist {
    /// An existing ListenBrainz playlist of the account. Without it a new
    /// private playlist is created there.
    remote_id: Option<Uuid>,
}

async fn sync_status(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<PlaylistPath>,
) -> Result<Json<PlaylistSyncState>, ApiError> {
    let sync = playlists::status(&pool, session.user, path.id)
        .await
        .map_err(sync_failed)?;
    Ok(Json(PlaylistSyncState { sync }))
}

async fn link_playlist(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<PlaylistPath>,
    Json(input): Json<LinkPlaylist>,
) -> Result<Json<PlaylistSyncState>, ApiError> {
    let sync = playlists::link(&pool, session.user, path.id, input.remote_id)
        .await
        .map_err(sync_failed)?;
    Ok(Json(PlaylistSyncState { sync }))
}

async fn sync_playlist(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<PlaylistPath>,
) -> Result<Json<PlaylistSyncState>, ApiError> {
    let sync = playlists::run(&pool, session.user, path.id)
        .await
        .map_err(sync_failed)?;
    Ok(Json(PlaylistSyncState { sync }))
}

async fn unlink_playlist(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<PlaylistPath>,
) -> Result<StatusCode, ApiError> {
    playlists::unlink(&pool, session.user, path.id)
        .await
        .map_err(sync_failed)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remote_playlists(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<Json<playlists::Available>, ApiError> {
    playlists::available(&pool, session.user)
        .await
        .map(Json)
        .map_err(sync_failed)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ImportPlaylist {
    remote_id: Uuid,
    /// Becomes the ID of the new playlist, so a repeat creates nothing.
    op_id: Uuid,
}

#[derive(Serialize, JsonSchema)]
struct ImportedPlaylist {
    playlist_id: Uuid,
}

async fn import_playlist(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Json(input): Json<ImportPlaylist>,
) -> Result<Json<ImportedPlaylist>, ApiError> {
    if input.op_id.is_nil() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_input"));
    }
    let playlist_id = playlists::import(&pool, session.user, input.remote_id, input.op_id)
        .await
        .map_err(sync_failed)?;
    Ok(Json(ImportedPlaylist { playlist_id }))
}

async fn queue_loves(
    pool: PgPool,
    account: Uuid,
    service: scrobble::Service,
) -> Result<(StatusCode, Json<scrobble::QueuedLoves>), ApiError> {
    let queued = scrobble::queue_loves(&pool, account, service)
        .await
        .map_err(ApiError::unavailable)?
        .map_err(|refused| match refused {
            scrobble::LovesRefused::NotConnected => not_connected(),
            scrobble::LovesRefused::Off => ApiError::new(StatusCode::CONFLICT, "loves_off"),
        })?;
    Ok((StatusCode::ACCEPTED, Json(queued)))
}

async fn send_listenbrainz_loves(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<(StatusCode, Json<scrobble::QueuedLoves>), ApiError> {
    queue_loves(pool, session.user, scrobble::Service::ListenBrainz).await
}

async fn send_lastfm_loves(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<(StatusCode, Json<scrobble::QueuedLoves>), ApiError> {
    queue_loves(pool, session.user, scrobble::Service::LastFm).await
}

/// The Last.fm, loved song and playlist sync routes.
pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/account/scrobbling/lastfm/authorize",
            post_with(authorize, |op| {
                errors::<409>(signed_in(op), &["not_configured"])
                    .id("authorizeLastFm")
                    .tag("Profile")
                    .summary("Get the Last.fm page where the listener allows this server")
                    .response::<200, Json<LastFmAuthorization>>()
            }),
        )
        .api_route(
            "/v1/account/scrobbling/lastfm",
            aide::axum::routing::put_with(connect_lastfm, |op| {
                let op = errors::<400>(signed_in(op), &["invalid_input", "token_refused"]);
                errors::<409>(op, &["not_configured"])
                    .id("connectLastFm")
                    .tag("Profile")
                    .summary("Store a Last.fm session and send songs completed from now on")
                    .response::<200, Json<Scrobbling>>()
            })
            .patch_with(lastfm_settings, |op| {
                errors::<409>(signed_in(op), &["not_connected"])
                    .id("configureLastFm")
                    .tag("Profile")
                    .summary("Turn the sending of loved songs to Last.fm on or off")
                    .response::<200, Json<Scrobbling>>()
            })
            .delete_with(disconnect_lastfm, |op| {
                signed_in(op)
                    .id("disconnectLastFm")
                    .tag("Profile")
                    .summary("Forget the Last.fm session and stop sending songs")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/account/scrobbling/lastfm/import",
            get_with(lastfm_import_status, |op| {
                signed_in(op)
                    .id("readLastFmImport")
                    .tag("Profile")
                    .summary("Read the progress of the Last.fm history import")
                    .response::<200, Json<HistoryImport>>()
            })
            .post_with(start_lastfm_import, |op| {
                errors::<409>(signed_in(op), &["not_connected"])
                    .id("startLastFmImport")
                    .tag("Profile")
                    .summary("Add past Last.fm listens of songs here to the play history")
                    .response::<202, Json<HistoryImport>>()
            }),
        )
        .api_route(
            "/v1/account/scrobbling/listenbrainz/loves",
            post_with(send_listenbrainz_loves, |op| {
                errors::<409>(signed_in(op), &["not_connected", "loves_off"])
                    .id("sendListenBrainzLoves")
                    .tag("Profile")
                    .summary("Queue every loved song to send to ListenBrainz")
                    .response::<202, Json<scrobble::QueuedLoves>>()
            }),
        )
        .api_route(
            "/v1/account/scrobbling/lastfm/loves",
            post_with(send_lastfm_loves, |op| {
                errors::<409>(signed_in(op), &["not_connected", "loves_off"])
                    .id("sendLastFmLoves")
                    .tag("Profile")
                    .summary("Queue every loved song to send to Last.fm")
                    .response::<202, Json<scrobble::QueuedLoves>>()
            }),
        )
        .api_route(
            "/v1/admin/lastfm",
            get_with(application, |op| {
                admin::admin(op, "adminReadLastFm")
                    .summary("Read whether the server has a Last.fm API key")
                    .response::<200, Json<LastFmApplication>>()
            })
            .put_with(configure_application, |op| {
                errors::<400>(admin::admin(op, "adminConfigureLastFm"), &["invalid_input"])
                    .summary("Store the server's Last.fm API key and secret")
                    .response::<200, Json<LastFmApplication>>()
            })
            .delete_with(remove_application, |op| {
                admin::admin(op, "adminRemoveLastFm")
                    .summary("Forget the server's Last.fm API key and secret")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/playlists/{id}/sync",
            get_with(sync_status, |op| {
                signed_in(op)
                    .id("readPlaylistSync")
                    .tag("Profile")
                    .summary("Read how a playlist is synced with ListenBrainz")
                    .response::<200, Json<PlaylistSyncState>>()
            })
            .put_with(link_playlist, |op| {
                errors::<409>(
                    signed_in(op),
                    &[
                        "not_connected",
                        "smart_playlist",
                        "linked_elsewhere",
                        "remote_forbidden",
                        "busy",
                    ],
                )
                .id("linkPlaylistSync")
                .tag("Profile")
                .summary("Sync a playlist with a new or existing ListenBrainz playlist")
                .response::<200, Json<PlaylistSyncState>>()
            })
            .post_with(sync_playlist, |op| {
                errors::<409>(signed_in(op), &["not_connected", "not_linked", "busy"])
                    .id("runPlaylistSync")
                    .tag("Profile")
                    .summary("Sync a linked playlist now")
                    .response::<200, Json<PlaylistSyncState>>()
            })
            .delete_with(unlink_playlist, |op| {
                signed_in(op)
                    .id("unlinkPlaylistSync")
                    .tag("Profile")
                    .summary("Stop syncing a playlist and keep both copies")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/account/scrobbling/listenbrainz/playlists",
            get_with(remote_playlists, |op| {
                errors::<409>(signed_in(op), &["not_connected"])
                    .id("listListenBrainzPlaylists")
                    .tag("Profile")
                    .summary("List the account's own and generated ListenBrainz playlists")
                    .response::<200, Json<playlists::Available>>()
            })
            .post_with(import_playlist, |op| {
                errors::<409>(signed_in(op), &["not_connected", "op_id_used", "busy"])
                    .id("importListenBrainzPlaylist")
                    .tag("Profile")
                    .summary("Create a playlist here that syncs or follows a ListenBrainz one")
                    .response::<200, Json<ImportedPlaylist>>()
            }),
        )
}
