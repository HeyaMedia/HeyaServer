//! Support exports have a strict field allowlist. Keep names, paths, URLs,
//! credentials and raw failure messages out of this type.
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
    sqlx::query_as("SELECT r.instance_id,r.sampled_at AS sampled_at,r.cpu_percent,r.resident_bytes,
        r.total_bytes,r.available_bytes,r.video_jobs FROM process_sample r JOIN service_instance p ON p.id=r.instance_id
        WHERE p.seen_at>=now()-interval '20 seconds' AND r.sampled_at>=now()-interval '1 hour'
        ORDER BY r.sampled_at DESC LIMIT 2400").fetch_all(pool).await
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
        count(*) FILTER(WHERE http) http_processes,count(*) FILTER(WHERE worker) workers,
        count(*) FILTER(WHERE cron) schedulers,
        (SELECT count(*) FROM scan_run WHERE stage='failed' AND finished_at>=now()-interval '1 day') scan_errors_24h,
        (SELECT count(*) FROM playback p JOIN file_ticket t ON p.ticket=t.digest
            WHERE t.expires_at>now() AND p.error_code IS NOT NULL) playback_errors,
        (SELECT count(*) FROM metadata_snapshot WHERE wanted) pending_snapshots,
        (SELECT count(*) FROM metadata_snapshot WHERE error_code IS NOT NULL) failed_snapshots,
        (SELECT count(*) FROM sonic_profile WHERE version=$1 AND details IS NOT NULL) sonic_profiles,
        (SELECT count(*) FROM sonic_profile WHERE version=$1 AND error_code IS NOT NULL) sonic_errors,
        (SELECT max(resident_bytes) FROM process_sample WHERE sampled_at>=now()-interval '1 hour') peak_resident_bytes,
        (SELECT max(cpu_percent) FROM process_sample WHERE sampled_at>=now()-interval '1 hour') peak_cpu_percent
        FROM service_instance WHERE seen_at>=now()-interval '20 seconds'")
        .bind(crate::sonic::VERSION).fetch_one(pool).await?;
    let stats = crate::stats::read(pool).await?;
    let (ffmpeg, ffprobe, devices) = tokio::join!(
        installed("ffmpeg"),
        installed("ffprobe"),
        accelerator::devices()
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
        queue: stats.queue,
        library: stats.library,
    })
}
