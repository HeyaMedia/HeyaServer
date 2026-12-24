//! Database-backed heartbeats make separate HTTP, worker and cron processes visible.
use sqlx::PgPool;
use std::time::Duration;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

static RESTART: std::sync::LazyLock<CancellationToken> =
    std::sync::LazyLock::new(CancellationToken::new);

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
    let metadata = worker && std::env::var_os("HEYA_METADATA_TOKEN").is_some();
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
        let result = sqlx::query(
            "INSERT INTO service_status(id,role,version,metadata_configured) VALUES($1,$2,$3,$4)
             ON CONFLICT(id) DO UPDATE SET last_heartbeat_at=now()",
        )
        .bind(id)
        .bind(&role)
        .bind(crate::VERSION)
        .bind(metadata)
        .execute(&pool)
        .await;
        if let Err(error) = result {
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
    .execute(pool)
    .await?;
    Ok(())
}

/// Run a background pass that must not take the server down. After a panic it
/// is logged and starts again a minute later, with nothing kept in memory.
pub async fn guarded<T, F: Future<Output = T>>(name: &'static str, pass: impl Fn() -> F) -> T {
    use futures_util::FutureExt;
    loop {
        let run = std::panic::AssertUnwindSafe(Box::pin(pass()));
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
