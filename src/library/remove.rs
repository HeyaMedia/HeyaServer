//! Hide a library and revoke access before purging its index in bounded batches.

use anyhow::Result;
use riverqueue::{Client, InsertOpts, JobArgs, JobState, UniqueOpts};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Serialize)]
pub struct Removed {
    pub id: Uuid,
    pub name: String,
    pub job_id: i64,
}

/// The hide marker, revoked permissions and queue insertion commit together.
pub async fn remove(pool: &PgPool, id: Uuid, actor: Option<Uuid>) -> Result<Removed> {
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
pub struct PurgeLibrary {
    pub id: Uuid,
}
