//! Hide a library and revoke access before purging its index in bounded batches.
use std::time::Duration;

use anyhow::Result;
use riverqueue::{
    Client, InsertOpts, Job, JobArgs, JobState, UniqueOpts, WorkContext, WorkOutcome, Worker,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

const BATCH: i64 = 512;
const BATCHES_PER_JOB: usize = 16;

#[derive(Serialize)]
pub(crate) struct Removed {
    pub(crate) id: Uuid,
    pub(crate) name: String,
    pub(crate) job_id: i64,
}

/// The hide marker, revoked permissions and queue insertion commit together.
pub(crate) async fn remove(pool: &PgPool, id: Uuid, actor: Option<Uuid>) -> Result<Removed> {
    let mut tx = pool.begin().await?;
    let (name, visible): (String, bool) =
        sqlx::query_as("SELECT name,removed_at IS NULL FROM libraries WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    if visible {
        sqlx::query("UPDATE libraries SET removed_at=clock_timestamp() WHERE id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM library_access WHERE library_id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "DELETE FROM playback_sessions s WHERE EXISTS (
                SELECT FROM library_files f JOIN library_paths p ON p.id=f.library_path_id
                WHERE f.id=s.file_id AND p.library_id=$1
             )",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        super::audit(&mut tx, actor, "library.deleted", "library", id).await?;
    }
    // Include a running job in uniqueness, but allow a discarded job to be retried.
    let jobs = Client::builder(pool.clone()).build()?;
    let job = jobs
        .insert(PurgeLibrary { id })
        .opts(InsertOpts::default().with_queue("library").with_unique(
            UniqueOpts::new().with_by_args(true).with_by_state([
                JobState::Available,
                JobState::Pending,
                JobState::Scheduled,
                JobState::Retryable,
                JobState::Running,
            ]),
        ))
        .tx(&mut tx)
        .await?;
    tx.commit().await?;
    Ok(Removed {
        id,
        name,
        job_id: job.id(),
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "library_purge")]
pub(crate) struct PurgeLibrary {
    id: Uuid,
}

pub(crate) struct Remover(pub PgPool);

impl Worker<PurgeLibrary> for Remover {
    type Error = anyhow::Error;

    async fn work(&self, ctx: WorkContext, job: Job<PurgeLibrary>) -> Result<WorkOutcome> {
        let cancelled = ctx.cancellation_token();
        for _ in 0..BATCHES_PER_JOB {
            if cancelled.is_cancelled() {
                return Ok(WorkOutcome::Snooze(Duration::from_secs(3)));
            }
            match purge_batch(&self.0, job.args.id).await? {
                Batch::Complete => return Ok(WorkOutcome::Complete),
                Batch::Busy => return Ok(WorkOutcome::Snooze(Duration::from_secs(3))),
                Batch::More => {}
            }
        }
        Ok(WorkOutcome::Snooze(Duration::from_secs(1)))
    }
}

enum Batch {
    Busy,
    More,
    Complete,
}

async fn purge_batch(pool: &PgPool, id: Uuid) -> Result<Batch> {
    let mut tx = pool.begin().await?;
    if !super::lock_inventory(&mut tx, id).await? {
        return Ok(Batch::Busy);
    }
    let removed: Option<bool> =
        sqlx::query_scalar("SELECT removed_at IS NOT NULL FROM libraries WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if removed != Some(true) {
        return Ok(Batch::Complete);
    }

    // Remove catalog descendants first and keep artists until other kinds
    // are gone, since their music credits can belong to a different branch.
    if purge_entities(&mut tx, id, false).await? || purge_entities(&mut tx, id, true).await? {
        tx.commit().await?;
        return Ok(Batch::More);
    }

    // Files own streams, segments, detail rows and analysis. Remove
    // companion rows before their primary files.
    let files = sqlx::query(
        "WITH batch AS (
            SELECT f.id FROM library_paths p CROSS JOIN LATERAL (
                SELECT f.id FROM library_files f WHERE f.library_path_id=p.id
                  AND NOT EXISTS (SELECT FROM library_files c WHERE c.primary_file_id=f.id)
                ORDER BY f.id LIMIT $2
            ) f WHERE p.library_id=$1 LIMIT $2
         ) DELETE FROM library_files f USING batch WHERE f.id=batch.id",
    )
    .bind(id)
    .bind(BATCH)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if files != 0 {
        tx.commit().await?;
        return Ok(Batch::More);
    }

    // A large interrupted scan can leave more checkpoint or task rows than
    // fit in a single transaction. These tables have library/path indexes.
    let checkpoints = sqlx::query(
        "WITH batch AS (
            SELECT p.id,c.branch_path,c.relative_path FROM library_paths p CROSS JOIN LATERAL (
                SELECT branch_path,relative_path FROM scan_checkpoints c
                WHERE c.library_path_id=p.id ORDER BY branch_path,relative_path LIMIT $2
            ) c WHERE p.library_id=$1 LIMIT $2
         ) DELETE FROM scan_checkpoints c USING batch
           WHERE (c.library_path_id,c.branch_path,c.relative_path)=(batch.id,batch.branch_path,batch.relative_path)",
    ).bind(id).bind(BATCH).execute(&mut *tx).await?.rows_affected();
    if checkpoints != 0 {
        tx.commit().await?;
        return Ok(Batch::More);
    }
    let history = sqlx::query(
        "WITH batch AS (SELECT id FROM task_runs WHERE library_id=$1 ORDER BY started_at DESC,id LIMIT $2)
         DELETE FROM task_runs r USING batch WHERE r.id=batch.id",
    ).bind(id).bind(BATCH).execute(&mut *tx).await?.rows_affected();
    if history != 0 {
        tx.commit().await?;
        return Ok(Batch::More);
    }
    let paths: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM library_paths WHERE library_id=$1")
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
    // Refuse to fall back to a full cascading delete of media if a dependency
    // prevented a batch from making progress.
    let result = sqlx::query(
        "DELETE FROM libraries l WHERE l.id=$1 AND l.removed_at IS NOT NULL
         AND NOT EXISTS (SELECT FROM library_files f JOIN library_paths p ON p.id=f.library_path_id WHERE p.library_id=l.id)
         AND NOT EXISTS (SELECT FROM entities e WHERE e.library_id=l.id)",
    ).bind(id).execute(&mut *tx).await?;
    anyhow::ensure!(
        result.rows_affected() == 1,
        "library purge has dependent media rows"
    );
    tx.commit().await?;
    for path in paths {
        crate::smb::forget(path);
    }
    // The daily cleanup repeats this if it fails.
    if let Err(error) = crate::http::sweep_subtitles(pool).await {
        tracing::warn!(%error, "could not remove the subtitle files of a library");
    }
    if let Err(error) = crate::http::sweep_uploads(pool).await {
        tracing::warn!(%error, "could not remove the uploaded pictures of a library");
    }
    Ok(Batch::Complete)
}

/// Delete one batch of leaf entities, or the account rows that still point to
/// them. The same leaf set remains eligible after an interrupted transaction.
async fn purge_entities(
    conn: &mut sqlx::PgConnection,
    library: Uuid,
    artists: bool,
) -> Result<bool> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT e.id FROM entities e WHERE e.library_id=$1 AND (e.kind='artist')=$2
           AND NOT EXISTS (SELECT FROM entities c WHERE c.parent_id=e.id)
         ORDER BY e.entity_key LIMIT $3 FOR UPDATE",
    )
    .bind(library)
    .bind(artists)
    .bind(BATCH)
    .fetch_all(&mut *conn)
    .await?;
    if ids.is_empty() {
        return Ok(false);
    }
    let lists = sqlx::query(
        "WITH batch AS (
            SELECT id FROM list_items WHERE entity_id=ANY($1) LIMIT $2
         ) DELETE FROM list_items i USING batch WHERE i.id=batch.id",
    )
    .bind(&ids)
    .bind(BATCH)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    let progress = sqlx::query(
        "WITH batch AS (
            SELECT account_id,entity_id FROM entity_progress WHERE entity_id=ANY($1) LIMIT $2
         ) DELETE FROM entity_progress p USING batch WHERE (p.account_id,p.entity_id)=(batch.account_id,batch.entity_id)",
    ).bind(&ids).bind(BATCH).execute(&mut *conn).await?.rows_affected();
    if lists == 0 && progress == 0 {
        sqlx::query("DELETE FROM entities WHERE id=ANY($1)")
            .bind(&ids)
            .execute(conn)
            .await?;
    }
    Ok(true)
}
