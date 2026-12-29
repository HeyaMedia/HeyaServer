//! Libraries with `marker_detection` queue their own work: one job per season
//! that has a new or changed episode. River arguments carry a digest of the
//! season's files, so one set of files is queued once.

use std::time::Duration;

use anyhow::Result;
use riverqueue::Client;
use sqlx::PgPool;
use uuid::Uuid;

use super::{Detect, segments};

/// Season jobs that can wait or run at one time.
const OUTSTANDING: i64 = 16;

pub async fn maintain(pool: &PgPool) -> Result<()> {
    let client = Client::builder(pool.clone()).build()?;
    let mut timer = tokio::time::interval(Duration::from_secs(30));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        if let Err(error) = fill(pool, &client).await {
            tracing::warn!(target: "heya::library::markers::auto", %error, "could not queue marker detection");
        }
    }
}

async fn fill(pool: &PgPool, client: &Client) -> Result<()> {
    let mut tx = pool.begin().await?;
    let locked: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtextextended('heya.markers.auto',0))",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !locked {
        return Ok(());
    }
    let libraries: Vec<Uuid> = sqlx::query_scalar(
        "SELECT l.id FROM libraries l JOIN libraries_config c ON c.library_id=l.id
         WHERE l.removed_at IS NULL AND l.kind IN ('tv','anime') AND c.library_path_id IS NULL
           AND c.key='marker_detection' AND c.value='true'",
    )
    .fetch_all(&mut *tx)
    .await?;
    // Turning detection off drops the season jobs that still wait.
    sqlx::query(
        "WITH dropped AS (
             DELETE FROM river_job WHERE kind='detect_markers' AND args ? 'season'
               AND state IN ('available','scheduled','retryable','pending')
               AND NOT metadata ? 'requested' AND NOT (args->>'id')::uuid=ANY($1)
             RETURNING id
         )
         UPDATE task_runs SET finished_at=greatest(clock_timestamp(),started_at),outcome='cancelled'
         WHERE record_type='task' AND job_key IN (SELECT id FROM dropped) AND finished_at IS NULL",
    )
    .bind(&libraries)
    .execute(&mut *tx)
    .await?;
    if !libraries.is_empty() {
        let outstanding: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM river_job WHERE kind='detect_markers' AND args ? 'season'
               AND state IN ('available','scheduled','running','retryable','pending')",
        )
        .fetch_one(&mut *tx)
        .await?;
        let room = OUTSTANDING - outstanding;
        // This looks at every episode that still waits, so it is not worth it for
        // one season. The next pass can try again.
        if room * 2 >= OUTSTANDING {
            sqlx::query("SET LOCAL statement_timeout='60s'")
                .execute(&mut *tx)
                .await?;
            for (id, season, files) in segments::pending(&mut tx, &libraries, room).await? {
                let job = Detect {
                    id,
                    season: Some(season),
                    files: Some(files),
                };
                super::insert(client, &mut tx, job, 2).await?;
            }
        }
    }
    tx.commit().await?;
    Ok(())
}
