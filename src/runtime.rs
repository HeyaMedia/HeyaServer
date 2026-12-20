//! Database-backed heartbeats make separate HTTP, worker and cron processes visible.
use sqlx::PgPool;
use std::time::Duration;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub async fn heartbeat(
    pool: PgPool,
    stop: CancellationToken,
    http: bool,
    worker: bool,
    cron: bool,
) -> anyhow::Result<()> {
    let id = Uuid::new_v4();
    let mut system = System::new()
        .inspect_err(|error| tracing::warn!(%error,"host resource sampling unavailable"))
        .ok();
    let mut ticks = 0_u64;
    let metadata = worker && std::env::var_os("HEYA_METADATA_TOKEN").is_some();
    let mut timer = tokio::time::interval(Duration::from_secs(5));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _=stop.cancelled()=>break,
            _=timer.tick()=>{}
        }
        let result = sqlx::query(
            "INSERT INTO service_instance(id,version,http,worker,cron,metadata_configured)
            VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(id) DO UPDATE SET seen_at=now()",
        )
        .bind(id)
        .bind(crate::VERSION)
        .bind(http)
        .bind(worker)
        .bind(cron)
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
        ticks = ticks.wrapping_add(1);
    }
    let _ = sqlx::query("DELETE FROM service_instance WHERE id=$1")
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
    sqlx::query("INSERT INTO process_sample(instance_id,slot,cpu_percent,resident_bytes,available_bytes,video_jobs,total_bytes)
        VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(instance_id,slot) DO UPDATE SET sampled_at=now(),
        cpu_percent=excluded.cpu_percent,resident_bytes=excluded.resident_bytes,
        available_bytes=excluded.available_bytes,video_jobs=excluded.video_jobs,total_bytes=excluded.total_bytes")
        .bind(id).bind((sequence%120) as i16).bind(cpu).bind(process.memory() as i64)
        .bind(system.available_memory() as i64).bind(crate::accelerator::active_jobs()).bind(system.total_memory() as i64)
        .execute(pool).await?;
    Ok(())
}
