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
pub struct HistoryQuery {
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
#[schemars(rename = "ListeningHistory")]
pub struct History {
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

pub async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<History>, ApiError> {
    let limit = limit(query.limit)?;
    let before = query.before.as_deref().map(cursor).transpose()?;
    let mut entries: Vec<Progress> = sqlx::query_as(
        "SELECT i.id, i.kind, p.position, p.finished, p.last_played_at AS updated_at,
                CASE WHEN i.kind = 'track' THEN p.play_count::bigint END AS play_count,
                CASE WHEN i.kind = 'track' THEN p.last_played_at END AS last_played_at
         FROM account_items p
         JOIN entities i ON i.id = p.entity_id
         JOIN libraries l ON l.id = i.library_id AND l.removed_at IS NULL
         JOIN library_access a ON a.account_id = p.account_id AND a.library_id = i.library_id
         WHERE p.position_unit IS NOT NULL AND p.account_id = $1 AND i.available AND p.position_unit = 'ms'
           AND p.last_played_at IS NOT NULL AND i.kind IN ('track', 'audiobook')
           AND (p.last_played_at, p.entity_id) < (coalesce($2::timestamptz,'infinity'), $3::uuid)
         ORDER BY p.last_played_at DESC, p.entity_id DESC LIMIT $4",
    )
    .bind(session.user)
    .bind(before.map(|(at, _)| at))
    .bind(before.map(|(_, id)| id))
    .bind(limit + 1)
    .fetch_all(&pool)
    .await?;
    let podcast: Vec<(String, String, i64, bool, DateTime<Utc>)> = sqlx::query_as(
        "WITH listened AS NOT MATERIALIZED (
            SELECT p.feed_key,p.episode_key,p.position_ms,p.played,p.last_played_at
            FROM podcast_state p JOIN podcast_state f ON f.account_id=p.account_id
              AND f.feed_url=p.feed_url AND f.episode_key IS NULL
            WHERE p.account_id=$1 AND p.episode_key IS NOT NULL AND p.last_played_at IS NOT NULL
         ) SELECT * FROM listened WHERE last_played_at=$2
         UNION ALL (SELECT * FROM listened WHERE last_played_at<coalesce($2::timestamptz,'infinity')
             ORDER BY last_played_at DESC FETCH FIRST $3 ROWS WITH TIES)",
    )
    .bind(session.user)
    .bind(before.map(|(at, _)| at))
    .bind(limit + 1)
    .fetch_all(&pool)
    .await?;
    entries.extend(
        podcast
            .into_iter()
            .filter_map(|(feed, episode, position, finished, at)| {
                let id = crate::http::listen::episode_id(&feed, &episode);
                if before.is_some_and(|cursor| (at, id) >= cursor) {
                    return None;
                }
                Some(Progress {
                    id,
                    kind: "podcast_episode".into(),
                    position,
                    finished,
                    updated_at: at,
                    play_count: None,
                    last_played_at: None,
                })
            }),
    );
    entries.sort_unstable_by_key(|row| std::cmp::Reverse((row.updated_at, row.id)));
    let next = if entries.len() > limit as usize {
        entries.truncate(limit as usize);
        entries
            .last()
            .map(|row| format!("{}/{}", row.updated_at.to_rfc3339(), row.id))
    } else {
        None
    };
    Ok(Json(History { entries, next }))
}
