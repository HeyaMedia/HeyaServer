//! Frees jobs whose worker process is gone. River only notices that by the
//! job's time limit, which for a scan is a day.
//!
//! Proof, never age: each worker process holds a database lock on its own
//! client ID for as long as it lives, and a scan holds one on its library.
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::Result;
use chrono::{DateTime, Utc};
use sqlx::{Connection, PgConnection, PgPool};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

/// Client IDs that have such a lock. Older builds did not take one.
const PREFIX: &str = "heya-";
/// A live process whose lock connection drops takes it again well within this.
const BETWEEN_LOOKS: Duration = Duration::from_secs(10);
const LOCK: &str = "hashtextextended('heya:worker:'||$1,0)";
/// Recorded on the job, and counted there.
const LOST: &str = "its worker process is gone";
/// So many lost processes cost a job no attempt. After that they count, so a
/// job that takes its worker down still ends.
const FREE_LOSSES: i32 = 5;

/// This process's client ID and since when it has held its lock.
static OWN: Mutex<Option<(String, Instant)>> = Mutex::new(None);

fn own(value: Option<(String, Instant)>) {
    *OWN.lock().expect("own lock") = value;
}

pub(super) fn client_id() -> String {
    format!("{PREFIX}{}", Uuid::now_v7())
}

/// Take the lock of this client ID on a connection of its own, not one of the
/// pool, which can be full for a long time.
pub(super) async fn hold(pool: &PgPool, id: &str) -> Result<PgConnection> {
    let mut conn = PgConnection::connect_with(&pool.connect_options()).await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT pg_advisory_lock({LOCK})"
    )))
    .bind(id)
    .execute(&mut conn)
    .await?;
    own(Some((id.to_owned(), Instant::now())));
    Ok(conn)
}

/// Keep the lock. A lost connection loses it, so take it again. A slow
/// database is no reason to let go.
pub(super) async fn keep(pool: PgPool, id: String, mut conn: PgConnection) {
    const PATIENCE: Duration = Duration::from_secs(30);
    loop {
        sleep(Duration::from_secs(2)).await;
        if matches!(timeout(PATIENCE, conn.ping()).await, Ok(Ok(()))) {
            continue;
        }
        own(None);
        tracing::warn!("lost the worker lock, taking it again");
        drop(conn);
        conn = loop {
            match timeout(PATIENCE, hold(&pool, &id)).await {
                Ok(Ok(conn)) => break conn,
                _ => sleep(Duration::from_secs(1)).await,
            }
        };
    }
}

/// The client ID of this process, once its own lock has been held for a
/// minute. Without it the free locks of others prove nothing.
async fn judge(pool: &PgPool) -> Result<Option<String>> {
    let held = OWN.lock().expect("own lock").clone();
    let Some((id, since)) = held else {
        return Ok(None);
    };
    if since.elapsed() < Duration::from_secs(60) {
        return Ok(None);
    }
    let mut tx = pool.begin().await?;
    let free: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT pg_try_advisory_xact_lock({LOCK})"
    )))
    .bind(&id)
    .fetch_one(&mut *tx)
    .await?;
    Ok((!free).then_some(id))
}

#[derive(sqlx::FromRow)]
struct Running {
    id: i64,
    kind: String,
    attempted_at: DateTime<Utc>,
    worker: Option<String>,
    library: Option<String>,
}

/// Jobs that run by the book, but whose locks are free.
async fn orphans(pool: &PgPool, only: Option<i64>) -> Result<Vec<(i64, DateTime<Utc>)>> {
    let Some(mine) = judge(pool).await? else {
        return Ok(Vec::new());
    };
    // Just after a database restart no process has its lock back yet.
    let running: Vec<Running> = sqlx::query_as(
        "SELECT id,kind,attempted_at,attempted_by[array_length(attempted_by,1)] AS worker,
                args->>'id' AS library
         FROM river_job WHERE state='running' AND ($1::bigint IS NULL OR id=$1)
           AND attempted_at<now()-interval '1 minute'
           AND pg_postmaster_start_time()<now()-interval '1 minute'",
    )
    .bind(only)
    .fetch_all(pool)
    .await?;
    let mut free = Vec::new();
    for job in running {
        if job.worker.as_deref() != Some(mine.as_str()) && gone(pool, &job).await? {
            free.push((job.id, job.attempted_at));
        }
    }
    Ok(free)
}

async fn gone(pool: &PgPool, job: &Running) -> Result<bool> {
    let owned = job.worker.as_deref().filter(|id| id.starts_with(PREFIX));
    if let Some(worker) = owned {
        // Released again when the transaction is dropped.
        let mut tx = pool.begin().await?;
        let free: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT pg_try_advisory_xact_lock({LOCK})"
        )))
        .bind(worker)
        .fetch_one(&mut *tx)
        .await?;
        if !free {
            return Ok(false);
        }
    }
    if job.kind != "library_scan" {
        // Without a lock of its own, River's time limit decides.
        return Ok(owned.is_some());
    }
    let Some(library) = job.library.as_deref().and_then(|id| id.parse().ok()) else {
        return Ok(false);
    };
    match crate::library::scan_lock(library)
        .try_acquire(pool.acquire().await?)
        .await?
    {
        sqlx::Either::Left(guard) => {
            guard.release_now().await?;
            Ok(true)
        }
        sqlx::Either::Right(_) => Ok(false),
    }
}

/// Hand back the jobs that two looks in a row find without an owner. They
/// keep their place. Returns each job with its new state.
pub async fn free(pool: &PgPool, only: Option<i64>) -> Result<Vec<(i64, String)>> {
    let first = orphans(pool, only).await?;
    if first.is_empty() {
        return Ok(Vec::new());
    }
    sleep(BETWEEN_LOOKS).await;
    let mut freed = Vec::new();
    for (id, attempted_at) in orphans(pool, only).await? {
        if !first.contains(&(id, attempted_at)) {
            continue;
        }
        let mut tx = pool.begin().await?;
        // Cancelled if that was asked for, discarded only when the job has
        // lost too many processes and has no attempt left. A scan that saved a
        // folder since its claim loses nothing, however often that happens.
        let state: Option<String> = sqlx::query_scalar(
            "UPDATE river_job j SET
                 attempt=CASE WHEN NOT l.spent THEN greatest(j.attempt-1,0) ELSE j.attempt END,
                 state=CASE WHEN j.metadata ? 'cancel_attempted_at' THEN 'cancelled'
                     WHEN l.spent AND j.attempt>=j.max_attempts THEN 'discarded'
                     ELSE 'available' END::river_job_state,
                 finalized_at=CASE WHEN j.metadata ? 'cancel_attempted_at'
                     OR (l.spent AND j.attempt>=j.max_attempts) THEN now() END,
                 errors=array_append(j.errors,jsonb_build_object('at',now(),'attempt',j.attempt,
                     'error',$3::text,'trace',''))
             FROM (SELECT (SELECT count(*) FROM river_job, unnest(errors) e
                     WHERE id=$1 AND e->>'error'=$3)>=$4
                 AND NOT EXISTS (SELECT FROM scan_checkpoints c
                     WHERE c.settled_job=$1 AND c.settled_at>=$2) AS spent) l
             WHERE j.id=$1 AND j.state='running' AND j.attempted_at=$2 RETURNING j.state::text",
        )
        .bind(id)
        .bind(attempted_at)
        .bind(LOST)
        .bind(FREE_LOSSES)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(state) = state else { continue };
        if state != "available" {
            sqlx::query(
                "UPDATE task_runs SET finished_at=greatest(clock_timestamp(),started_at),
                     outcome=CASE WHEN $2='cancelled' THEN 'cancelled' ELSE 'interrupted' END
                 WHERE record_type='task' AND job_key=$1 AND finished_at IS NULL",
            )
            .bind(id)
            .bind(&state)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        tracing::info!(job_id = id, %state, "freed a job whose worker process is gone");
        freed.push((id, state));
    }
    Ok(freed)
}

/// About a minute after a start, then every two minutes.
pub(super) async fn maintain(pool: &PgPool) -> Result<()> {
    // The first moment this process may judge is a minute after its start.
    sleep(Duration::from_secs(70)).await;
    loop {
        if let Err(error) = free(pool, None).await {
            tracing::warn!(%error, "could not look for abandoned jobs");
        }
        sleep(Duration::from_secs(120)).await;
    }
}
