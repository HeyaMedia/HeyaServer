//! What an administrator does to a library, from the API or at the machine.
//! Each action and its activity entry are written once, here.

use anyhow::Result;
use riverqueue::{Client, database::begin_postgres};
use sqlx::PgPool;
use uuid::Uuid;

use super::{Confirmation, Refused, Scan, confirm_held, request_job};
use crate::db::{By, audit_by};

/// Queue a scan and return its job ID.
pub(crate) async fn request_scan(
    pool: &PgPool,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    by: By<'_>,
    job: Scan,
) -> Result<i64> {
    let job_id = request_job(pool, tx, job).await?;
    audit_by(tx, by, "scan.requested", "river_job", job_id).await?;
    Ok(job_id)
}

#[derive(Default, serde::Serialize)]
pub(crate) struct Stopped {
    /// Waiting scans that are now cancelled.
    pub cancelled: u32,
    /// Running scans that were told to stop.
    pub stopping: u32,
}

/// Cancel the waiting and running scans of one library, or of all of them.
pub(crate) async fn stop_scans(
    pool: &PgPool,
    by: By<'_>,
    library: Option<Uuid>,
) -> Result<Stopped> {
    let jobs = Client::builder(pool.clone()).build()?;
    let mut tx = begin_postgres(pool).await?;
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM river_job WHERE kind='library_scan'
           AND state IN ('available','pending','scheduled','retryable','running')
           AND ($1::text IS NULL OR args->>'id'=$1)
         ORDER BY id FOR UPDATE",
    )
    .bind(library.map(|id| id.to_string()))
    .fetch_all(&mut *tx)
    .await?;
    let mut result = Stopped::default();
    for id in ids {
        let job = jobs.jobs().cancel(id).tx(&mut tx).await?;
        if job.state.as_str() == "cancelled" {
            result.cancelled += 1;
            sqlx::query("UPDATE task_runs SET finished_at=clock_timestamp(),outcome='cancelled' WHERE job_key=$1 AND finished_at IS NULL")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        } else {
            result.stopping += 1;
        }
    }
    let count = result.cancelled + result.stopping;
    match library {
        None => audit_by(&mut tx, by, "scan.all_cancelled", "scan", count).await?,
        Some(id) if count > 0 => {
            audit_by(&mut tx, by, "scan.cancelled", "library", id).await?;
        }
        Some(_) => {}
    }
    tx.commit().await?;
    Ok(result)
}

/// Mark the held files that were shown and are still not on the storage.
pub(crate) async fn confirm_missing(
    pool: &PgPool,
    by: By<'_>,
    library: Uuid,
    as_of: crate::Timestamp,
    total: i64,
) -> Result<std::result::Result<Confirmation, Refused>> {
    let done = confirm_held(pool, library, as_of, total).await?;
    if done.is_ok() {
        let mut tx = pool.begin().await?;
        audit_by(&mut tx, by, "library.missing_confirmed", "library", library).await?;
        tx.commit().await?;
    }
    Ok(done)
}
