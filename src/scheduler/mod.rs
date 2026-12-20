//! The scheduler publishes jobs to River. Workers can run in another process.
mod tasks;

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
    Once,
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

pub async fn schedules(pool: &PgPool) -> sqlx::Result<Vec<Schedule>> {
    sqlx::query_as(
        "SELECT s.name, s.expression,
                s.next_run,s.next_run IS NOT NULL AS enabled,r.queued_at AS last_run,
                coalesce(r.outcome, j.state::text, CASE WHEN r.job_id IS NOT NULL THEN 'interrupted' END) AS state,
                r.affected
         FROM task_schedule s
         LEFT JOIN LATERAL (
             SELECT * FROM task_run WHERE name = s.name ORDER BY job_id DESC LIMIT 1
         ) r ON true
         LEFT JOIN river_job j ON j.id = r.job_id
         ORDER BY s.name",
    )
    .fetch_all(pool)
    .await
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
                "SELECT to_jsonb(r) || jsonb_build_object('state', coalesce(r.outcome, j.state::text, 'interrupted'))
                 FROM task_run r LEFT JOIN river_job j ON j.id = r.job_id
                 ORDER BY r.job_id DESC LIMIT 50",
            )
            .fetch_all(pool)
            .await?;
            crate::cli::json(&rows)
        }
        Command::Once => dispatch(pool, None).await,
        Command::Run { name } => dispatch(pool, Some(&name)).await,
        Command::Set { name, expression } => enable(pool, &name, Some(expression)).await,
        Command::Resume { name } => enable(pool, &name, None).await,
        Command::Pause { name } => {
            let result = sqlx::query("UPDATE task_schedule SET next_run = NULL WHERE name = $1")
                .bind(name)
                .execute(pool)
                .await?;
            ensure!(result.rows_affected() == 1, "unknown task");
            Ok(())
        }
    }
}

async fn enable(pool: &PgPool, name: &str, expression: Option<String>) -> Result<()> {
    let mut tx = pool.begin().await?;
    let (spec, now): (String, i64) = sqlx::query_as(
        "SELECT expression, floor(extract(epoch FROM now()))::bigint
         FROM task_schedule WHERE name = $1 FOR UPDATE",
    )
    .bind(name)
    .fetch_optional(&mut *tx)
    .await?
    .context("unknown task")?;
    let spec = expression.unwrap_or(spec);
    let due = next(&spec, now)?;
    sqlx::query(
        "UPDATE task_schedule SET expression = $2, next_run = to_timestamp($3) WHERE name = $1",
    )
    .bind(name)
    .bind(spec)
    .bind(due as f64)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn dispatch(pool: &PgPool, manual: Option<&str>) -> Result<()> {
    let jobs = Client::builder(pool.clone()).build()?;
    let count = tick(pool, &jobs, manual).await?.len();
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
    let due: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT name,expression,floor(extract(epoch FROM now()))::bigint
        FROM task_schedule WHERE CASE WHEN $1::text IS NULL THEN next_run<=now() ELSE name=$1 END
        ORDER BY name FOR UPDATE SKIP LOCKED",
    )
    .bind(manual)
    .fetch_all(&mut **tx)
    .await?;
    let mut ids = Vec::new();
    for (name, spec, now) in due {
        // Reap a delivery lost to process exit, job cancellation or River retention.
        sqlx::query(
            "UPDATE task_run r SET outcome = 'interrupted', finished_at = now()
             WHERE name = $1 AND finished_at IS NULL AND NOT EXISTS (
                 SELECT FROM river_job j WHERE j.id = r.job_id
                 AND j.state IN ('available','scheduled','running','retryable','pending')
             )",
        )
        .bind(&name)
        .execute(&mut **tx)
        .await?;
        let busy: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM task_run WHERE name=$1 AND finished_at IS NULL)",
        )
        .bind(&name)
        .fetch_one(&mut **tx)
        .await?;
        if !busy {
            let inserted = jobs
                .insert(Task { name: name.clone() })
                .opts(
                    InsertOpts::default()
                        .with_queue("maintenance")
                        .with_max_attempts(1),
                )
                .tx(&mut *tx)
                .await?;
            sqlx::query("INSERT INTO task_run(job_id,name) VALUES($1,$2)")
                .bind(inserted.id())
                .bind(&name)
                .execute(&mut **tx)
                .await?;
            ids.push(inserted.id());
        }
        // Coalesce missed slots across downtime. A manual run never shifts the schedule.
        if manual.is_none() {
            sqlx::query("UPDATE task_schedule SET next_run=to_timestamp($2) WHERE name=$1")
                .bind(&name)
                .bind(next(&spec, now)? as f64)
                .execute(&mut **tx)
                .await?;
        }
    }
    Ok(ids)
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
