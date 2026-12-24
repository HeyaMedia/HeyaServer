//! Keep `entity_copies` true: the items that are the same title in several
//! libraries. Triggers note an item when its record, parent or number changes,
//! and this task works out only the groups of those.
use anyhow::Result;
use sqlx::PgPool;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const PAUSE: Duration = Duration::from_secs(2);
const BATCH: i64 = 500;

pub async fn follow(pool: PgPool, stop: CancellationToken) -> Result<()> {
    loop {
        let more = match pass(&pool).await {
            Ok(items) => items as i64 == BATCH,
            Err(error) => {
                tracing::warn!(%error, "could not group copies of the same title");
                false
            }
        };
        if !more {
            tokio::select! {
                () = stop.cancelled() => return Ok(()),
                () = tokio::time::sleep(PAUSE) => {}
            }
        } else if stop.is_cancelled() {
            return Ok(());
        }
    }
}

async fn pass(pool: &PgPool) -> sqlx::Result<usize> {
    let mut tx = pool.begin().await?;
    // Two passes at once could each miss what the other is about to write.
    if !sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtext('entity_copies'))")
        .fetch_one(&mut *tx)
        .await?
    {
        return Ok(0);
    }
    let changed: Vec<Uuid> = sqlx::query_scalar(
        "DELETE FROM entity_copies_due WHERE entity_id IN (
             SELECT entity_id FROM entity_copies_due LIMIT $1 FOR UPDATE SKIP LOCKED)
         RETURNING entity_id",
    )
    .bind(BATCH)
    .fetch_all(&mut *tx)
    .await?;
    if !changed.is_empty() {
        sqlx::query("SELECT entity_copies_refresh($1)")
            .bind(&changed)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    Ok(changed.len())
}
