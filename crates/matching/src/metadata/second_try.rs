//! Search every unmatched artist, album and song once more when the queue has
//! run empty. By then its artist and album are known, the joint names are
//! split, and the rules can be newer than those of its first search.

use super::{checks, work::ACTIVE_LIBRARIES};
use anyhow::Result;
use sqlx::{PgPool, postgres::PgAdvisoryLock};
use std::time::Duration;
use uuid::Uuid;

/// Count up when new matching rules make another search worth it.
const JOB: &str = "second_try:1";
const PAUSE: Duration = Duration::from_secs(60);
/// The sources gain records, so ask again at times.
const AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Fewer open items than this count as an empty queue. A few always wait for
/// a slow source.
const OPEN: i64 = 200;
/// Items of one round. The next round waits until these have an answer.
const ROUND: i64 = 300;

pub(super) async fn run(pool: &PgPool) {
    loop {
        if let Err(error) = pass(pool).await {
            tracing::warn!(target: "heya::metadata::second_try", %error, "could not search the unmatched music again");
        }
        tokio::time::sleep(PAUSE).await;
    }
}

async fn pass(pool: &PgPool) -> Result<()> {
    let lock = PgAdvisoryLock::new("heya:metadata:second-try");
    let Some(_guard) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok(());
    };
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (SELECT FROM entity_metadata m
         JOIN entities e ON e.id=m.entity_id AND e.available
         WHERE m.match_state IN ('queued','pending') AND m.kind IN ('artist','album','track')
         LIMIT $1) open",
    )
    .bind(OPEN)
    .fetch_one(pool)
    .await?;
    if open >= OPEN {
        return Ok(());
    }
    // Artists first, then albums: their match helps what is below them. What
    // someone chose or dismissed by hand stays.
    let sql = format!(
        "WITH due AS (
             SELECT m.entity_id FROM {ACTIVE_LIBRARIES}
             JOIN entities e ON e.library_id=l.id AND e.available
             JOIN entity_metadata m ON m.entity_id=e.id
               AND m.match_state IN ('no_match','needs_review','failed')
             LEFT JOIN steps c ON c.family='check' AND c.entity_id=m.entity_id AND c.step='{JOB}'
             WHERE l.kind='music' AND m.kind IN ('artist','album','track')
               AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
               AND (c.due_at IS NULL OR c.due_at<=now())
             ORDER BY CASE m.kind WHEN 'artist' THEN 0 WHEN 'album' THEN 1 ELSE 2 END,m.entity_id
             LIMIT {ROUND} FOR UPDATE OF m SKIP LOCKED)
         UPDATE entity_metadata m SET match_state='queued',next_retry_at=now(),attempts=0,
             last_error=NULL,lookup_request_key=NULL,refresh_request_key=NULL,
             lookup_retry_key=gen_random_uuid()
         FROM due WHERE m.entity_id=due.entity_id RETURNING m.entity_id"
    );
    let items: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await?;
    if !items.is_empty() {
        tracing::info!(target: "heya::metadata::second_try", items = items.len(), "searching unmatched music once more");
        let items: Vec<_> = items.into_iter().map(|id| (id, String::new())).collect();
        checks::save(pool, JOB, &items, AGE).await?;
    }
    Ok(())
}
