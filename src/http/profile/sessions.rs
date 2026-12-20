use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use super::{ApiError, Identity, Session};

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(super) struct DeviceSession {
    id: Uuid,
    client_name: Option<String>,
    current: bool,
    created_at: crate::Timestamp,
    expires_at: crate::Timestamp,
    valid_tickets: i64,
}

pub(super) async fn list(
    session: Session,
    State(pool): State<PgPool>,
) -> Result<Json<Vec<DeviceSession>>, ApiError> {
    Ok(Json(
        sqlx::query_as(
            "SELECT s.id, s.client_name, s.digest = $2 AS current, s.created_at, s.expires_at,
                (SELECT count(*) FROM file_ticket t
                 WHERE t.session_digest = s.digest AND t.expires_at > now()) AS valid_tickets
             FROM login_session s
             WHERE s.account_id = $1 AND s.expires_at > now()
             ORDER BY s.created_at DESC, s.id",
        )
        .bind(session.user)
        .bind(session.digest)
        .fetch_all(&pool)
        .await?,
    ))
}

pub(super) async fn revoke(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode, ApiError> {
    sqlx::query("DELETE FROM login_session WHERE id = $1 AND account_id = $2 RETURNING id")
        .bind(id)
        .bind(session.user)
        .fetch_one(&pool)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
