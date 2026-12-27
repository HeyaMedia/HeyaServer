//! The scheduler publishes jobs to River. Workers can run in another process.
pub(crate) mod clean_up;
mod reindex;
pub(crate) use reindex::{INDEXES, Reindex, Reindexer};
mod tasks;
pub(crate) mod window;

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use riverqueue::{
    Client, CronSchedule, CronTimeZone, InsertOpts, JobArgs, PeriodicSchedule,
    database::begin_postgres, jiff::Timestamp,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

pub use tasks::Maintenance;

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "maintenance")]
pub(crate) struct Task {
    name: String,
}

#[derive(Subcommand)]
pub enum Command {
    /// Dispatch due schedules once, then exit.
    Once {
        /// Evaluate work windows at this time. Used by tests.
        #[arg(long, hide = true)]
        at: Option<crate::Timestamp>,
    },
    /// Print schedules, their next run and latest result.
    List,
    /// Show the last 50 dispatches.
    History,
    /// Set a five-field UTC cron expression and enable this task.
    Set { name: String, expression: String },
    /// Stop future dispatches. Already queued work can finish.
    Pause { name: String },
    /// Enable future dispatches at the next UTC slot.
    Resume { name: String },
    /// Enqueue once even when paused, preserving the normal schedule.
    Run { name: String },
}

#[derive(Debug, sqlx::FromRow, Serialize, schemars::JsonSchema)]
pub struct Schedule {
    pub name: String,
    /// Five-field cron expression in UTC.
    pub expression: String,
    /// Next automatic dispatch in UTC. Null when paused.
    pub next_run: Option<crate::Timestamp>,
    pub enabled: bool,
    /// Most recent dispatch in UTC.
    pub last_run: Option<crate::Timestamp>,
    /// River delivery state or the final outcome.
    pub state: Option<String>,
    /// Rows changed by the most recent run, if known.
    pub affected: Option<i64>,
}

const TASKS: [(&str, &str, &str); 6] = [
    (clean_up::ALL, "clean_up_schedule", "clean_up_enabled"),
    ("cleanup", "cleanup_schedule", "cleanup_enabled"),
    ("library_scan", "scan_schedule", "scan_enabled"),
    ("metadata_refresh", "metadata_schedule", "metadata_enabled"),
    (crate::sonic::ends::TASK, "edges_schedule", "edges_enabled"),
    ("sonic_analysis", "sonic_schedule", "sonic_enabled"),
];

pub async fn schedules(pool: &PgPool) -> sqlx::Result<Vec<Schedule>> {
    let mut conn = pool.acquire().await?;
    load(&mut conn).await
}

// Derive the next slot from the most recent automatic dispatch or setting change.
// A manual run belongs in history but must never shift the scheduled slot.
async fn load(conn: &mut sqlx::PgConnection) -> sqlx::Result<Vec<Schedule>> {
    let mut rows = sqlx::query_as::<_, Schedule>(
        "SELECT t.name,s.value AS expression,e.value::boolean AS enabled,
                greatest(s.updated_at,e.updated_at,automatic.queued_at) AS next_run,
                r.queued_at AS last_run,coalesce(r.outcome,j.state::text,
                    CASE WHEN r.job_key IS NOT NULL THEN 'interrupted' END) AS state,
                CASE WHEN r.finished_at IS NOT NULL THEN r.changed_count END AS affected
         FROM unnest($1::text[],$2::text[],$3::text[]) AS t(name,schedule_key,enabled_key)
         JOIN config s ON s.account_id IS NULL AND s.key=t.schedule_key
         JOIN config e ON e.account_id IS NULL AND e.key=t.enabled_key
         LEFT JOIN LATERAL (
             SELECT queued_at FROM task_runs WHERE task=t.name AND library_id IS NULL
               AND NOT manual ORDER BY queued_at DESC LIMIT 1
         ) automatic ON true
         LEFT JOIN LATERAL (
             SELECT * FROM task_runs WHERE task=t.name AND library_id IS NULL
             ORDER BY queued_at DESC LIMIT 1
         ) r ON true
         LEFT JOIN river_job j ON j.id=r.job_key
         ORDER BY t.name",
    )
    .bind(TASKS.map(|t| t.0).as_slice())
    .bind(TASKS.map(|t| t.1).as_slice())
    .bind(TASKS.map(|t| t.2).as_slice())
    .fetch_all(conn)
    .await?;
    if rows.len() != TASKS.len() {
        return Err(sqlx::Error::Protocol("missing scheduler settings".into()));
    }
    for row in &mut rows {
        row.next_run = match row.next_run {
            Some(anchor) if row.enabled => {
                let slot = next(&row.expression, anchor.timestamp())
                    .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
                Some(crate::Timestamp::from_timestamp(slot, 0).ok_or_else(|| {
                    sqlx::Error::Protocol("scheduled time outside timestamp range".into())
                })?)
            }
            _ => None,
        };
    }
    Ok(rows)
}

pub(crate) fn known(name: &str) -> bool {
    TASKS.iter().any(|t| t.0 == name)
}

pub(crate) async fn configure(
    conn: &mut sqlx::PgConnection,
    name: &str,
    expression: Option<&str>,
    enabled: Option<bool>,
) -> sqlx::Result<()> {
    use crate::keys::{Key, Scope};
    let &(_, schedule, flag) = TASKS
        .iter()
        .find(|t| t.0 == name)
        .ok_or(sqlx::Error::RowNotFound)?;
    let enabled = enabled.map(|value| if value { "true" } else { "false" });
    for (key, value) in [(flag, enabled), (schedule, expression)] {
        let Some(value) = value else { continue };
        Key::lookup(Scope::Server, key)
            .and_then(|k| k.parse(value))
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
        sqlx::query(
            "UPDATE config SET value=$2,updated_at=clock_timestamp()
             WHERE account_id IS NULL AND key=$1 RETURNING key",
        )
        .bind(key)
        .bind(value)
        .fetch_one(&mut *conn)
        .await?;
    }
    Ok(())
}

pub(crate) fn next(expression: &str, now: i64) -> Result<i64> {
    ensure!(
        expression.len() <= 128 && expression.split_whitespace().count() == 5,
        "expected five UTC cron fields"
    );
    let cron = CronSchedule::parse(expression)?.with_time_zone(CronTimeZone::Utc);
    Ok(cron
        .next(Timestamp::from_second(now)?)
        .context("no future occurrence")?
        .as_second())
}

pub async fn command(pool: &PgPool, command: Command) -> Result<()> {
    match command {
        Command::List => crate::cli::json(&schedules(pool).await?),
        Command::History => {
            let rows: Vec<serde_json::Value> = sqlx::query_scalar(
                "SELECT json_build_object('job_id',r.job_key,'name',r.task,'queued_at',r.queued_at,
                    'started_at',r.started_at,'finished_at',r.finished_at,'affected',r.changed_count,
                    'state',coalesce(r.outcome,j.state::text,'interrupted'))
                 FROM task_runs r LEFT JOIN river_job j ON j.id=r.job_key
                 WHERE r.library_id IS NULL AND r.job_key IS NOT NULL
                 ORDER BY r.job_key DESC LIMIT 50",
            )
            .fetch_all(pool)
            .await?;
            crate::cli::json(&rows)
        }
        Command::Once { at } => dispatch(pool, None, at).await,
        Command::Run { name } => dispatch(pool, Some(&name), None).await,
        Command::Set { name, expression } => enable(pool, &name, Some(expression)).await,
        Command::Resume { name } => enable(pool, &name, None).await,
        Command::Pause { name } => {
            let mut tx = pool.begin().await?;
            configure(&mut tx, &name, None, Some(false)).await?;
            tx.commit().await?;
            Ok(())
        }
    }
}

async fn enable(pool: &PgPool, name: &str, expression: Option<String>) -> Result<()> {
    let mut tx = pool.begin().await?;
    configure(&mut tx, name, expression.as_deref(), Some(true)).await?;
    tx.commit().await?;
    Ok(())
}

async fn dispatch(pool: &PgPool, manual: Option<&str>, at: Option<crate::Timestamp>) -> Result<()> {
    let jobs = Client::builder(pool.clone()).build()?;
    let count = tick(pool, &jobs, manual).await?.len();
    if manual.is_none() {
        window::tick(pool, at).await?;
    }
    ensure!(
        manual.is_none() || count == 1,
        "unknown task or already queued"
    );
    println!(
        "Queued {count} scheduled {}",
        if count == 1 { "job" } else { "jobs" }
    );
    Ok(())
}

pub async fn run(pool: PgPool, stop: CancellationToken) -> Result<()> {
    let jobs = Client::builder(pool.clone()).build()?;
    let mut timer = tokio::time::interval(Duration::from_secs(10));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tracing::info!("scheduler started");
    loop {
        tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            _ = timer.tick() => {}
        }
        if let Err(error) = tick(&pool, &jobs, None).await {
            tracing::error!(%error, "could not enqueue scheduled tasks");
        }
        if let Err(error) = window::tick(&pool, None).await {
            tracing::error!(%error, "could not apply work windows");
        }
    }
}

async fn tick(pool: &PgPool, jobs: &Client, manual: Option<&str>) -> Result<Vec<i64>> {
    let mut tx = begin_postgres(pool).await?;
    let ids = tick_in(&mut tx, jobs, manual).await?;
    tx.commit().await?;
    Ok(ids)
}

pub(crate) async fn tick_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    jobs: &Client,
    manual: Option<&str>,
) -> Result<Vec<i64>> {
    // Read the previous run in a new statement after acquiring the lock.
    if !lock_dispatch(tx).await? {
        return Ok(Vec::new());
    }
    let keys: Vec<_> = TASKS.iter().flat_map(|t| [t.1, t.2]).collect();
    sqlx::query(
        "SELECT key FROM config WHERE account_id IS NULL AND key=ANY($1)
         ORDER BY key FOR SHARE",
    )
    .bind(&keys)
    .fetch_all(&mut **tx)
    .await?;
    let now: crate::Timestamp = sqlx::query_scalar("SELECT now()")
        .fetch_one(&mut **tx)
        .await?;
    let mut ids = Vec::new();
    for schedule in load(tx).await? {
        let name = schedule.name;
        let due = match manual {
            Some(requested) => name == requested,
            None => schedule.next_run.is_some_and(|at| at <= now),
        };
        if !due {
            continue;
        }
        // Reap a delivery lost to process exit, job cancellation or River retention.
        sqlx::query(
            "UPDATE task_runs r SET outcome = 'interrupted', finished_at = clock_timestamp()
             WHERE task = $1 AND library_id IS NULL AND finished_at IS NULL AND NOT EXISTS (
                 SELECT FROM river_job j WHERE j.id = r.job_key
                 AND j.state IN ('available','scheduled','running','retryable','pending')
             )",
        )
        .bind(&name)
        .execute(&mut **tx)
        .await?;
        let busy: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM task_runs WHERE task=$1 AND library_id IS NULL AND finished_at IS NULL)",
        )
        .bind(&name)
        .fetch_one(&mut **tx)
        .await?;
        // A person does not wait behind a run that its window holds.
        if busy && manual.is_some() {
            let held: Option<i64> = sqlx::query_scalar(
                "SELECT j.id FROM task_runs r JOIN river_job j ON j.id=r.job_key
                 WHERE r.task=$1 AND r.library_id IS NULL AND r.finished_at IS NULL
                   AND r.started_at IS NULL AND j.metadata ? 'window' LIMIT 1",
            )
            .bind(&name)
            .fetch_optional(&mut **tx)
            .await?;
            if let Some(id) = held {
                window::request(&mut **tx, id).await?;
                ids.push(id);
            }
        }
        if !busy {
            let inserted = jobs
                .insert(Task { name: name.clone() })
                .opts(
                    InsertOpts::default()
                        // These take long, and that queue has one worker.
                        .with_queue(
                            if [clean_up::ALL, crate::sonic::ends::TASK].contains(&name.as_str()) {
                                "default"
                            } else {
                                "maintenance"
                            },
                        )
                        // A restart can cut it off, and it can start over.
                        .with_max_attempts(if name == "cleanup" { 3 } else { 1 }),
                )
                .tx(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO task_runs(job_key,task,manual,started_at) VALUES($1,$2,$3,NULL)",
            )
            .bind(inserted.id())
            .bind(&name)
            .bind(manual.is_some())
            .execute(&mut **tx)
            .await?;
            if manual.is_some() {
                window::request(&mut **tx, inserted.id()).await?;
            }
            ids.push(inserted.id());
        }
    }
    Ok(ids)
}

/// Serialize the short scheduler transactions across cron replicas. False when
/// another one holds the lock.
async fn lock_dispatch(conn: &mut sqlx::PgConnection) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtextextended('heya.scheduler.dispatch',0))",
    )
    .fetch_one(conn)
    .await
}

/// Queue one database vacuum. `None` while another one waits or runs.
pub(crate) async fn request_vacuum(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    jobs: &Client,
) -> Result<Option<i64>> {
    // Two requests must not both see an empty queue.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('heya.database.vacuum.request',0))")
        .execute(&mut **tx)
        .await?;
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM river_job WHERE kind='maintenance' AND args->>'name'=$1
           AND state IN ('available','pending','scheduled','retryable','running'))",
    )
    .bind(tasks::VACUUM)
    .fetch_one(&mut **tx)
    .await?;
    if active {
        return Ok(None);
    }
    // Not the maintenance queue: it has one worker and also runs the schedules.
    let job = jobs
        .insert(Task {
            name: tasks::VACUUM.into(),
        })
        .opts(
            InsertOpts::default()
                .with_queue("default")
                .with_max_attempts(1),
        )
        .tx(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO task_runs(job_key,task,manual,started_at) VALUES($1,$2,true,NULL)")
        .bind(job.id())
        .bind(tasks::VACUUM)
        .execute(&mut **tx)
        .await?;
    Ok(Some(job.id()))
}

#[cfg(test)]
mod tests {
    use super::next;

    #[test]
    fn slots_are_strictly_in_the_future_in_utc() {
        assert_eq!(next("0 0 * * *", 0).unwrap(), 86_400);
        assert_eq!(next("17 * * * *", 0).unwrap(), 17 * 60);
        assert_eq!(next("17 * * * *", 17 * 60).unwrap(), 77 * 60);
    }

    #[test]
    fn reject_invalid_or_impossible_schedules() {
        for expression in ["@daily", "0 0 0 * * *", "60 * * * *", "0 0 31 2 *"] {
            assert!(next(expression, 0).is_err(), "{expression}");
        }
    }
}
