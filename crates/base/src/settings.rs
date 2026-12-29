use anyhow::Result;
use sqlx::PgConnection;

use crate::keys::{Key, Scope};

pub const VIDEO_CACHE_BYTES: &str = "video_cache_bytes";
pub const VIDEO_JOBS: &str = "video_jobs";
pub const VIDEO_ENGINE: &str = "video_engine";
pub const VIDEO_PREPARE: &str = "video_prepare";
pub const SONIC_TRACKS: &str = "sonic_tracks";

/// Memory that songs under analysis may hold together, in GB.
pub const SONIC_MEMORY: &str = "sonic_memory_gb";
pub const MOST_SONIC_TRACKS: usize = 32;
pub const MOST_SONIC_MEMORY: u64 = 1024;

/// One song for each core. The analysis runs at low priority.
pub fn default_sonic_tracks() -> usize {
    std::thread::available_parallelism().map_or(1, |cores| cores.get().min(MOST_SONIC_TRACKS))
}

/// A job queue whose number of workers is a setting.
pub struct Queue {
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
pub const QUEUES: [Queue; 12] = queues![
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
pub struct Limit {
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
pub const LIMITS: [Limit; 20] = limits![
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
pub const LIMIT_RANGE: std::ops::RangeInclusive<u64> = 10..=7 * 24 * 3600;

/// Store a validated value, or remove it to return to the default.
pub async fn store(conn: &mut PgConnection, name: &str, value: Option<&str>) -> Result<()> {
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
