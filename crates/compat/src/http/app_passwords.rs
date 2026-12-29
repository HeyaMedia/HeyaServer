//! Passwords for music apps, which the server makes.

use axum::{
    Json,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::{ApiError, profile::invalid};
use crate::http::{client::SignedIn, subsonic::password};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct NewAppPassword {
    /// The app and the device, such as `Amperfy, iPhone`. 1 to 80 characters
    /// after surrounding spaces are removed.
    name: String,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct CreatedAppPassword {
    /// Revoke it as a sign-in, with `DELETE /v1/sessions/{id}`.
    id: Uuid,
    name: String,
    /// What to type as the name in the app.
    username: String,
    /// No later request returns it.
    password: String,
    created_at: crate::Timestamp,
    /// It moves ahead while the app is used, up to a year after the start.
    expires_at: crate::Timestamp,
}

pub(super) async fn create(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Json(input): Json<NewAppPassword>,
) -> Result<Response, ApiError> {
    let name = input.name.trim();
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) {
        return Err(invalid());
    }
    let made = password::make(&pool, &session, name).await?;
    let answer = CreatedAppPassword {
        id: made.session,
        name: name.to_owned(),
        username: session.username,
        password: made.password.to_string(),
        created_at: made.created_at,
        expires_at: made.expires_at,
    };
    Ok((
        StatusCode::CREATED,
        [(header::CACHE_CONTROL, "private, no-store")],
        Json(answer),
    )
        .into_response())
}
