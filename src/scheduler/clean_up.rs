//! The upkeep that runs by itself at night, and the same parts one at a time
//! for an administrator: rows of files that are gone, data that nothing needs,
//! and the database.
use std::time::Duration;

use anyhow::Result;
use riverqueue::{Client, InsertOpts};
use sqlx::PgPool;
use uuid::Uuid;

use super::{Task, tasks};
use crate::library::missing::{self, Rows};

pub const ALL: &str = "clean_up";
pub const MISSING: &str = "missing_files";
pub const UNUSED: &str = "unused_data";
pub const DATABASE: &str = tasks::VACUUM;
/// What runs in the night, in this order. The database is last: it then also
/// clears what the others removed.
const PARTS: [&str; 3] = [MISSING, UNUSED, DATABASE];
/// The setting for the days after which the row of a missing file goes.
pub const DAYS: &str = "missing_days";
/// How long the night waits for scans and playback to end.
const PATIENCE: Duration = Duration::from_secs(2 * 60 * 60);

pub fn is_part(name: &str) -> bool {
    name == ALL || PARTS.contains(&name)
}

/// What one part did. Null where it says nothing.
#[derive(Debug, Default)]
struct Did {
    titles: Option<i64>,
    files: Option<i64>,
    freed: Option<i64>,
    sizes: Option<(i64, i64)>,
}

pub async fn days(pool: &PgPool) -> Result<i32> {
    let days: Option<String> =
        sqlx::query_scalar("SELECT value FROM config WHERE account_id IS NULL AND key=$1")
            .bind(DAYS)
            .fetch_optional(pool)
            .await?;
    Ok(days.and_then(|days| days.parse().ok()).unwrap_or(30))
}

/// Queue one part, or all. `None` while it waits or runs.
pub async fn request(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    jobs: &Client,
    name: &'static str,
) -> Result<Option<i64>> {
    // Two requests must not both see an empty queue.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('heya.clean_up.request',0))")
        .execute(&mut **tx)
        .await?;
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM river_job WHERE kind='maintenance' AND args->>'name' IN ($1,$2)
           AND state IN ('available','pending','scheduled','retryable','running'))",
    )
    .bind(name)
    .bind(ALL)
    .fetch_one(&mut **tx)
    .await?;
    if active {
        return Ok(None);
    }
    // Not the maintenance queue: it has one worker and also runs the schedules.
    let job = jobs
        .insert(Task { name: name.into() })
        .opts(
            InsertOpts::default()
                .with_queue("default")
                .with_max_attempts(1),
        )
        .tx(&mut *tx)
        .await?;
    sqlx::query(super::INSERT_RUN)
        .bind(job.id())
        .bind(name)
        .bind(true)
        .execute(&mut **tx)
        .await?;
    Ok(Some(job.id()))
}

/// The work of the job `job`: one part, or each part with a run of its own.
pub(super) async fn run(pool: &PgPool, name: &str, job: i64) -> Result<i64> {
    if name != ALL {
        let id =
            sqlx::query_scalar("SELECT id FROM task_runs WHERE record_type='task' AND job_key=$1")
                .bind(job)
                .fetch_one(pool)
                .await?;
        // A person asked for this part alone: it takes the young files too.
        let done = part(pool, name, id, Rows::All).await;
        tell(pool).await;
        return done;
    }
    let days = days(pool).await?;
    let rows = if days == 0 {
        Rows::Replaced
    } else {
        Rows::Older(days)
    };
    let mut changed = 0;
    let mut failed = None;
    for name in PARTS {
        if name == DATABASE && !quiet(pool).await? {
            tracing::info!("the database waits for the next night: something ran all the time");
            continue;
        }
        // A run that was cut off left its row open.
        sqlx::query(
            "UPDATE task_runs SET outcome='interrupted',finished_at=clock_timestamp()
             WHERE record_type='task' AND task=$1 AND job_key IS NULL AND finished_at IS NULL",
        )
        .bind(name)
        .execute(pool)
        .await?;
        let id: Uuid = sqlx::query_scalar(super::INSERT_RUN)
            .bind(None::<i64>)
            .bind(name)
            .bind(false)
            .fetch_one(pool)
            .await?;
        let done = part(pool, name, id, rows).await;
        sqlx::query(
            "UPDATE task_runs SET finished_at=clock_timestamp(),outcome=$2,changed_count=$3 WHERE record_type='task' AND id=$1",
        )
        .bind(id)
        .bind(if done.is_ok() { "completed" } else { "failed" })
        .bind(done.as_ref().copied().unwrap_or(0))
        .execute(pool)
        .await?;
        // One part that fails does not keep the others from their work.
        match done {
            Ok(rows) => changed += rows,
            Err(error) => {
                tracing::warn!(part = name, "a part of the clean-up failed: {error:#}");
                failed = Some(error);
            }
        }
    }
    tell(pool).await;
    failed.map_or(Ok(changed), Err)
}

async fn tell(pool: &PgPool) {
    crate::http::tell_administrators(pool, "/v1/admin/clean-up").await;
}

async fn part(pool: &PgPool, name: &str, run: Uuid, rows: Rows) -> Result<i64> {
    let did = match name {
        MISSING => missing_files(pool, rows).await?,
        UNUSED => {
            // By itself Heya only counts. A person deletes it.
            let remove = matches!(rows, Rows::All);
            let (files, bytes) = crate::library::unused::run(pool, remove).await?;
            Did {
                files: Some(files),
                freed: Some(bytes),
                ..Did::default()
            }
        }
        _ => {
            let before = database_size(pool).await?;
            tasks::vacuum(pool).await?;
            let after = database_size(pool).await?;
            Did {
                freed: Some((before - after).max(0)),
                sizes: Some((before, after)),
                ..Did::default()
            }
        }
    };
    tracing::info!(
        part = name,
        titles = did.titles,
        files = did.files,
        bytes_freed = did.freed,
        "cleaned up"
    );
    sqlx::query(
        "UPDATE task_runs SET titles=$2,files=$3,bytes_freed=$4,size_before=$5,size_after=$6 WHERE record_type='task' AND id=$1",
    )
    .bind(run)
    .bind(did.titles)
    .bind(did.files)
    .bind(did.freed)
    .bind(did.sizes.map(|sizes| sizes.0))
    .bind(did.sizes.map(|sizes| sizes.1))
    .execute(pool)
    .await?;
    Ok(did.files.unwrap_or(0))
}

async fn missing_files(pool: &PgPool, rows: Rows) -> Result<Did> {
    let libraries: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM libraries WHERE removed_at IS NULL ORDER BY id")
            .fetch_all(pool)
            .await?;
    let mut removed = missing::Removed::default();
    for library in libraries {
        match missing::expire(pool, library, rows).await? {
            Some(of_library) => removed.add(&of_library),
            None => tracing::info!(%library, "missing files wait: a scan runs"),
        }
    }
    Ok(Did {
        titles: Some(removed.titles as i64),
        files: Some(removed.files as i64),
        ..Did::default()
    })
}

pub async fn database_size(pool: &PgPool) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT pg_database_size(current_database())")
        .fetch_one(pool)
        .await
}

/// Whether a scan runs or something plays now.
pub async fn busy(pool: &PgPool) -> sqlx::Result<Option<&'static str>> {
    let scan: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM river_job WHERE kind='library_scan' AND state='running')",
    )
    .fetch_one(pool)
    .await?;
    Ok(if scan {
        Some("scan_active")
    } else if crate::http::playing(pool, true).await? > 0 {
        Some("playback_active")
    } else {
        None
    })
}

async fn quiet(pool: &PgPool) -> sqlx::Result<bool> {
    let started = std::time::Instant::now();
    while busy(pool).await?.is_some() {
        if started.elapsed() > PATIENCE {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
    Ok(true)
}
