//! Server-wide engine settings. They live in `config` rows without an account.
//! Each process applies them again every few seconds, so a change needs no
//! restart.
use std::{
    sync::{
        Once, PoisonError, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::Result;
use riverqueue::WorkerTimeout;
use sqlx::{PgConnection, PgPool};

use crate::{
    accelerator,
    http::prepared,
    keys::{Key, Scope},
};

pub(crate) const VIDEO_CACHE_BYTES: &str = "video_cache_bytes";
pub(crate) const VIDEO_JOBS: &str = "video_jobs";
pub(crate) const VIDEO_ENGINE: &str = "video_engine";
pub(crate) const VIDEO_PREPARE: &str = "video_prepare";
pub(crate) const SONIC_TRACKS: &str = "sonic_tracks";

/// Memory that songs under analysis may hold together, in GB.
pub(crate) const SONIC_MEMORY: &str = "sonic_memory_gb";
pub(crate) const MOST_SONIC_TRACKS: usize = 32;
pub(crate) const MOST_SONIC_MEMORY: u64 = 1024;

/// One song for each core. The analysis runs at low priority.
pub(crate) fn default_sonic_tracks() -> usize {
    std::thread::available_parallelism().map_or(1, |cores| cores.get().min(MOST_SONIC_TRACKS))
}

/// A job queue whose number of workers is a setting.
pub(crate) struct Queue {
    pub name: &'static str,
    /// The config key.
    pub key: &'static str,
    pub default: usize,
    pub max: usize,
}

macro_rules! queues {
    ($($name:literal: $default:literal of $max:literal),* $(,)?) => {
        [$(Queue { name: $name, key: concat!("workers_", $name), default: $default, max: $max }),*]
    };
}

/// Every queue but music analysis, which has `sonic_tracks`. Scans, removals
/// and preparation read whole files, so their limits are low.
pub(crate) const QUEUES: [Queue; 12] = queues![
    "default": 4 of 16,
    "markers": 1 of 4,
    "library": 1 of 4,
    "library_processing": 2 of 8,
    "audio_preparation": 1 of 8,
    "video_preparation": 1 of 4,
    "artwork": 1 of 4,
    "beside": 1 of 2,
    "sonic_levels": 1 of 2,
    "sonic_now": 1 of 2,
    "on_screen": 1 of 2,
    "maintenance": 1 of 4,
];

/// The longest one run of a kind of background task may take.
pub(crate) struct Limit {
    /// The job kind, or the name of a maintenance task.
    pub kind: &'static str,
    /// The config key.
    pub key: &'static str,
    /// Seconds. None has no limit.
    pub default: Option<u64>,
}

macro_rules! limits {
    ($($kind:literal: $default:expr),* $(,)?) => {
        [$(Limit { kind: $kind, key: concat!("limit_", $kind), default: $default }),*]
    };
}

/// Loading a library has no total limit: a slow share is only slow. Reading a
/// file ends only when it stands still.
pub(crate) const LIMITS: [Limit; 20] = limits![
    "library_scan": None,
    "library_identify": None,
    "library_process": None,
    "library_probe": None,
    "sonic_analysis": Some(300),
    "detect_markers": Some(6 * 3600),
    "track_loudness": Some(660),
    "track_fingerprint": Some(660),
    "video_keyframes": Some(4 * 3600),
    "video_trickplay": Some(4 * 3600),
    "artwork_warm": Some(660),
    "on_screen": Some(3600),
    "save_beside": Some(3600),
    "reindex": Some(6 * 3600),
    "cleanup": Some(15 * 60),
    "vacuum": Some(6 * 3600),
    // It waits up to two hours for playback to end, and then does the rest.
    "clean_up": Some(12 * 3600),
    "missing_files": Some(3600),
    "unused_data": Some(3600),
    // It only tells the steps of songs to look for new ones.
    "song_edges": Some(3600),
];

/// The limits that a setting may set, in seconds.
pub(crate) const LIMIT_RANGE: std::ops::RangeInclusive<u64> = 10..=7 * 24 * 3600;

/// The stored limits of this process, in the order of `LIMITS`.
static STORED_LIMITS: RwLock<[Option<u64>; LIMITS.len()]> = RwLock::new([None; LIMITS.len()]);

/// The limit of a kind that is in `LIMITS`: its setting, else the default.
pub(crate) fn runtime(kind: &str) -> Option<Duration> {
    let index = LIMITS.iter().position(|limit| limit.kind == kind)?;
    let stored = STORED_LIMITS.read().unwrap_or_else(PoisonError::into_inner)[index];
    stored.or(LIMITS[index].default).map(Duration::from_secs)
}

/// The limit as the queue takes it. Reaching it cancels the job, which then
/// runs again while it has attempts left.
pub(crate) fn timeout(kind: &str) -> WorkerTimeout {
    runtime(kind).map_or(WorkerTimeout::Disabled, WorkerTimeout::After)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    /// Runtime limit of each of `LIMITS`, in its order. None keeps the default.
    pub limits: [Option<u64>; LIMITS.len()],
    /// Absent when the environment or the built-in default decides.
    pub video_cache_bytes: Option<u64>,
    pub video_jobs: usize,
    /// `auto`, `software` or a device ID.
    pub video_engine: String,
    /// Prepare seek indexes and previews for network libraries too.
    pub prepare_all: bool,
    pub sonic_tracks: usize,
    /// None keeps the default, a part of the free memory.
    pub sonic_memory_gb: Option<u64>,
    /// Workers of each of `QUEUES`, in its order.
    pub workers: [usize; QUEUES.len()],
}

impl Settings {
    /// Ignore a stored value that no longer parses.
    fn from_rows(rows: Vec<(String, String)>, prepare_env: Option<&str>) -> Self {
        let value = |name: &str| {
            rows.iter()
                .find(|(key, raw)| {
                    key == name
                        && Key::lookup(Scope::Server, key).is_ok_and(|key| key.parse(raw).is_ok())
                })
                .map(|(_, raw)| raw.as_str())
        };
        Self {
            limits: LIMITS
                .each_ref()
                .map(|limit| value(limit.key).and_then(|v| v.parse().ok())),
            video_cache_bytes: value(VIDEO_CACHE_BYTES).and_then(|v| v.parse().ok()),
            video_jobs: value(VIDEO_JOBS)
                .and_then(|v| v.parse().ok())
                .unwrap_or(accelerator::DEFAULT_JOBS),
            video_engine: value(VIDEO_ENGINE).unwrap_or(accelerator::AUTO).into(),
            prepare_all: value(VIDEO_PREPARE)
                .or(prepare_env)
                .is_some_and(|v| v == "all"),
            sonic_tracks: value(SONIC_TRACKS)
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(default_sonic_tracks),
            sonic_memory_gb: value(SONIC_MEMORY).and_then(|v| v.parse().ok()),
            workers: QUEUES.each_ref().map(|queue| {
                value(queue.key)
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(queue.default)
            }),
        }
    }
}

pub(crate) async fn load(pool: &PgPool) -> Result<Settings> {
    let keys: Vec<&str> = [
        VIDEO_CACHE_BYTES,
        VIDEO_JOBS,
        VIDEO_ENGINE,
        VIDEO_PREPARE,
        SONIC_TRACKS,
        SONIC_MEMORY,
    ]
    .into_iter()
    .chain(QUEUES.iter().map(|queue| queue.key))
    .chain(LIMITS.iter().map(|limit| limit.key))
    .collect();
    let rows =
        sqlx::query_as("SELECT key,value FROM config WHERE account_id IS NULL AND key=ANY($1)")
            .bind(keys)
            .fetch_all(pool)
            .await?;
    let env = std::env::var("HEYA_VIDEO_PREPARE").ok();
    Ok(Settings::from_rows(rows, env.as_deref()))
}

/// Store a validated value, or remove it to return to the default.
pub(crate) async fn store(conn: &mut PgConnection, name: &str, value: Option<&str>) -> Result<()> {
    let key = Key::lookup(Scope::Server, name)?;
    let Some(value) = value else {
        sqlx::query("DELETE FROM config WHERE account_id IS NULL AND key=$1")
            .bind(key.name())
            .execute(conn)
            .await?;
        return Ok(());
    };
    key.parse(value)?;
    sqlx::query(
        "INSERT INTO config(account_id,key,value) VALUES(NULL,$1,$2)
         ON CONFLICT (account_id,key) DO UPDATE SET value=excluded.value,updated_at=now()",
    )
    .bind(key.name())
    .bind(value)
    .execute(conn)
    .await?;
    Ok(())
}

static PREPARE_ALL: AtomicBool = AtomicBool::new(false);

/// The applied preparation scope of this process.
pub(crate) fn prepare_all() -> bool {
    PREPARE_ALL.load(Ordering::Relaxed)
}

/// Load the settings and put them into effect in this process.
pub(crate) async fn apply(pool: &PgPool) -> Result<Settings> {
    let settings = load(pool).await?;
    *STORED_LIMITS
        .write()
        .unwrap_or_else(PoisonError::into_inner) = settings.limits;
    prepared::set_cache_limit(settings.video_cache_bytes);
    accelerator::configure(settings.video_jobs, &settings.video_engine);
    accelerator::find_reshaper().await;
    let memory = settings.sonic_memory_gb;
    crate::sonic::room::configure(memory.unwrap_or_else(crate::sonic::room::default_gb));
    PREPARE_ALL.store(settings.prepare_all, Ordering::Relaxed);
    Ok(settings)
}

pub(crate) const REFRESH: Duration = Duration::from_secs(5);

/// Keep a process without a worker current. Calls after the first do nothing.
pub(crate) fn follow(pool: &PgPool) {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        let pool = pool.clone();
        tokio::spawn(async move {
            let mut timer = tokio::time::interval(REFRESH);
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            while !pool.is_closed() {
                timer.tick().await;
                if apply(&pool).await.is_err() {
                    tracing::warn!("could not read the engine settings");
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_keep_todays_behavior_and_bad_rows_are_ignored() {
        let defaults = Settings::from_rows(Vec::new(), None);
        assert_eq!(
            defaults,
            Settings {
                limits: [None; LIMITS.len()],
                video_cache_bytes: None,
                video_jobs: 6,
                video_engine: "auto".into(),
                prepare_all: false,
                sonic_tracks: default_sonic_tracks(),
                sonic_memory_gb: None,
                workers: [4, 1, 1, 2, 1, 1, 1, 1, 1, 1, 1, 1],
            }
        );
        assert!(Settings::from_rows(Vec::new(), Some("all")).prepare_all);
        let row = |key: &str, value: &str| (key.to_owned(), value.to_owned());
        let stored = Settings::from_rows(
            vec![
                row(VIDEO_CACHE_BYTES, "134217728"),
                row(VIDEO_JOBS, "17"),
                row(VIDEO_ENGINE, "cuda:1"),
                row(VIDEO_PREPARE, "on_demand"),
                row(SONIC_TRACKS, "4"),
                row(SONIC_MEMORY, "30"),
            ],
            Some("all"),
        );
        assert_eq!(stored.video_cache_bytes, Some(128 << 20));
        assert_eq!(stored.video_jobs, 6, "out of range");
        assert_eq!(stored.video_engine, "cuda:1");
        assert!(!stored.prepare_all, "the setting wins over the environment");
        assert_eq!(stored.sonic_tracks, 4);
        assert_eq!(stored.sonic_memory_gb, Some(30));
    }
}
