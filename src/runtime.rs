//! Database-backed heartbeats make separate HTTP, worker and cron processes visible.
use sqlx::PgPool;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

static RESTART: std::sync::LazyLock<CancellationToken> =
    std::sync::LazyLock::new(CancellationToken::new);

static DEVELOPMENT: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    matches!(
        std::env::var("HEYA_DEVELOPMENT").as_deref(),
        Ok("true" | "1")
    )
});

/// Whether this is a second server on the database of a running one. It answers
/// requests, but starts no work of its own, writes to no other service and
/// stores no file that a row would name: the running server has another disk.
pub(crate) fn development() -> bool {
    *DEVELOPMENT
}

/// Refuse to store a file that only this computer would have.
pub(crate) fn keeps_files() -> anyhow::Result<()> {
    anyhow::ensure!(
        !development(),
        "a development server stores no files for the database of another server"
    );
    Ok(())
}

/// Stop the services and start this program again.
pub fn restart() {
    RESTART.cancel();
}

pub fn restarting() -> bool {
    RESTART.is_cancelled()
}

pub async fn restart_requested() {
    RESTART.cancelled().await;
    tracing::info!("restarting on request");
}

/// Start the program again with the same arguments. On Unix it keeps its
/// process ID, so a service manager or container sees no exit.
pub fn replace() -> anyhow::Result<()> {
    let program = std::env::current_exe()?;
    let mut command = std::process::Command::new(program);
    command.args(std::env::args_os().skip(1));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec().into())
    }
    #[cfg(not(unix))]
    {
        command.spawn()?;
        Ok(())
    }
}

pub async fn heartbeat(
    pool: PgPool,
    stop: CancellationToken,
    http: bool,
    worker: bool,
    cron: bool,
) -> anyhow::Result<()> {
    let id = Uuid::now_v7();
    let metadata = worker && crate::metadata::service::configured();
    let role = [
        http.then_some("http"),
        worker.then_some("worker"),
        cron.then_some("cron"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("+");
    let mut system = System::new()
        .inspect_err(|error| tracing::warn!(%error,"host resource sampling unavailable"))
        .ok();
    let mut ticks = 0_u64;
    let mut timer = tokio::time::interval(Duration::from_secs(5));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _=stop.cancelled()=>break,
            _=timer.tick()=>{}
        }
        if let Err(error) = beat(&pool, id, &role, metadata).await {
            tracing::warn!(%error,"could not publish process heartbeat");
            continue;
        }
        if ticks.is_multiple_of(6)
            && let Some(system) = system.as_mut()
            && let Err(error) = sample(&pool, id, system, ticks / 6).await
        {
            tracing::warn!(%error,"could not publish process sample");
        }
        if ticks.is_multiple_of(120)
            && let Err(error) = sqlx::query(
                "DELETE FROM service_status WHERE last_heartbeat_at < now() - interval '1 hour'",
            )
            .execute(&pool)
            .await
        {
            tracing::warn!(%error, "could not retire stale process records");
        }
        ticks = ticks.wrapping_add(1);
    }
    let _ = sqlx::query("DELETE FROM service_status WHERE id=$1")
        .bind(id)
        .execute(&pool)
        .await;
    Ok(())
}

async fn beat(pool: &PgPool, id: Uuid, role: &str, metadata: bool) -> sqlx::Result<()> {
    let mut tx = crate::db::begin_unsynced(pool).await?;
    sqlx::query(
        "INSERT INTO service_status(id,role,version,metadata_configured) VALUES($1,$2,$3,$4)
         ON CONFLICT(id) DO UPDATE SET last_heartbeat_at=now()",
    )
    .bind(id)
    .bind(role)
    .bind(crate::VERSION)
    .bind(metadata)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

async fn sample(pool: &PgPool, id: Uuid, system: &mut System, sequence: u64) -> sqlx::Result<()> {
    let pid = Pid::from_u32(std::process::id());
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_cpu().with_memory(),
    );
    system.refresh_memory();
    let Some(process) = system.process(pid) else {
        return Ok(());
    };
    let cpu = (sequence > 0).then(|| process.cpu_usage());
    let mut tx = crate::db::begin_unsynced(pool).await?;
    sqlx::query(
        "UPDATE service_status SET cpu_percent=$2,resident_bytes=$3,available_bytes=$4,
             video_jobs=$5,total_bytes=$6 WHERE id=$1",
    )
    .bind(id)
    .bind(cpu)
    .bind(process.memory() as i64)
    .bind(system.available_memory() as i64)
    .bind(crate::accelerator::active_jobs())
    .bind(system.total_memory() as i64)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// The guarded passes that are inside one of their turns right now.
static TURNS: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

fn turns() -> std::sync::MutexGuard<'static, Vec<&'static str>> {
    TURNS.lock().unwrap_or_else(|error| error.into_inner())
}

/// A pass that says by name when it runs.
struct Named<F> {
    name: &'static str,
    pass: Pin<Box<F>>,
}

impl<F: Future> Future for Named<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<F::Output> {
        struct Turn(&'static str);
        impl Drop for Turn {
            fn drop(&mut self) {
                let mut running = turns();
                if let Some(at) = running.iter().position(|name| *name == self.0) {
                    running.swap_remove(at);
                }
            }
        }
        turns().push(self.name);
        let _turn = Turn(self.name);
        self.pass.as_mut().poll(context)
    }
}

/// A pass that nobody waits for takes its first look this long after the start,
/// each at its own second: the first pages are asked for right after a start.
/// What is due stays in the database. The service tests turn the wait off.
pub(crate) async fn after_start(seconds: u64) {
    if std::env::var_os("HEYA_NO_START_DELAY").is_none() {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
    }
}

/// Service tests that watch several successive maintenance passes need not
/// wait a minute between them. The work and its due dates stay unchanged.
pub(crate) fn pass_interval(normal: Duration) -> Duration {
    if cfg!(debug_assertions) && std::env::var_os("HEYA_TEST_FAST_PASSES").is_some() {
        normal.min(Duration::from_millis(250))
    } else {
        normal
    }
}

/// How often the runtime shows that it moves, and how late it may be.
const BEAT: Duration = Duration::from_millis(250);
const LATE: Duration = Duration::from_secs(1);
/// A stall that goes on is told of while it lasts.
const STILL_HELD: Duration = Duration::from_secs(10);

/// Say so when the async runtime stops moving, as when a pass computes for
/// seconds without giving way: nothing is answered in that time.
pub fn watch(stop: CancellationToken) {
    watch_with(stop, |held, passes| {
        tracing::warn!(
            held_ms = held.as_millis() as u64,
            passes,
            "the server answered nothing for a while"
        );
    });
}

fn watch_with(stop: CancellationToken, report: impl Fn(Duration, &str) + Send + 'static) {
    let beat = Arc::new(Mutex::new(Instant::now()));
    let beating = beat.clone();
    let ended = stop.clone();
    tokio::spawn(async move {
        while !ended.is_cancelled() {
            *beating.lock().unwrap_or_else(|error| error.into_inner()) = Instant::now();
            tokio::time::sleep(BEAT).await;
        }
    });
    // A thread of its own, which runs while the runtime is held.
    let watcher = std::thread::Builder::new().name("runtime watch".into());
    let spawned = watcher.spawn(move || {
        // Since when it has been held, by what, and whether that was told.
        let mut held: Option<(Instant, String, bool)> = None;
        while !stop.is_cancelled() {
            std::thread::sleep(BEAT);
            let last = *beat.lock().unwrap_or_else(|error| error.into_inner());
            if last.elapsed() > BEAT + LATE {
                let (since, passes, told) = held.get_or_insert_with(|| {
                    let running = turns().join(", ");
                    (last, running, false)
                });
                if !*told && since.elapsed() >= STILL_HELD {
                    report(since.elapsed(), passes);
                    *told = true;
                }
            } else if let Some((since, passes, told)) = held.take()
                && !told
            {
                report(last.duration_since(since), &passes);
            }
        }
    });
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not watch the runtime");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pass_that_holds_the_runtime_is_named() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (told, heard) = std::sync::mpsc::channel();
        let stop = CancellationToken::new();
        let ended = stop.clone();
        runtime.block_on(async move {
            watch_with(ended, move |held, passes| {
                let _ = told.send((held, passes.to_owned()));
            });
            tokio::time::sleep(BEAT * 2).await;
            tokio::spawn(guarded("a slow pass", || async {
                std::thread::sleep(Duration::from_secs(2));
            }))
            .await
            .unwrap();
            tokio::time::sleep(BEAT * 4).await;
        });
        let (held, passes) = heard.try_recv().unwrap();
        stop.cancel();
        assert!(held >= Duration::from_millis(1700), "{held:?}");
        assert_eq!(passes, "a slow pass");
        assert!(heard.try_recv().is_err());
    }
}

/// Run a background pass that must not take the server down. After a panic it
/// is logged and starts again a minute later, with nothing kept in memory.
pub async fn guarded<T, F: Future<Output = T>>(name: &'static str, pass: impl Fn() -> F) -> T {
    use futures_util::FutureExt;
    loop {
        let run = std::panic::AssertUnwindSafe(Named {
            name,
            pass: Box::pin(pass()),
        });
        match run.catch_unwind().await {
            Ok(done) => return done,
            Err(panic) => {
                let reason = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown");
                tracing::error!(
                    pass = name,
                    reason,
                    "a background pass crashed and starts again"
                );
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    }
}
