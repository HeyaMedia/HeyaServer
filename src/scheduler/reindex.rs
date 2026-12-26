//! One index rebuild as a background job. It has no schedule.
use anyhow::{Context, Result, bail};
use riverqueue::{Job, JobArgs, WorkContext, WorkOutcome, Worker, WorkerTimeout};
use serde::{Deserialize, Serialize};
use sqlx::{Connection, PgPool};

use super::tasks::CancelOnDrop;

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "reindex")]
pub(crate) struct Reindex {
    pub index: String,
}

/// The indexes of the media server that can be rebuilt. `$1` names one, or is
/// null for all. Exclusion constraints cannot be rebuilt without a write lock.
pub(crate) const INDEXES: &str = "
    SELECT i.relname::text AS name,t.relname::text AS table_name,
           pg_relation_size(i.oid) AS bytes,x.indisvalid AS valid
    FROM pg_index x JOIN pg_class i ON i.oid=x.indexrelid
    JOIN pg_class t ON t.oid=x.indrelid JOIN pg_namespace n ON n.oid=i.relnamespace
    WHERE n.nspname=current_schema() AND t.relkind IN ('r','m') AND NOT x.indisexclusion
      AND pg_has_role(i.relowner,'USAGE') AND ($1::text IS NULL OR i.relname=$1)
    ORDER BY bytes DESC,name";

pub(crate) struct Reindexer(pub PgPool);

impl Worker<Reindex> for Reindexer {
    type Error = anyhow::Error;

    fn timeout(&self, _: &Job<Reindex>) -> WorkerTimeout {
        crate::jobs::settings::timeout("reindex")
    }

    async fn work(&self, ctx: WorkContext, job: Job<Reindex>) -> Result<WorkOutcome> {
        tokio::select! {
            // A server that stops starts it again. A cancel by an administrator
            // still ends the job.
            _ = ctx.cancellation_token().cancelled() => {
                Ok(WorkOutcome::Snooze(std::time::Duration::from_secs(1)))
            }
            result = rebuild(&self.0, &job.args.index) => {
                result?;
                Ok(WorkOutcome::Complete)
            }
        }
    }
}

async fn rebuild(pool: &PgPool, index: &str) -> Result<()> {
    // REINDEX CONCURRENTLY cannot run in a transaction. Keep it off the pool:
    // the settings and the lock end when this connection closes.
    let mut conn = pool.acquire().await?.detach();
    // Vacuum and a rebuild of one table would wait for each other.
    let locked: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_lock(hashtextextended('heya.database.vacuum',0))",
    )
    .fetch_one(&mut conn)
    .await?;
    if !locked {
        bail!("another database maintenance job is running");
    }
    // Only a name that the catalog holds reaches the statement, quoted by it.
    let statement: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT format('REINDEX INDEX CONCURRENTLY %I.%I',current_schema(),name) FROM ({INDEXES}) found"
    )))
    .bind(index)
    .fetch_optional(&mut conn)
    .await?
    .context("no such index")?;
    sqlx::query("SET statement_timeout=0")
        .execute(&mut conn)
        .await?;
    let backend = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut conn)
        .await?;
    let mut guard = CancelOnDrop(Some((pool.clone(), backend)));
    let result = sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
        .execute(&mut conn)
        .await;
    guard.0 = None;
    result?;
    conn.close().await?;
    Ok(())
}
