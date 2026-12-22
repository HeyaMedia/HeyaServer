//! Live progress of background work, sent from workers to every HTTP process.
//!
//! Any task can report what it is doing:
//!
//! ```ignore
//! let update = Progress::new(Task::SonicAnalysis, Some(library.id), Phase::Analyzing)
//!     .at(&file.path)
//!     .count(done, total, Unit::Tracks);
//! progress::report(&mut *conn, update).await;
//! ```
//!
//! The activity feed attaches a report to the running job of the same kind and
//! library. Work without a job, such as the metadata consumer, appears on its
//! own while it reports. Reports are throttled to one per second per task and
//! library, and nothing is stored.
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) const CHANNEL: &str = "heya_progress_v1";
const INTERVAL: Duration = Duration::from_secs(1);
const STALE: Duration = Duration::from_secs(120);

/// The work being reported. Each name matches an activity `kind`.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Task {
    LibraryScan,
    LibraryIdentify,
    LibraryProcess,
    MetadataMatching,
    MetadataRefresh,
    SonicAnalysis,
    DetectMarkers,
}

impl Task {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::LibraryScan => "library_scan",
            Self::LibraryIdentify => "library_identify",
            Self::LibraryProcess => "library_process",
            Self::MetadataMatching => "metadata_matching",
            Self::MetadataRefresh => "metadata_refresh",
            Self::SonicAnalysis => "sonic_analysis",
            Self::DetectMarkers => "detect_markers",
        }
    }

    /// The task that reports for an activity kind. File probes run the processing steps.
    pub(crate) fn of_kind(kind: &str) -> Option<Self> {
        Some(match kind {
            "library_scan" => Self::LibraryScan,
            "library_identify" => Self::LibraryIdentify,
            "library_process" | "library_probe" => Self::LibraryProcess,
            "metadata_matching" => Self::MetadataMatching,
            "metadata_refresh" => Self::MetadataRefresh,
            "sonic_analysis" => Self::SonicAnalysis,
            "detect_markers" => Self::DetectMarkers,
            _ => return None,
        })
    }

    /// River runs every task except the metadata consumer, so its jobs carry the reports.
    pub(crate) fn has_job(self) -> bool {
        self != Self::MetadataMatching
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    /// Reading top-level folders.
    Listing,
    /// Confirming a listing of local files.
    Verifying,
    /// Probing media with FFmpeg.
    Inspecting,
    /// Reading NFO files, subtitles and other sidecars.
    Reading,
    Matching,
    Fetching,
    Analyzing,
    Detecting,
}

impl Phase {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Listing => "listing",
            Self::Verifying => "verifying",
            Self::Inspecting => "inspecting",
            Self::Reading => "reading",
            Self::Matching => "matching",
            Self::Fetching => "fetching",
            Self::Analyzing => "analyzing",
            Self::Detecting => "detecting",
        }
    }
}

/// What `done` and `total` count.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Unit {
    Folders,
    Files,
    Items,
    Tracks,
    Seasons,
}

impl Unit {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Folders => "folders",
            Self::Files => "files",
            Self::Items => "items",
            Self::Tracks => "tracks",
            Self::Seasons => "seasons",
        }
    }
}

/// What one task is working on. `current` and `detail` are display labels,
/// such as folder names inside the library or a title, never a host or an absolute path.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Progress {
    /// Empty for server-wide work.
    pub library_id: Option<Uuid>,
    pub task: Task,
    pub phase: Phase,
    pub current: Option<String>,
    pub detail: Option<String>,
    pub done: Option<i64>,
    pub total: Option<i64>,
    pub unit: Option<Unit>,
    /// Items found so far, such as files seen while listing folders.
    pub found: Option<i64>,
}

impl Progress {
    pub(crate) fn new(task: Task, library_id: Option<Uuid>, phase: Phase) -> Self {
        Self {
            library_id,
            task,
            phase,
            current: None,
            detail: None,
            done: None,
            total: None,
            unit: None,
            found: None,
        }
    }

    /// Label the work with the folders of a relative file path. See [`labels`].
    pub(crate) fn at(mut self, path: &str) -> Self {
        (self.current, self.detail) = labels(path);
        self
    }

    /// Label the work with a name, such as a title or a top-level folder.
    pub(crate) fn named(mut self, current: &str, detail: Option<&str>) -> Self {
        self.current = clean(current);
        self.detail = detail.and_then(clean);
        self
    }

    pub(crate) fn count(mut self, done: usize, total: usize, unit: Unit) -> Self {
        self.done = Some(done as i64);
        self.total = Some(total as i64);
        self.unit = Some(unit);
        self
    }

    pub(crate) fn found(mut self, found: usize) -> Self {
        self.found = Some(found as i64);
        self
    }
}

type Key = (Option<Uuid>, Task);
static SENT: LazyLock<Mutex<HashMap<Key, Instant>>> = LazyLock::new(Default::default);
static LATEST: LazyLock<Mutex<HashMap<Key, (Instant, Progress)>>> = LazyLock::new(Default::default);

/// Publish progress unless this task reported less than a second ago.
/// Progress is advisory, so a failed notification never stops the work.
pub(crate) async fn report<'e>(db: impl sqlx::PgExecutor<'e>, progress: Progress) {
    {
        let mut sent = SENT.lock().unwrap_or_else(|e| e.into_inner());
        let key = (progress.library_id, progress.task);
        if sent.get(&key).is_some_and(|at| at.elapsed() < INTERVAL) {
            return;
        }
        sent.insert(key, Instant::now());
    }
    let Ok(payload) = serde_json::to_string(&progress) else {
        return;
    };
    if let Err(error) = sqlx::query("SELECT pg_notify($1,$2)")
        .bind(CHANNEL)
        .bind(payload)
        .execute(db)
        .await
    {
        tracing::debug!(task = progress.task.as_str(), %error, "progress notification failed");
    }
}

/// Keep a notification received on [`CHANNEL`].
pub(crate) fn record(payload: &str) {
    if let Ok(progress) = serde_json::from_str::<Progress>(payload) {
        let mut latest = LATEST.lock().unwrap_or_else(|e| e.into_inner());
        latest.retain(|_, (at, _)| at.elapsed() < STALE);
        latest.insert(
            (progress.library_id, progress.task),
            (Instant::now(), progress),
        );
    }
}

/// The last progress a task reported for this library within the last two minutes.
pub(crate) fn latest(library_id: Option<Uuid>, task: Task) -> Option<Progress> {
    let latest = LATEST.lock().unwrap_or_else(|e| e.into_inner());
    latest
        .get(&(library_id, task))
        .filter(|(at, _)| at.elapsed() < STALE)
        .map(|(_, progress)| progress.clone())
}

/// Every report received within `window`.
pub(crate) fn recent(window: Duration) -> Vec<Progress> {
    let latest = LATEST.lock().unwrap_or_else(|e| e.into_inner());
    latest
        .values()
        .filter(|(at, _)| at.elapsed() < window)
        .map(|(_, progress)| progress.clone())
        .collect()
}

/// "Show (2020)/Season 02/episode.mkv" reads as "Show (2020)" and "Season 02".
/// Extras folders are left out, so "Movie (2019)/Trailers/x.mkv" reads as "Movie (2019)".
/// A file at the library root reads as its name without the extension.
pub(crate) fn labels(path: &str) -> (Option<String>, Option<String>) {
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let Some((file, folders)) = parts.split_last() else {
        return (None, None);
    };
    let folders = folders
        .iter()
        .position(|folder| super::inventory::extras_folder(folder).is_some())
        .map_or(folders, |at| &folders[..at]);
    match folders {
        [] => (
            clean(file.rsplit_once('.').map_or(file, |(stem, _)| stem)),
            None,
        ),
        [only] => (clean(only), None),
        [.., outer, inner] => (clean(outer), clean(inner)),
    }
}

/// A label without separators, control or direction characters, up to 160 characters.
pub(crate) fn clean(name: &str) -> Option<String> {
    let text: String = name
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '/' | '\\' | '\u{61C}' | '\u{200E}' | '\u{200F}'
                    | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
        })
        .take(160)
        .collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn both(path: &str) -> (Option<String>, Option<String>) {
        labels(path)
    }
    fn pair(current: &str, detail: Option<&str>) -> (Option<String>, Option<String>) {
        (Some(current.to_owned()), detail.map(str::to_owned))
    }

    #[test]
    fn labels_use_the_nearest_two_folders() {
        assert_eq!(
            both("Wings (1990)/Season 06/Wings - S06E01.mkv"),
            pair("Wings (1990)", Some("Season 06"))
        );
        assert_eq!(both("A/B/C/track.flac"), pair("B", Some("C")));
        assert_eq!(both("Movie (2020).mkv"), pair("Movie (2020)", None));
        assert_eq!(
            both("Terminator Dark Fate (2019)/Other/clip.mkv"),
            pair("Terminator Dark Fate (2019)", None)
        );
        assert_eq!(
            both("Show (2020)/Season 01/Behind the Scenes/x.mkv"),
            pair("Show (2020)", Some("Season 01"))
        );
        assert_eq!(clean("\u{202E}evil\u{7}").as_deref(), Some("evil"));
        assert_eq!(clean(" \u{200F} "), None);
    }

    #[test]
    fn tasks_round_trip_through_their_activity_kind() {
        for task in [
            Task::LibraryScan,
            Task::LibraryProcess,
            Task::MetadataMatching,
            Task::MetadataRefresh,
            Task::SonicAnalysis,
            Task::DetectMarkers,
        ] {
            assert_eq!(Task::of_kind(task.as_str()), Some(task));
            assert_eq!(serde_json::to_value(task).unwrap(), task.as_str());
        }
        assert_eq!(Task::of_kind("library_probe"), Some(Task::LibraryProcess));
    }
}
