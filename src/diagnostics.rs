//! Support exports have a strict field allowlist. Keep names, paths, URLs,
//! credentials and raw failure messages out of this type.
mod database;

use crate::accelerator;
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use std::time::Duration;
use tokio::process::Command;

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub struct ResourceSample {
    pub instance_id: uuid::Uuid,
    sampled_at: crate::Timestamp,
    /// 100 percent represents one fully occupied logical CPU.
    cpu_percent: Option<f32>,
    resident_bytes: i64,
    total_bytes: i64,
    available_bytes: i64,
    video_jobs: i32,
}

pub async fn resources(pool: &PgPool) -> sqlx::Result<Vec<ResourceSample>> {
    sqlx::query_as(
        "SELECT id AS instance_id,last_heartbeat_at AS sampled_at,cpu_percent,resident_bytes,
                total_bytes,available_bytes,video_jobs FROM service_status
         WHERE last_heartbeat_at>=now()-interval '20 seconds' AND resident_bytes IS NOT NULL
         ORDER BY last_heartbeat_at DESC",
    )
    .fetch_all(pool)
    .await
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct ServiceHealth {
    observed_at: crate::Timestamp,
    migration: i64,
    database_bytes: i64,
    http_processes: i64,
    workers: i64,
    schedulers: i64,
    scan_errors_24h: i64,
    playback_errors: i64,
    pending_snapshots: i64,
    failed_snapshots: i64,
    sonic_profiles: i64,
    sonic_errors: i64,
    peak_resident_bytes: Option<i64>,
    peak_cpu_percent: Option<f32>,
}

#[derive(Serialize, JsonSchema)]
pub struct SupportReport {
    version: &'static str,
    os: &'static str,
    architecture: &'static str,
    ffmpeg: bool,
    ffprobe: bool,
    video_candidates: Vec<accelerator::Engine>,
    model_version: &'static str,
    services: ServiceHealth,
    #[serde(skip_serializing_if = "Option::is_none")]
    database: Option<database::DatabaseReport>,
    queue: crate::stats::Queue,
    library: crate::stats::LibraryStats,
}

async fn installed(binary: &str) -> bool {
    let mut command = Command::new(binary);
    command.arg("-version");
    matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            crate::library::probe::output(command, 128 * 1024)
        )
        .await,
        Ok(Ok(Some(_)))
    )
}

pub async fn report(pool: &PgPool) -> sqlx::Result<SupportReport> {
    let services=sqlx::query_as("SELECT now() AS observed_at,
        (SELECT max(version) FROM _sqlx_migrations WHERE success) AS migration,
        pg_database_size(current_database()) AS database_bytes,
        count(*) FILTER(WHERE 'http'=ANY(string_to_array(role,'+'))) http_processes,
        count(*) FILTER(WHERE 'worker'=ANY(string_to_array(role,'+'))) workers,
        count(*) FILTER(WHERE 'cron'=ANY(string_to_array(role,'+'))) schedulers,
        (SELECT count(*) FROM task_runs WHERE task='library_scan' AND outcome='failed'
            AND finished_at>=now()-interval '1 day') scan_errors_24h,
        (SELECT count(*) FROM task_runs WHERE task='playback' AND outcome='failed'
            AND finished_at>=now()-interval '1 day') playback_errors,
        (SELECT count(*) FROM entity_metadata m WHERE match_state IN ('queued','pending')
            AND (SELECT e.available FROM entities e WHERE e.id=m.entity_id)) pending_snapshots,
        (SELECT count(*) FROM entity_metadata WHERE match_state='failed') failed_snapshots,
        (SELECT count(*) FROM sonic_analysis WHERE model_version=$1 AND embedding IS NOT NULL) sonic_profiles,
        (SELECT count(*) FROM river_job WHERE kind='sonic_analysis' AND state='discarded') sonic_errors,
        max(resident_bytes) peak_resident_bytes,max(cpu_percent) peak_cpu_percent
        FROM service_status WHERE last_heartbeat_at>=now()-interval '20 seconds'")
        .bind(crate::sonic::VERSION).fetch_one(pool).await?;
    let stats = crate::stats::read(pool).await?;
    let (ffmpeg, ffprobe, devices, database) = tokio::join!(
        installed("ffmpeg"),
        installed("ffprobe"),
        accelerator::devices(),
        tokio::time::timeout(Duration::from_secs(2), database::report(pool))
    );
    Ok(SupportReport {
        version: crate::VERSION,
        os: std::env::consts::OS,
        architecture: std::env::consts::ARCH,
        ffmpeg,
        ffprobe,
        video_candidates: devices.iter().map(|d| d.engine).collect(),
        model_version: crate::sonic::VERSION,
        services,
        database: database.ok().and_then(Result::ok),
        queue: stats.queue,
        library: stats.library,
    })
}
