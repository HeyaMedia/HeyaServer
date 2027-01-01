use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use super::{ApiError, Identity};
use crate::http::client::SignedIn;

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub struct DeviceSession {
    id: Uuid,
    client_name: Option<String>,
    /// The kind of app: `jellyfin` or `subsonic`. Null for Heya's own clients.
    app: Option<String>,
    current: bool,
    created_at: crate::Timestamp,
    /// When it last asked this server for something, to the minute.
    last_seen_at: Option<crate::Timestamp>,
    expires_at: crate::Timestamp,
    valid_tickets: i64,
}

pub async fn list(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<Json<Vec<DeviceSession>>, ApiError> {
    Ok(Json(
        sqlx::query_as(
            "SELECT s.id, s.device_name AS client_name, s.app, s.id = $2 AS current, s.created_at, s.last_seen_at, s.expires_at,
                (SELECT count(*) FROM playbacks t
                 WHERE t.account_session_id = s.id AND t.expires_at > now()) AS valid_tickets
             FROM account_sessions s
             WHERE s.account_id = $1 AND NOT s.api_token AND s.revoked_at IS NULL
               AND s.expires_at > now()
             ORDER BY s.created_at DESC, s.id",
        )
        .bind(session.user)
        .bind(session.id)
        .fetch_all(&pool)
        .await?,
    ))
}

pub async fn revoke(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode, ApiError> {
    let target = crate::account::Revoke::SignIn {
        id,
        user: session.user,
    };
    if crate::account::revoke(&pool, target).await? == 0 {
        return Err(sqlx::Error::RowNotFound.into());
    }
    Ok(StatusCode::NO_CONTENT)
}
