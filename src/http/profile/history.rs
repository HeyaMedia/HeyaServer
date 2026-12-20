use axum::{
    Json,
    extract::{Query, State},
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::{ApiError, Session, invalid, limit};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct HistoryQuery {
    before: Option<String>,
    limit: Option<i64>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "ListeningProgress")]
struct Progress {
    id: Uuid,
    kind: String,
    position: i64,
    finished: bool,
    updated_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    play_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_played_at: Option<DateTime<Utc>>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct History {
    entries: Vec<Progress>,
    next: Option<String>,
}

fn cursor(value: &str) -> Result<(DateTime<Utc>, Uuid), ApiError> {
    let (time, id) = value.split_once('/').ok_or_else(invalid)?;
    Ok((
        time.parse().map_err(|_| invalid())?,
        id.parse().map_err(|_| invalid())?,
    ))
}

pub(super) async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<History>, ApiError> {
    let limit = limit(query.limit)?;
    let before = query.before.as_deref().map(cursor).transpose()?;
    let mut entries: Vec<Progress> = sqlx::query_as(
        "SELECT i.id, i.kind, p.position, p.finished, p.updated_at,
         CASE WHEN i.kind='track' THEN coalesce((p.reading_state#>>'{music,play_count}')::bigint,0) END AS play_count,
         CASE WHEN i.kind='track' THEN (p.reading_state#>>'{music,last_played_at}')::timestamptz END AS last_played_at
         FROM media_progress p
         JOIN media_item i ON i.id = p.item_id
         JOIN library_access a ON a.account_id = p.account_id AND a.library_id = i.library_id
         LEFT JOIN media_item parent ON parent.id = i.parent_id
            AND parent.library_id = i.library_id AND parent.available
         WHERE p.account_id = $1 AND i.available AND p.unit = 'ms'
           AND (p.position > 0 OR p.finished)
           AND (i.kind IN ('track', 'audiobook', 'podcast_episode')
                OR (i.kind = 'episode' AND parent.kind = 'podcast'))
           AND ($2::timestamptz IS NULL OR (p.updated_at, p.item_id) < ($2, $3::uuid))
         ORDER BY p.updated_at DESC, p.item_id DESC LIMIT $4",
    )
    .bind(session.user)
    .bind(before.map(|(at, _)| at))
    .bind(before.map(|(_, id)| id))
    .bind(limit + 1)
    .fetch_all(&pool)
    .await?;
    let next = if entries.len() > limit as usize {
        entries.pop();
        entries
            .last()
            .map(|row| format!("{}/{}", row.updated_at.to_rfc3339(), row.id))
    } else {
        None
    };
    Ok(Json(History { entries, next }))
}
