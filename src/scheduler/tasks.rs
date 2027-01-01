use std::time::Duration;

use anyhow::{Context, Result, bail};
use riverqueue::{Job, WorkContext, WorkOutcome, Worker, WorkerTimeout};
use sqlx::{Connection, PgPool};

use super::Task;

pub struct Maintenance(pub PgPool);

impl Worker<Task> for Maintenance {
    type Error = anyhow::Error;

    fn timeout(&self, job: &Job<Task>) -> WorkerTimeout {
        // Leave the task's own limit room to record the outcome.
        WorkerTimeout::After(limit(&job.args.name) + Duration::from_secs(20))
    }

    async fn work(&self, ctx: WorkContext, job: Job<Task>) -> Result<WorkOutcome> {
        let pool = &self.0;
        let name = job.args.name.as_str();
        if let Some(wait) = super::window::hold(pool, Some(&job.row.queue), job.id()).await? {
            return Ok(WorkOutcome::Snooze(wait));
        }
        let requested = super::window::requested(pool, job.id()).await?;
        let claimed = sqlx::query(
            "UPDATE task_runs SET started_at = now()
             WHERE record_type='task' AND job_key = $1 AND task = $2 AND started_at IS NULL AND finished_at IS NULL",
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
            result = tokio::time::timeout(limit(name), execute(pool, name, requested, job.id())) => Some(result),
        };
        let (outcome, affected, delivery) = match result {
            Some(Ok(Ok(n))) => ("completed", Some(n), WorkOutcome::Complete),
            None if wait_for_start(pool, job.id()).await? => {
                return Ok(WorkOutcome::Snooze(Duration::from_secs(1)));
            }
            None => ("cancelled", None, WorkOutcome::Cancel),
            _ => {
                tracing::warn!(task = name, job_id = job.id(), "scheduled task failed");
                ("failed", None, WorkOutcome::Discard)
            }
        };
        sqlx::query(
            "UPDATE task_runs SET finished_at=clock_timestamp(),outcome=$2,changed_count=coalesce($3::bigint,0)
             WHERE record_type='task' AND job_key=$1 AND finished_at IS NULL",
        )
        .bind(job.id())
        .bind(outcome)
        .bind(affected)
        .execute(pool)
        .await?;
        Ok(delivery)
    }
}

/// A server that stops starts the task again: its run waits as before the
/// start. False when a person cancelled the job.
async fn wait_for_start(pool: &PgPool, job: i64) -> sqlx::Result<bool> {
    let waiting = sqlx::query(
        "UPDATE task_runs SET started_at=NULL WHERE record_type='task' AND job_key=$1 AND finished_at IS NULL
           AND NOT EXISTS (SELECT FROM river_job WHERE id=$1 AND metadata ? 'cancel_attempted_at')",
    )
    .bind(job)
    .execute(pool)
    .await?;
    Ok(waiting.rows_affected() > 0)
}

/// The one-off task behind the database vacuum action. It has no schedule.
pub(super) const VACUUM: &str = "vacuum";

/// Vacuum and cleanup are settings: they walk the whole database, or every
/// stored document and artwork folder. The others are short.
fn limit(name: &str) -> Duration {
    crate::jobs::settings::runtime(name).unwrap_or(Duration::from_secs(10))
}

/// Stops the server side of a statement whose future is dropped.
pub(super) struct CancelOnDrop(pub(super) Option<(PgPool, i32)>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some((pool, backend)) = self.0.take() {
            tokio::spawn(async move {
                let _ = sqlx::query("SELECT pg_cancel_backend($1)")
                    .bind(backend)
                    .execute(&pool)
                    .await;
            });
        }
    }
}

pub(super) async fn vacuum(pool: &PgPool) -> Result<i64> {
    // VACUUM cannot run in a transaction. Keep it off the pool: the settings
    // and the lock end when this connection closes.
    let mut conn = pool.acquire().await?.detach();
    let locked: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_lock(hashtextextended('heya.database.vacuum',0))",
    )
    .fetch_one(&mut conn)
    .await?;
    if !locked {
        bail!("another vacuum is running");
    }
    sqlx::query("SET statement_timeout=0")
        .execute(&mut conn)
        .await?;
    let backend = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut conn)
        .await?;
    let mut guard = CancelOnDrop(Some((pool.clone(), backend)));
    let result = sqlx::raw_sql("VACUUM (ANALYZE)").execute(&mut conn).await;
    guard.0 = None;
    result?;
    conn.close().await?;
    Ok(0)
}

/// `requested` says that a person started the task, and so waits for the work
/// that it queues.
async fn execute(pool: &PgPool, name: &str, requested: bool, job: i64) -> Result<i64> {
    match name {
        name if super::clean_up::is_part(name) => super::clean_up::run(pool, name, job).await,
        "metadata_refresh" => {
            let mut conn = pool.acquire().await?;
            crate::metadata::recheck(&mut conn, crate::metadata::Recheck::Scheduled)
                .await
                .context("schedule metadata refresh")
        }
        "sonic_analysis" => crate::sonic::queue::scheduled(pool, requested).await,
        crate::sonic::ends::TASK => {
            crate::sonic::ends::wake();
            Ok(0)
        }
        "library_scan" => crate::library::scheduled(pool, requested).await,
        "cleanup" => {
            // Lost workers and jobs pruned by River cannot finalize their run rows.
            sqlx::query(
                "UPDATE task_runs r SET finished_at=clock_timestamp(),outcome=coalesce((
                    SELECT CASE j.state WHEN 'cancelled' THEN 'cancelled'
                           WHEN 'discarded' THEN 'failed' ELSE 'interrupted' END
                    FROM river_job j WHERE j.id=r.job_key), 'interrupted')
                 WHERE r.record_type='task' AND r.job_key IS NOT NULL AND r.finished_at IS NULL AND NOT EXISTS (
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
            // An accepted match can be taken back for 30 days.
            sqlx::query("DELETE FROM metadata_undo WHERE accepted_at < now() - interval '30 days'")
                .execute(pool)
                .await?;
            // Marks of changed albums are summed by the next read of a shelf.
            // With no reader they would grow with every scan.
            sqlx::query("SELECT album_labels_fold()")
                .execute(pool)
                .await?;
            sqlx::query(
                "SELECT album_plays_fold(account_id)
                 FROM (SELECT DISTINCT account_id FROM work WHERE queue='plays') marked",
            )
            .execute(pool)
            .await?;
            sqlx::query("DELETE FROM playbacks WHERE expires_at <= now()")
                .execute(pool)
                .await?;
            // Forget only the expired undo window, never the active reading or playback state.
            sqlx::query(
                "UPDATE account_items SET undo_expires_at=NULL,undo_token=NULL,
                    undo_root_id=NULL,undo_total=NULL,previous_position=NULL,previous_position_unknown=NULL,
                    previous_position_unit=NULL,previous_finished=NULL,previous_play_count=NULL,
                    previous_last_played_at=NULL,previous_preferred_file_id=NULL,
                    previous_continue_hidden=NULL,previous_reading_file_id=NULL,
                    previous_reading_spine_item=NULL,previous_reading_page=NULL,
                    previous_reading_progression=NULL,previous_audiobook_chapter_id=NULL
                 WHERE position_unit IS NOT NULL AND undo_expires_at<=now() AND (account_id,entity_id) IN (
                    SELECT account_id,entity_id FROM account_items WHERE position_unit IS NOT NULL AND undo_expires_at<=now()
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
            crate::http::guests::sweep(pool).await?;
            let documents = {
                let mut conn = pool.acquire().await?;
                crate::metadata::gc_documents(&mut conn).await?
            };
            if documents > 0 {
                tracing::info!(documents, "removed unreferenced metadata documents");
            }
            let artists = {
                let mut conn = pool.acquire().await?;
                crate::library::tidy_artists(&mut conn).await?
            };
            if artists > 0 {
                tracing::info!(artists, "mended the marks of artists");
            }
            let subtitles = crate::http::sweep_subtitles(pool).await?;
            if subtitles > 0 {
                tracing::info!(subtitles, "removed unused subtitle files");
            }
            let slots = crate::library::markers::sweep_cache(pool).await?;
            if slots > 0 {
                tracing::info!(slots, "removed marker fingerprints of files that left");
            }
            let uploads = crate::http::sweep_uploads(pool).await?;
            if uploads > 0 {
                tracing::info!(uploads, "removed unused upload folders");
            }
            let covers = crate::http::rejudge_covers(pool).await?;
            if covers > 0 {
                tracing::info!(covers, "judged chosen covers against new provider covers");
            }
            let folders = crate::http::sweep_artwork(pool).await?;
            if folders > 0 {
                tracing::info!(folders, "removed or renamed artwork folders");
            }
            let result = sqlx::query(
                "DELETE FROM task_runs WHERE record_type='task' AND id IN (
                    SELECT id FROM task_runs WHERE record_type='task' AND finished_at < now() - interval '30 days'
                      AND id NOT IN (
                          SELECT DISTINCT ON (task) id FROM task_runs
                          WHERE record_type='task' AND library_id IS NULL AND NOT manual ORDER BY task,queued_at DESC
                      ) ORDER BY id LIMIT 5000
                )",
            )
            .execute(pool)
            .await?;
            crate::db::tidy(pool).await?;
            Ok(result.rows_affected() as i64)
        }
        _ => bail!("unknown scheduled task"),
    }
}
