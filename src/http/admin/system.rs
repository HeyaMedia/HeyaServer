//! What the server's own machine does: load over the last hour, disk use and
//! the recent log.
use std::{
    collections::VecDeque,
    path::{Path as FilePath, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use super::*;
use crate::{journal, storage};
use sysinfo::{Disks, System};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/load",
            get_with(load, |op| {
                admin(op, "adminLoad")
                    .summary("Read the load of the serving host over the last hour, oldest first")
                    .response::<200, Json<Vec<LoadSample>>>()
            }),
        )
        .api_route(
            "/v1/admin/system",
            get_with(system_report, |op| {
                admin(op, "adminSystem")
                    .summary("Read what the server runs on and for how long")
                    .response::<200, Json<SystemReport>>()
            }),
        )
        .api_route(
            "/v1/admin/traffic",
            get_with(traffic_report, |op| {
                admin(op, "adminTraffic")
                    .summary("Read request times, open event streams and refused sign-ins")
                    .response::<200, Json<TrafficReport>>()
            }),
        )
        .api_route(
            "/v1/admin/storage",
            get_with(storage_report, |op| {
                admin(op, "adminStorage")
                    .summary("Read disk use of libraries, server data and the database")
                    .response::<200, Json<StorageReport>>()
            }),
        )
        .api_route(
            "/v1/admin/logs",
            get_with(logs, |op| {
                admin(op, "adminLogs")
                    .summary("Read recent log lines of the serving process, newest first")
                    .response::<200, Json<Vec<journal::Line>>>()
            }),
        )
        .api_route(
            "/v1/admin/logs/summary",
            get_with(log_summary, |op| {
                admin(op, "adminLogSummary")
                    .summary("Count the kept log lines by time and level, part and message")
                    .response::<200, Json<journal::Summary>>()
            }),
        )
        .api_route(
            "/v1/admin/log-level",
            get_with(log_level, |op| {
                admin(op, "adminLogLevel")
                    .summary("Read the log level of the serving process")
                    .response::<200, Json<LogLevel>>()
            })
            .put_with(set_log_level, |op| {
                admin(op, "adminSetLogLevel")
                    .summary("Change the log level until the serving process restarts")
                    .response::<200, Json<LogLevel>>()
            }),
        )
        .api_route(
            "/v1/admin/restart",
            post_with(restart, |op| {
                admin(op, "adminRestart")
                    .summary("Stop running work and start the serving process again")
                    .response::<202, ()>()
            }),
        )
}

/// Separate worker and cron processes keep running.
async fn restart(actor: Admin, State(pool): State<PgPool>) -> StatusCode {
    tracing::warn!("an administrator asked for a restart");
    // Written before the stop, which ends this process. A database that does
    // not answer can be the reason for the restart, so it does not hold it up.
    let written = tokio::time::timeout(Duration::from_secs(2), async {
        let mut conn = pool.acquire().await?;
        audit(&mut conn, &actor, "server.restart", "server").await?;
        Ok::<_, ApiError>(())
    })
    .await;
    if !matches!(written, Ok(Ok(()))) {
        tracing::warn!("the restart is not in the audit log");
    }
    // Let this answer leave first.
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        crate::runtime::restart();
    });
    StatusCode::ACCEPTED
}

const EVERY: Duration = Duration::from_secs(15);
const KEPT: usize = 240;

#[derive(Clone, Serialize, JsonSchema)]
struct LoadSample {
    at: crate::Timestamp,
    /// Use of all processors together, from 0 to 100.
    cpu_percent: f32,
    memory_used_bytes: u64,
    memory_total_bytes: u64,
    /// Media file bytes read into responses since the previous sample, per second.
    media_bytes_per_second: u64,
    /// HTTP requests answered since the previous sample.
    requests: u64,
    /// Streams that play. Paused ones and songs loaded ahead do not count.
    streams: u32,
    video_jobs: i32,
}

static LOAD: LazyLock<Mutex<VecDeque<LoadSample>>> = LazyLock::new(Mutex::default);

fn samples() -> std::sync::MutexGuard<'static, VecDeque<LoadSample>> {
    LOAD.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Records the host's load until the server stops.
pub(in crate::http) async fn record_load(pool: PgPool, stop: tokio_util::sync::CancellationToken) {
    LazyLock::force(&STARTED);
    let mut recorder = super::history::Recorder::new(pool.clone());
    let Ok(mut system) = System::new() else {
        tracing::warn!("host load history is unavailable");
        return;
    };
    system.refresh_cpu_usage();
    let (mut requests, mut bytes) = crate::http::traffic::totals();
    let mut streams = 0;
    let mut last = Instant::now();
    let mut timer = tokio::time::interval(EVERY);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    timer.tick().await;
    loop {
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = timer.tick() => {}
        }
        system.refresh_cpu_usage();
        system.refresh_memory();
        let now = crate::http::traffic::totals();
        let seconds = last.elapsed().as_secs_f64().max(1.0);
        last = Instant::now();
        // Without an answer it stays as it was.
        streams = match crate::http::playback::playing(&pool, false).await {
            Ok(count) => count as u32,
            Err(_) => streams,
        };
        let sample = LoadSample {
            at: chrono::Utc::now(),
            cpu_percent: system.global_cpu_usage().clamp(0.0, 100.0),
            memory_used_bytes: system
                .total_memory()
                .saturating_sub(system.available_memory()),
            memory_total_bytes: system.total_memory(),
            media_bytes_per_second: ((now.1 - bytes) as f64 / seconds) as u64,
            requests: now.0 - requests,
            streams,
            video_jobs: crate::accelerator::active_jobs(),
        };
        (requests, bytes) = now;
        recorder
            .add(super::history::Look {
                cpu_percent: sample.cpu_percent,
                memory_used_bytes: sample.memory_used_bytes,
                memory_total_bytes: sample.memory_total_bytes,
                streams: sample.streams,
                conversions: sample.video_jobs,
            })
            .await;
        let mut kept = samples();
        if kept.len() == KEPT {
            kept.pop_front();
        }
        kept.push_back(sample);
    }
}

/// When this process began to serve.
static STARTED: LazyLock<Instant> = LazyLock::new(Instant::now);

#[derive(Serialize, JsonSchema)]
struct SystemReport {
    version: &'static str,
    /// Name and version of the operating system.
    os: Option<String>,
    architecture: &'static str,
    processor: Option<String>,
    /// Physical cores. Null where the host does not tell.
    cores: Option<usize>,
    threads: usize,
    memory_total_bytes: u64,
    /// Graphics devices that FFmpeg can use.
    graphics: Vec<String>,
    server_uptime_seconds: u64,
    computer_uptime_seconds: Option<u64>,
}

async fn system_report(_: Admin) -> Json<SystemReport> {
    let mut graphics: Vec<String> = crate::accelerator::devices()
        .await
        .into_iter()
        .map(|device| device.name)
        .collect();
    graphics.sort();
    graphics.dedup();
    let mut system = System::new().ok();
    if let Some(system) = &mut system {
        system.refresh_cpu_all();
        system.refresh_memory();
    }
    let processor = system
        .as_ref()
        .and_then(|system| system.cpus().first())
        .map(|cpu| cpu.brand().trim().to_owned())
        .filter(|brand| !brand.is_empty());
    Json(SystemReport {
        version: crate::VERSION,
        os: System::long_os_version().ok(),
        architecture: std::env::consts::ARCH,
        processor,
        cores: System::physical_core_count().ok(),
        threads: std::thread::available_parallelism().map_or(0, std::num::NonZero::get),
        memory_total_bytes: system.as_ref().map_or(0, System::total_memory),
        graphics,
        server_uptime_seconds: STARTED.elapsed().as_secs(),
        computer_uptime_seconds: System::uptime().ok(),
    })
}

async fn load(_: Admin) -> Json<Vec<LoadSample>> {
    Json(samples().iter().cloned().collect())
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Listener {
    account_id: Uuid,
    username: String,
    /// Clients of this account that receive live changes now.
    streams: i64,
}

#[derive(Serialize, JsonSchema)]
struct TrafficReport {
    totals: crate::http::traffic::Traffic,
    requests: crate::http::traffic::RequestTraffic,
    listeners: Vec<Listener>,
    sign_ins: crate::http::sign_in::SignIns,
}

async fn traffic_report(_: Admin, State(pool): State<PgPool>) -> Result<Json<TrafficReport>> {
    let (accounts, streams): (Vec<Uuid>, Vec<i64>) =
        crate::http::events::open_streams().into_iter().unzip();
    let listeners = sqlx::query_as(
        "SELECT a.id AS account_id,a.username,n.streams
         FROM unnest($1::uuid[],$2::bigint[]) AS n(id,streams) JOIN accounts a ON a.id=n.id
         ORDER BY n.streams DESC,a.username",
    )
    .bind(accounts)
    .bind(streams)
    .fetch_all(&pool)
    .await?;
    Ok(Json(TrafficReport {
        totals: crate::http::traffic::snapshot(),
        requests: crate::http::traffic::requests(),
        listeners,
        sign_ins: crate::http::sign_in::snapshot(),
    }))
}

#[derive(Clone, Serialize, JsonSchema)]
pub(super) struct Disk {
    /// Where the disk is mounted.
    pub(super) mount: String,
    pub(super) total_bytes: u64,
    pub(super) available_bytes: u64,
    /// Whether the server's own data is on this disk.
    pub(super) data: bool,
    /// Libraries with a local folder on this disk.
    pub(super) libraries: Vec<String>,
}

#[derive(Clone, Serialize, JsonSchema)]
struct DataFolder {
    name: String,
    bytes: u64,
    files: u64,
}

#[derive(Clone, Serialize, JsonSchema, sqlx::FromRow)]
struct LibrarySize {
    id: Uuid,
    name: String,
    kind: String,
    files: i64,
    bytes: i64,
}

#[derive(Serialize, JsonSchema)]
struct StorageReport {
    data_path: String,
    /// Folders in the data directory. The server measures them at most every ten minutes.
    folders: Vec<DataFolder>,
    measured_at: crate::Timestamp,
    database_bytes: i64,
    backup: Backup,
    disks: Vec<Disk>,
    libraries: Vec<LibrarySize>,
}

#[derive(Clone)]
struct Measured {
    at: crate::Timestamp,
    taken: Instant,
    folders: Vec<DataFolder>,
}

static MEASURED: Mutex<Option<Measured>> = Mutex::new(None);
/// Held while the folders are being measured, so only one walk runs.
static MEASURING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Counts files below a folder without following links.
fn weigh(root: &FilePath) -> (u64, u64) {
    let (mut bytes, mut files) = (0, 0);
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            match entry.metadata() {
                Ok(info) if info.is_dir() => folders.push(entry.path()),
                Ok(info) if info.is_file() => {
                    bytes += info.len();
                    files += 1;
                }
                _ => {}
            }
        }
    }
    (bytes, files)
}

fn measure(root: &FilePath) -> Vec<DataFolder> {
    let mut folders: Vec<_> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| {
            let (bytes, files) = weigh(&entry.path());
            DataFolder {
                name: entry.file_name().to_string_lossy().into_owned(),
                bytes,
                files,
            }
        })
        .collect();
    folders.sort_by_key(|folder| std::cmp::Reverse(folder.bytes));
    folders
}

fn measured() -> std::sync::MutexGuard<'static, Option<Measured>> {
    MEASURED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Measure once at start, so the first answer has the sizes.
pub(crate) async fn measure_folders() {
    folders().await;
}

/// Answers with the kept sizes and measures old ones again in the background.
/// The first walk of a large data folder takes seconds, so the first answer
/// after a restart waits only briefly and can have no folders.
async fn folders() -> Measured {
    let kept = measured().clone();
    if let Some(kept) = &kept
        && kept.taken.elapsed() < Duration::from_secs(600)
    {
        return kept.clone();
    }
    let started = chrono::Utc::now();
    let walk = MEASURING.try_lock().ok().map(|guard| {
        tokio::task::spawn_blocking(move || {
            let fresh = Measured {
                folders: measure(&storage::dir("")),
                at: chrono::Utc::now(),
                taken: Instant::now(),
            };
            *measured() = Some(fresh.clone());
            drop(guard);
            fresh
        })
    });
    if let Some(kept) = kept {
        return kept;
    }
    if let Some(walk) = walk
        && let Ok(Ok(fresh)) = tokio::time::timeout(Duration::from_secs(1), walk).await
    {
        return fresh;
    }
    Measured {
        at: started,
        taken: Instant::now(),
        folders: Vec::new(),
    }
}

/// Assigns each path to the disk with the longest matching mount point.
pub(super) fn disks(data: &FilePath, roots: &[(String, String)]) -> Vec<Disk> {
    let Ok(known) = Disks::new_with_refreshed_list() else {
        return Vec::new();
    };
    let mut found: Vec<(PathBuf, Disk)> = Vec::new();
    let paths = std::iter::once((data, None)).chain(
        roots
            .iter()
            .map(|(library, path)| (FilePath::new(path), Some(library))),
    );
    for (path, library) in paths {
        let real = path.canonicalize();
        let Some(disk) = known
            .iter()
            .filter(|disk| {
                real.as_deref()
                    .unwrap_or(path)
                    .starts_with(disk.mount_point())
            })
            .max_by_key(|disk| disk.mount_point().as_os_str().len())
        else {
            continue;
        };
        let index = found
            .iter()
            .position(|(mount, _)| mount == disk.mount_point())
            .unwrap_or_else(|| {
                found.push((
                    disk.mount_point().to_owned(),
                    Disk {
                        mount: disk.mount_point().to_string_lossy().into_owned(),
                        total_bytes: disk.total_space(),
                        available_bytes: disk.available_space(),
                        data: false,
                        libraries: Vec::new(),
                    },
                ));
                found.len() - 1
            });
        let entry = &mut found[index].1;
        match library {
            None => entry.data = true,
            Some(library) if !entry.libraries.contains(library) => {
                entry.libraries.push(library.clone());
            }
            Some(_) => {}
        }
    }
    found.into_iter().map(|(_, disk)| disk).collect()
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(super) struct Backup {
    /// When the last good copy of the database was reported. Null when none was.
    last_at: Option<crate::Timestamp>,
    /// Whether that is more than two days ago. False when none was reported:
    /// then nobody set up reports.
    overdue: bool,
}

pub(super) async fn backup(pool: &PgPool) -> Result<Backup> {
    Ok(sqlx::query_as(
        "SELECT last_at,last_at<now()-interval '2 days' IS TRUE AS overdue
         FROM (SELECT max(finished_at) AS last_at FROM backups) b",
    )
    .fetch_one(pool)
    .await?)
}

async fn storage_report(_: Admin, State(pool): State<PgPool>) -> Result<Json<StorageReport>> {
    let libraries: Vec<LibrarySize> = sqlx::query_as(
        "SELECT l.id,l.name,l.kind,coalesce(f.files,0) AS files,coalesce(f.bytes,0) AS bytes
         FROM libraries l LEFT JOIN (
            SELECT library_id,sum(files)::bigint AS files,sum(bytes)::bigint AS bytes
            FROM library_sizes GROUP BY library_id) f ON f.library_id=l.id
         WHERE l.removed_at IS NULL ORDER BY bytes DESC,l.name",
    )
    .fetch_all(&pool)
    .await?;
    let database_bytes = sqlx::query_scalar("SELECT pg_database_size(current_database())")
        .fetch_one(&pool)
        .await?;
    let roots: Vec<(String, String)> = sqlx::query_as(
        "SELECT l.name,p.path FROM library_paths p JOIN libraries l ON l.id=p.library_id
         WHERE l.removed_at IS NULL AND p.path NOT LIKE 'smb://%' ORDER BY l.name",
    )
    .fetch_all(&pool)
    .await?;
    let measured = folders().await;
    let data = storage::dir("");
    let data_path = data.to_string_lossy().into_owned();
    // A lost network mount can block a file system call. Answer without disks then.
    let disks = tokio::time::timeout(
        Duration::from_secs(4),
        tokio::task::spawn_blocking(move || disks(&data, &roots)),
    )
    .await
    .ok()
    .and_then(std::result::Result::ok)
    .unwrap_or_default();
    Ok(Json(StorageReport {
        data_path,
        folders: measured.folders,
        measured_at: measured.at,
        database_bytes,
        backup: backup(&pool).await?,
        disks,
        libraries,
    }))
}

#[derive(Deserialize, JsonSchema)]
struct LogPage {
    /// The least severe level to return. The default is `info`.
    level: Option<journal::Severity>,
    /// One part of the server, as the lines and the summary name it.
    part: Option<String>,
    /// Text to find in the message, its details or its source.
    q: Option<String>,
    /// Return lines written at this time or earlier.
    until: Option<crate::Timestamp>,
    /// Return lines older than this sequence number.
    before: Option<u64>,
    /// Return only lines newer than this sequence number.
    after: Option<u64>,
    limit: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
struct LogFilter {
    level: Option<journal::Severity>,
    part: Option<String>,
    q: Option<String>,
}

fn wanted(
    level: Option<journal::Severity>,
    part: Option<String>,
    q: Option<String>,
) -> Result<journal::Wanted> {
    if [&part, &q]
        .into_iter()
        .flatten()
        .any(|text| text.len() > 200)
    {
        return Err(invalid());
    }
    Ok(journal::Wanted {
        least: level.unwrap_or(journal::Severity::Info),
        part: part.filter(|part| !part.is_empty()),
        text: q.map(|text| text.trim().to_owned()),
    })
}

async fn logs(_: Admin, Query(p): Query<LogPage>) -> Result<Json<Vec<journal::Line>>> {
    let redactor = super::support::Redactor::from_environment()?;
    let mut lines = journal::read(
        &wanted(p.level, p.part, p.q)?,
        p.until,
        p.before,
        p.after,
        limit(p.limit) as usize,
    );
    for line in &mut lines {
        redactor.line(&mut line.message, &mut line.details);
    }
    Ok(Json(lines))
}

async fn log_summary(_: Admin, Query(p): Query<LogFilter>) -> Result<Json<journal::Summary>> {
    let redactor = super::support::Redactor::from_environment()?;
    let mut summary = journal::summary(&wanted(p.level, p.part, p.q)?);
    for line in &mut summary.repeated {
        redactor.line(&mut line.message, &mut line.details);
    }
    Ok(Json(summary))
}

#[derive(Serialize, JsonSchema)]
struct LogLevel {
    /// The level of Heya's own modules now. Null when logging is off.
    level: Option<journal::Level>,
    /// Whether an administrator chose this level since the process started.
    overridden: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetLogLevel {
    /// Null returns to the configured level.
    level: Option<journal::Level>,
}

async fn log_level(_: Admin) -> Json<LogLevel> {
    let (level, overridden) = journal::level();
    Json(LogLevel { level, overridden })
}

async fn set_log_level(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(input): Json<SetLogLevel>,
) -> Result<Json<LogLevel>> {
    let mut tx = pool.begin().await?;
    let subject = input.level.map_or("configured", journal::Level::name);
    audit(&mut tx, &actor, "logging.configured", subject).await?;
    tx.commit().await?;
    journal::set_level(input.level).map_err(ApiError::unavailable)?;
    // A warning stays visible at every level but `error`.
    tracing::warn!(level = subject, "an administrator changed the log level");
    Ok(log_level(actor).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_are_measured_largest_first() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("small")).unwrap();
        std::fs::create_dir_all(root.path().join("large/deep")).unwrap();
        std::fs::write(root.path().join("small/a"), b"1").unwrap();
        std::fs::write(root.path().join("large/deep/b"), b"12345").unwrap();
        let found = measure(root.path());
        assert_eq!(found.len(), 2);
        assert_eq!(
            (found[0].name.as_str(), found[0].bytes, found[0].files),
            ("large", 5, 1)
        );
        let disks = disks(
            root.path(),
            &[("Films".into(), root.path().display().to_string())],
        );
        assert_eq!(disks.len(), 1);
        assert!(disks[0].data && disks[0].libraries == ["Films"]);
        assert!(disks[0].total_bytes >= disks[0].available_bytes);
    }
}
