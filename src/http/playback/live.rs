//! Transient render inputs and delivery counters for issued playback plans.
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
};

use tokio::sync::{Semaphore, SemaphorePermit};

use super::*;

static PLANS: LazyLock<Mutex<HashMap<Uuid, Arc<Runtime>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
// A replacement briefly holds both entries. Expired entries release their slots on the next access.
static SLOTS: Semaphore = Semaphore::const_new(1024);

pub(super) struct Runtime {
    pub plan: Plan,
    pub boundaries: Vec<i64>,
    pub video: Option<intent::StateData>,
    /// The account may hear the smaller copy of this file, not the file.
    copy_only: bool,
    /// An app of a compatible API plays it. Such an app cannot ask for more time,
    /// so reading moves the end.
    app: bool,
    expires: Arc<Mutex<crate::Timestamp>>,
    stats: Arc<Mutex<Stats>>,
    pub mutation: Arc<tokio::sync::Mutex<()>>,
    pub revision: Uuid,
    slot: Arc<SemaphorePermit<'static>>,
}

#[derive(Clone, Default)]
pub(super) struct Stats {
    pub last_segment: Option<i32>,
    pub last_segment_kbps: Option<i64>,
    pub seeks: i32,
    pub delivered_bytes: i64,
    pub decoder: Option<String>,
    pub encoder: Option<String>,
    pub error_code: Option<String>,
    pub pipeline_failover: bool,
    pub last_read: Option<std::time::Instant>,
}

fn prune(entries: &mut HashMap<Uuid, Arc<Runtime>>) {
    let now = chrono::Utc::now();
    entries.retain(|_, entry| entry.expires() > now);
}

pub(super) fn reserve() -> Result<SemaphorePermit<'static>> {
    prune(&mut PLANS.lock().unwrap());
    SLOTS
        .try_acquire()
        .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy"))
}

pub(super) fn register(
    id: Uuid,
    plan: Plan,
    boundaries: Vec<i64>,
    video: Option<intent::StateData>,
    (copy_only, app): (bool, bool),
    expires: crate::Timestamp,
    slot: SemaphorePermit<'static>,
) {
    PLANS.lock().unwrap().insert(
        id,
        Arc::new(Runtime {
            plan,
            boundaries,
            video,
            copy_only,
            app,
            expires: Arc::new(Mutex::new(expires)),
            stats: Arc::new(Mutex::new(Stats::default())),
            mutation: Arc::new(tokio::sync::Mutex::new(())),
            revision: Uuid::now_v7(),
            slot: Arc::new(slot),
        }),
    );
}

/// Streams that a client read from in the last minute.
pub(super) fn active() -> u32 {
    let entries: Vec<_> = PLANS.lock().unwrap().values().cloned().collect();
    entries
        .iter()
        .filter(|entry| {
            entry
                .stats()
                .last_read
                .is_some_and(|at| at.elapsed() < Duration::from_secs(60))
        })
        .count() as u32
}

pub(super) fn get(id: Uuid) -> Option<Arc<Runtime>> {
    let mut entries = PLANS.lock().unwrap();
    if entries
        .get(&id)
        .is_some_and(|entry| entry.expires() <= chrono::Utc::now())
    {
        entries.remove(&id);
    }
    entries.get(&id).cloned()
}

pub(super) fn require(id: Uuid) -> Result<Arc<Runtime>> {
    get(id).ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "playback_changed"))
}

/// The session, for a route that hands out the file or a conversion of it.
/// Every such route asks here; only the route of the smaller copy does not.
pub(super) fn full_file(id: Uuid) -> Result<Arc<Runtime>> {
    let runtime = require(id)?;
    if runtime.copy_only {
        return Err(super::hidden());
    }
    Ok(runtime)
}

pub(super) fn remove(id: Uuid) {
    PLANS.lock().unwrap().remove(&id);
}

/// A deleted subtitle leaves the plans that show it. Their video keeps playing.
pub(super) fn drop_subtitle(subtitle: Uuid) {
    for entry in PLANS.lock().unwrap().values_mut() {
        if entry
            .plan
            .external_subtitle
            .as_ref()
            .is_some_and(|selection| selection.file_id == subtitle)
        {
            let mut plan = entry.plan.clone();
            plan.external_subtitle = None;
            *entry = Arc::new(Runtime {
                plan,
                boundaries: entry.boundaries.clone(),
                video: entry.video.clone(),
                copy_only: entry.copy_only,
                app: entry.app,
                expires: entry.expires.clone(),
                stats: entry.stats.clone(),
                mutation: entry.mutation.clone(),
                revision: Uuid::now_v7(),
                slot: entry.slot.clone(),
            });
        }
    }
}

pub(super) fn revise(id: Uuid, previous: &Runtime, plan: Plan, video: intent::StateData) {
    PLANS.lock().unwrap().insert(
        id,
        Arc::new(Runtime {
            plan,
            boundaries: previous.boundaries.clone(),
            video: Some(video),
            copy_only: previous.copy_only,
            app: previous.app,
            expires: previous.expires.clone(),
            stats: previous.stats.clone(),
            mutation: previous.mutation.clone(),
            revision: Uuid::now_v7(),
            slot: previous.slot.clone(),
        }),
    );
}

impl Runtime {
    fn expires(&self) -> crate::Timestamp {
        *self.expires.lock().unwrap()
    }

    /// Whether reading should move the end now. The row is asked for this once
    /// in five minutes, not with each segment.
    pub fn wants_more_time(&self) -> bool {
        self.app && gains(self.expires(), chrono::Utc::now())
    }

    pub fn lives_until(&self, expires: crate::Timestamp) {
        *self.expires.lock().unwrap() = expires;
    }

    pub fn subtitle_stamp(&self) -> Option<&str> {
        self.plan
            .external_subtitle
            .as_ref()
            .map(|selection| selection.revision.as_str())
    }

    pub fn check_subtitle_stamp(&self, stamp: Option<&str>) -> Result<()> {
        if self.subtitle_stamp() != stamp {
            return Err(ApiError::new(StatusCode::CONFLICT, "rescan_required"));
        }
        Ok(())
    }

    pub fn stats(&self) -> Stats {
        self.stats.lock().unwrap().clone()
    }

    pub fn record(&self, update: impl FnOnce(&mut Stats)) {
        let mut stats = self.stats.lock().unwrap();
        stats.last_read = Some(std::time::Instant::now());
        update(&mut stats);
    }
}

fn gains(expires: crate::Timestamp, now: crate::Timestamp) -> bool {
    expires < now + chrono::Duration::minutes(4 * 60 - 5)
}

#[cfg(test)]
#[test]
fn the_end_moves_once_in_five_minutes() {
    let now = chrono::Utc::now();
    let left = |minutes| now + chrono::Duration::minutes(minutes);
    assert!(!gains(left(240), now) && !gains(left(236), now));
    assert!(gains(left(234), now) && gains(left(1), now));
}
