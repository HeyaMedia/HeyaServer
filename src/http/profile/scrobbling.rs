//! An account's ListenBrainz connection. The token is write-only.
use axum::{Json, extract::State, http::StatusCode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::super::{ApiError, client::SignedIn};
use crate::scrobble::{self, Failure, Token};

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

pub(super) async fn disconnect(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<StatusCode, ApiError> {
    scrobble::disconnect(&pool, session.user).await?;
    Ok(StatusCode::NO_CONTENT)
}
