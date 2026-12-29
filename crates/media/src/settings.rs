use crate::{
    accelerator,
    keys::{Key, Scope},
};
use anyhow::Result;
pub use heya_base::settings::*;
use riverqueue::WorkerTimeout;
use sqlx::PgPool;
use std::{
    sync::{PoisonError, RwLock},
    time::Duration,
};

/// The stored limits of this process, in the order of `LIMITS`.
static STORED_LIMITS: RwLock<[Option<u64>; LIMITS.len()]> = RwLock::new([None; LIMITS.len()]);

/// The limit of a kind that is in `LIMITS`: its setting, else the default.
pub fn runtime(kind: &str) -> Option<Duration> {
    let index = LIMITS.iter().position(|limit| limit.kind == kind)?;
    let stored = STORED_LIMITS.read().unwrap_or_else(PoisonError::into_inner)[index];
    stored.or(LIMITS[index].default).map(Duration::from_secs)
}

/// The limit as the queue takes it. Reaching it cancels the job, which then
/// runs again while it has attempts left.
pub fn timeout(kind: &str) -> WorkerTimeout {
    runtime(kind).map_or(WorkerTimeout::Disabled, WorkerTimeout::After)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Settings {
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

pub async fn load(pool: &PgPool) -> Result<Settings> {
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

/// The error chain for River and the log, without addresses or paths. Those
/// can name files, hosts, accounts and access tokens.
pub fn cause(error: &anyhow::Error) -> String {
    format!("{error:#}")
        .split_whitespace()
        .map(|word| {
            if word.contains('/') || word.contains('\\') {
                "<location>"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(400)
        .collect()
}

impl Settings {
    pub fn set_limits(&self) {
        *STORED_LIMITS
            .write()
            .unwrap_or_else(PoisonError::into_inner) = self.limits;
    }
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
