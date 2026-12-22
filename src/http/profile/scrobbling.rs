//! An account's ListenBrainz connection. The token is write-only.
use axum::{Json, extract::State, http::StatusCode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::super::{ApiError, client::SignedIn};
use crate::scrobble::{self, Failure, Token, history};

#[derive(Serialize, JsonSchema)]
pub(super) struct Scrobbling {
    /// Null until the account stores a token.
    listenbrainz: Option<scrobble::Connection>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ConnectListenBrainz {
    /// The user token from the ListenBrainz settings page.
    #[schemars(with = "String")]
    token: Token,
}

pub(super) async fn read(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<Json<Scrobbling>, ApiError> {
    Ok(Json(Scrobbling {
        listenbrainz: scrobble::status(&pool, session.user).await?,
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
        return Err(ApiError::new(StatusCode::CONFLICT, "not_connected"));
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

pub(super) async fn import_status(SignedIn(session): SignedIn) -> Json<HistoryImport> {
    Json(HistoryImport {
        import: history::progress(session.user),
    })
}

pub(super) async fn start_import(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<(StatusCode, Json<HistoryImport>), ApiError> {
    let import = history::start(&pool, session.user)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "not_connected"))?;
    Ok((
        StatusCode::ACCEPTED,
        Json(HistoryImport {
            import: Some(import),
        }),
    ))
}
