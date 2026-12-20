use std::time::Duration;

use anyhow::{Result, bail};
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
            "UPDATE task_run SET started_at = now()
             WHERE job_id = $1 AND name = $2 AND started_at IS NULL AND finished_at IS NULL",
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
        sqlx::query("UPDATE task_run SET finished_at = now(), outcome = $2, affected = $3 WHERE job_id = $1")
            .bind(job.id())
            .bind(outcome)
            .bind(affected)
            .execute(pool)
            .await?;
        Ok(delivery)
    }
}

// Reuse the metadata schedule. The cursor and queue entries commit together.
// A slow or cancelled tick can safely revisit the same page.
async fn library_maintenance(pool: &PgPool) -> Result<i64> {
    let mut tx = pool.begin().await?;
    if !sqlx::query_scalar::<_, bool>("SELECT to_regclass('library_maintenance') IS NOT NULL")
        .fetch_one(&mut *tx).await? {
        return Ok(0);
    }
    let Some((library, after, artwork, cast, ratings, episodes)) =
        sqlx::query_as::<_, (uuid::Uuid,Option<uuid::Uuid>,bool,bool,bool,bool)>(
            "SELECT m.library_id,m.after_id,m.artwork,m.cast_members,m.ratings,m.missing_episodes
             FROM library_maintenance m JOIN library l ON l.id=m.library_id
             WHERE l.enrich AND (m.artwork OR m.cast_members OR m.ratings OR m.missing_episodes)
                AND m.next_batch<=now()
             ORDER BY m.next_batch,m.library_id LIMIT 1 FOR UPDATE OF m SKIP LOCKED",
        ).fetch_optional(&mut *tx).await? else { return Ok(0) };
    let page: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM media_item WHERE library_id=$1 AND available
            AND id>coalesce($2::uuid,'00000000-0000-0000-0000-000000000000'::uuid)
         ORDER BY id LIMIT 256",
    ).bind(library).bind(after).fetch_all(&mut *tx).await?;
    // The metadata service exposes one conditional edition read. Multiple
    // requested sections and aliases share the same entity and locale job.
    let mut queued = 0;
    if artwork || cast || ratings {
        queued += sqlx::query(
            "WITH targets AS MATERIALIZED (
                SELECT DISTINCT m.entity_id,m.language,i.kind FROM media_item i
                JOIN metadata_target m ON m.local_id=i.id::text AND m.state='ready'
                WHERE i.id=ANY($1) AND i.available AND m.entity_id IS NOT NULL
             ), stale AS (
                SELECT s.entity_id,s.language FROM metadata_snapshot s
                WHERE NOT s.wanted AND s.pending_request IS NULL AND s.error_code IS NULL
                AND EXISTS (SELECT FROM targets t WHERE t.entity_id=s.entity_id AND t.language=s.language AND (
                   ($2 AND coalesce(s.checked_at,'-infinity')<now()-interval '7 days') OR
                   ($3 AND t.kind IN ('movie','tv','anime') AND coalesce(s.checked_at,'-infinity')<now()-interval '14 days') OR
                   ($4 AND coalesce(s.checked_at,'-infinity')<now()-interval '1 day')))
                ORDER BY s.entity_id,s.language LIMIT 256 FOR UPDATE SKIP LOCKED
             ) UPDATE metadata_snapshot s SET wanted=true,due=now(),attempts=0 FROM stale x
               WHERE s.entity_id=x.entity_id AND s.language=x.language",
        ).bind(&page).bind(artwork).bind(cast).bind(ratings).execute(&mut *tx).await?.rows_affected();
    }
    if episodes {
        queued += sqlx::query(
            "INSERT INTO metadata_hierarchy_job AS j(scope_id)
             SELECT p.scope_id FROM metadata_hierarchy_parent p WHERE p.scope_id=ANY($1)
               AND p.kind='season' AND EXISTS (SELECT FROM metadata_hierarchy_child c
                  WHERE c.parent_id=p.scope_id AND c.kind='episode') ORDER BY p.scope_id
             ON CONFLICT(scope_id) DO UPDATE SET generation=excluded.generation,after_id=NULL,
                links=NULL,due=now(),attempts=0 WHERE j.due IS NULL AND j.error_code IS NULL",
        ).bind(&page).execute(&mut *tx).await?.rows_affected();
    }
    let next = if page.len()==256 { page.last().copied() } else { None };
    sqlx::query("UPDATE library_maintenance SET after_id=$2,next_batch=now()+
        CASE WHEN $2::uuid IS NULL THEN interval '1 day' ELSE interval '1 minute' END WHERE library_id=$1")
        .bind(library).bind(next).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(queued as i64)
}

async fn execute(pool: &PgPool, name: &str) -> Result<i64> {
    match name {
        "metadata_refresh" => {
            let queued = library_maintenance(pool).await?;
            let mut conn = pool.acquire().await?;
            Ok(queued + crate::metadata::recheck(&mut conn, crate::metadata::Recheck::Scheduled).await?)
        }
        "sonic_analysis" => crate::sonic::queue::scheduled(pool).await,
        "library_scan" => crate::library::scheduled(pool).await,
        "cleanup" => {
            sqlx::query(
                "DELETE FROM sonic_profile p WHERE created_at<now()-interval '30 days'
                AND NOT EXISTS (SELECT FROM sonic_source s WHERE s.stamp=p.stamp)",
            )
            .execute(pool)
            .await?;
            sqlx::query("DELETE FROM marker_run r WHERE NOT EXISTS(SELECT FROM river_job j WHERE j.id=r.job_id)").execute(pool).await?;
            sqlx::query("DELETE FROM service_instance WHERE seen_at<now()-interval '1 day'")
                .execute(pool)
                .await?;
            sqlx::query("DELETE FROM admin_event WHERE occurred_at<now()-interval '30 days'")
                .execute(pool)
                .await?;
            sqlx::query("DELETE FROM scan_run WHERE finished_at<now()-interval '30 days'")
                .execute(pool)
                .await?;
            sqlx::query("DELETE FROM file_ticket WHERE expires_at<=now()")
                .execute(pool)
                .await?;
            sqlx::query(
                "DELETE FROM progress_undo WHERE applied_at <= now()-interval '10 minutes'",
            )
            .execute(pool)
            .await?;
            sqlx::query("DELETE FROM login_session WHERE expires_at<=now()")
                .execute(pool)
                .await?;
            let folders = crate::http::sweep_artwork(pool).await?;
            if folders > 0 {
                tracing::info!(folders, "removed or renamed artwork folders");
            }
            let result = sqlx::query(
                "DELETE FROM task_run WHERE job_id IN (
                    SELECT job_id FROM task_run WHERE finished_at < now() - interval '30 days'
                    ORDER BY job_id LIMIT 5000
                )",
            )
            .execute(pool)
            .await?;
            Ok(result.rows_affected() as i64)
        }
        _ => bail!("unknown scheduled task"),
    }
}
