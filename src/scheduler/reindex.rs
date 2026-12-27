//! One index rebuild as a background job. It has no schedule.
use anyhow::{Context, Result, bail};
use riverqueue::{Job, JobArgs, WorkContext, WorkOutcome, Worker, WorkerTimeout};
use serde::{Deserialize, Serialize};
use sqlx::{Connection, PgConnection, PgPool};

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

/// A rebuild that was cut off leaves its half-made index behind, which costs
/// room and time at each write. Nothing reads it.
async fn drop_leftovers(conn: &mut PgConnection) -> Result<()> {
    let left: Vec<String> = sqlx::query_scalar(
        "SELECT format('DROP INDEX CONCURRENTLY IF EXISTS %I.%I',n.nspname,i.relname)
         FROM pg_index x JOIN pg_class i ON i.oid=x.indexrelid
         JOIN pg_namespace n ON n.oid=i.relnamespace
         WHERE n.nspname=current_schema() AND NOT x.indisvalid
           AND i.relname ~ '_cc(new|old)[0-9]*$' AND pg_has_role(i.relowner,'USAGE')
           AND NOT EXISTS (SELECT FROM pg_stat_progress_create_index p
               WHERE p.datname=current_database())",
    )
    .fetch_all(&mut *conn)
    .await?;
    for statement in left {
        tracing::info!(statement, "removing what a rebuild left behind");
        sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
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
    drop_leftovers(&mut conn).await?;
    let result = sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
        .execute(&mut conn)
        .await;
    guard.0 = None;
    result?;
    conn.close().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn a_rebuild_removes_what_one_that_was_cut_off_left() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("reindex_test").await;
        // One was cut off. One of the same kind of name works, and one is
        // broken but has another name.
        sqlx::raw_sql(
            "CREATE TABLE films (id int, name text);
             CREATE INDEX films_name ON films(name);
             CREATE INDEX films_name_ccnew ON films(name);
             CREATE INDEX films_id_ccnew ON films(id);
             CREATE INDEX films_both ON films(id,name);
             UPDATE pg_index SET indisvalid=false
             WHERE indexrelid IN ('films_name_ccnew'::regclass,'films_both'::regclass)",
        )
        .execute(&pool)
        .await?;
        rebuild(&pool, "films_name").await?;
        let left: Vec<String> = sqlx::query_scalar(
            "SELECT indexname::text FROM pg_indexes WHERE tablename='films' ORDER BY 1",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(left, ["films_both", "films_id_ccnew", "films_name"]);
        Ok(())
    }
}
