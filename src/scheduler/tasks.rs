use std::time::Duration;

use anyhow::{Context, Result, bail};
use riverqueue::{Job, WorkContext, WorkOutcome, Worker};
use sqlx::PgPool;

use super::Task;

pub struct Maintenance(pub PgPool);

impl Worker<Task> for Maintenance {
    type Error = anyhow::Error;

    async fn work(&self, ctx: WorkContext, job: Job<Task>) -> Result<WorkOutcome> {
        let pool = &self.0;
        let name = job.args.name.as_str();
        let claimed = sqlx::query(
            "UPDATE task_runs SET started_at = now()
             WHERE job_key = $1 AND task = $2 AND started_at IS NULL AND finished_at IS NULL",
        )
        .bind(job.id())
        .bind(name)
        .execute(pool)
        .await?;
        if claimed.rows_affected() == 0 {
            return Ok(WorkOutcome::Cancel);
        }

        let result = tokio::select! {
            _ = ctx.cancellation_token().cancelled() => None,
            result = tokio::time::timeout(Duration::from_secs(10), execute(pool, name)) => Some(result),
        };
        let (outcome, affected, delivery) = match result {
            Some(Ok(Ok(n))) => ("completed", Some(n), WorkOutcome::Complete),
            None => ("cancelled", None, WorkOutcome::Cancel),
            _ => {
                tracing::warn!(task = name, job_id = job.id(), "scheduled task failed");
                ("failed", None, WorkOutcome::Discard)
            }
        };
        sqlx::query(
            "UPDATE task_runs SET finished_at=clock_timestamp(),outcome=$2,changed_count=coalesce($3::bigint,0)
             WHERE job_key=$1 AND finished_at IS NULL",
        )
        .bind(job.id())
        .bind(outcome)
        .bind(affected)
        .execute(pool)
        .await?;
        Ok(delivery)
    }
}

async fn execute(pool: &PgPool, name: &str) -> Result<i64> {
    match name {
        "metadata_refresh" => {
            let mut conn = pool.acquire().await?;
            crate::metadata::recheck(&mut conn, crate::metadata::Recheck::Scheduled)
                .await
                .context("schedule metadata refresh")
        }
        "sonic_analysis" => crate::sonic::queue::scheduled(pool).await,
        "library_scan" => crate::library::scheduled(pool).await,
        "cleanup" => {
            // Lost workers and jobs pruned by River cannot finalize their run rows.
            sqlx::query(
                "UPDATE task_runs r SET finished_at=clock_timestamp(),outcome=coalesce((
                    SELECT CASE j.state WHEN 'cancelled' THEN 'cancelled'
                           WHEN 'discarded' THEN 'failed' ELSE 'interrupted' END
                    FROM river_job j WHERE j.id=r.job_key), 'interrupted')
                 WHERE r.job_key IS NOT NULL AND r.finished_at IS NULL AND NOT EXISTS (
                    SELECT FROM river_job j WHERE j.id=r.job_key
                      AND j.state IN ('available','scheduled','running','retryable','pending'))",
            )
            .execute(pool)
            .await?;
            sqlx::query(
                "DELETE FROM audit_log WHERE id IN (
                    SELECT id FROM audit_log WHERE created_at < now() - interval '30 days'
                    ORDER BY created_at LIMIT 5000
                 )",
            )
            .execute(pool)
            .await?;
            sqlx::query("DELETE FROM playback_sessions WHERE expires_at <= now()")
                .execute(pool)
                .await?;
            // Forget only the expired undo window, never the active reading or playback state.
            sqlx::query(
                "UPDATE entity_progress SET undo_expires_at=NULL,undo_token=NULL,
                    undo_root_id=NULL,undo_total=NULL,previous_position=NULL,previous_position_unknown=NULL,
                    previous_position_unit=NULL,previous_finished=NULL,previous_play_count=NULL,
                    previous_last_played_at=NULL,previous_preferred_file_id=NULL,
                    previous_continue_hidden=NULL,previous_reading_file_id=NULL,
                    previous_reading_spine_item=NULL,previous_reading_page=NULL,
                    previous_reading_progression=NULL,previous_audiobook_chapter_id=NULL
                 WHERE undo_expires_at<=now() AND (account_id,entity_id) IN (
                    SELECT account_id,entity_id FROM entity_progress WHERE undo_expires_at<=now()
                    ORDER BY undo_expires_at LIMIT 5000 FOR UPDATE SKIP LOCKED
                 )",
            )
            .execute(pool)
            .await?;
            sqlx::query(
                "UPDATE podcast_state SET undo_expires_at=NULL,undo_token=NULL,undo_total=NULL,
                    previous_position_ms=NULL,previous_played=NULL,previous_updated_at=NULL,
                    previous_last_played_at=NULL
                 WHERE ctid IN (SELECT ctid FROM podcast_state WHERE undo_expires_at<=now()
                    ORDER BY undo_expires_at LIMIT 5000 FOR UPDATE SKIP LOCKED)",
            )
            .execute(pool)
            .await?;
            sqlx::query("DELETE FROM account_sessions WHERE expires_at<=now()")
                .execute(pool)
                .await?;
            let documents = {
                let mut conn = pool.acquire().await?;
                crate::metadata::gc_documents(&mut conn).await?
            };
            if documents > 0 {
                tracing::info!(documents, "removed unreferenced metadata documents");
            }
            let folders = crate::http::sweep_artwork(pool).await?;
            if folders > 0 {
                tracing::info!(folders, "removed or renamed artwork folders");
            }
            let result = sqlx::query(
                "DELETE FROM task_runs WHERE id IN (
                    SELECT id FROM task_runs WHERE finished_at < now() - interval '30 days'
                      AND id NOT IN (
                          SELECT DISTINCT ON (task) id FROM task_runs
                          WHERE library_id IS NULL AND NOT manual ORDER BY task,queued_at DESC
                      ) ORDER BY id LIMIT 5000
                )",
            )
            .execute(pool)
            .await?;
            Ok(result.rows_affected() as i64)
        }
        _ => bail!("unknown scheduled task"),
    }
}
