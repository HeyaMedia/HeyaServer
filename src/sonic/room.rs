//! The memory that songs under analysis may hold together. A song waits here
//! before it is decoded, and gives its part back when it is done.
use std::{
    pin::pin,
    sync::{
        LazyLock, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};
use sysinfo::System;
use tokio::sync::Notify;

const GIB: u64 = 1 << 30;
/// Kept for the models and the runtime that computes them.
const MODELS: u64 = 512 << 20;
/// One FFmpeg at a time decodes for a song.
const DECODER: u64 = 48 << 20;
/// The windows for CLAP and the patches for Discogs, with their samples.
const WINDOWS: u64 = 6 << 20;
/// 16 kHz mono as bytes and again as samples. The temporary file of the decode is
/// the bytes, until they are read.
const SECOND: u64 = 2 * 32_000;
/// The analysis reads the first ten minutes.
const MOST: u64 = 600;

static LIMIT: AtomicU64 = AtomicU64::new(0);
static ROOM: Room = Room::new();

/// A quarter of the memory that was free when Heya started, up to 4 GB.
pub(crate) fn default_gb() -> u64 {
    static FREE: LazyLock<u64> = LazyLock::new(|| {
        let free = System::new().map_or(0, |mut system| {
            system.refresh_memory();
            system
                .cgroup_limits()
                .map_or(system.available_memory(), |limits| limits.free_memory)
        });
        (free / 4 / GIB).clamp(1, 4)
    });
    *FREE
}

/// Apply the setting. Songs that have begun keep what they hold.
pub(crate) fn configure(gb: u64) {
    LIMIT.store(gb.max(1) * GIB, Ordering::Relaxed);
    ROOM.freed.notify_waiters();
}

fn limit() -> u64 {
    match LIMIT.load(Ordering::Relaxed) {
        0 => default_gb() * GIB,
        bytes => bytes,
    }
    .saturating_sub(MODELS)
}

/// Whether a file of this size is read into memory whole. A long recording that
/// would take much of the room is read from the disk as it is needed.
fn fits(size: u64, limit: u64) -> bool {
    size <= limit / 4
}

/// Bytes of a song of this length. Without a length it counts as the longest.
fn need(duration_ms: Option<i64>) -> u64 {
    let seconds = duration_ms.map_or(MOST, |ms| ms.max(0).unsigned_abs().div_ceil(1000));
    DECODER + WINDOWS + seconds.min(MOST) * SECOND
}

/// Room for one song, and whether there is some for its whole file. A song that
/// somebody waits for goes in at once.
pub(super) async fn enter(
    duration_ms: Option<i64>,
    size: u64,
    waits: bool,
) -> (Held<'static>, bool) {
    let whole = fits(size, limit());
    let bytes = need(duration_ms) + if whole { size } else { 0 };
    (ROOM.enter(bytes, waits, limit).await, whole)
}

struct Room {
    used: Mutex<u64>,
    freed: Notify,
    /// Whoever waits holds this, so the songs go in as they came and small
    /// ones do not pass a long one for ever.
    line: tokio::sync::Mutex<()>,
}

pub(super) struct Held<'a> {
    room: &'a Room,
    bytes: u64,
}

impl Room {
    const fn new() -> Self {
        Self {
            used: Mutex::new(0),
            freed: Notify::const_new(),
            line: tokio::sync::Mutex::const_new(()),
        }
    }

    async fn enter(&self, bytes: u64, waits: bool, limit: impl Fn() -> u64) -> Held<'_> {
        if !waits {
            return self.take(bytes, u64::MAX).expect("no limit");
        }
        let _turn = self.line.lock().await;
        loop {
            let mut freed = pin!(self.freed.notified());
            freed.as_mut().enable();
            if let Some(held) = self.take(bytes, limit()) {
                return held;
            }
            freed.await;
        }
    }

    /// An empty room takes a song of any size.
    fn take(&self, bytes: u64, limit: u64) -> Option<Held<'_>> {
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        if *used > 0 && used.saturating_add(bytes) > limit {
            return None;
        }
        *used += bytes;
        Some(Held { room: self, bytes })
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        *self
            .room
            .used
            .lock()
            .unwrap_or_else(PoisonError::into_inner) -= self.bytes;
        self.room.freed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    const SOON: Duration = Duration::from_millis(50);

    #[tokio::test]
    async fn songs_wait_for_room_in_their_order() {
        let room = Room::new();
        let ten = || 10;
        // One that is larger than the room goes in alone.
        let large = room.enter(50, true, ten).await;
        assert!(timeout(SOON, room.enter(1, true, ten)).await.is_err());
        // One that somebody waits for does not queue.
        let urgent = room.enter(5, false, ten).await;
        drop((large, urgent));

        let first = room.enter(6, true, ten).await;
        let mut long = pin!(room.enter(8, true, ten));
        assert!(timeout(SOON, &mut long).await.is_err());
        // There is room for a small one, but the long one came before it.
        let mut small = pin!(room.enter(2, true, ten));
        assert!(timeout(SOON, &mut small).await.is_err());
        drop(first);
        let long = timeout(SOON, long).await.unwrap();
        let small = timeout(SOON, small).await.unwrap();
        drop((long, small));
        assert_eq!(*room.used.lock().unwrap(), 0);
    }

    #[test]
    fn a_song_needs_what_it_decodes() {
        assert_eq!(need(None), need(Some(3_600_000)));
        assert!(need(Some(240_000)) < need(None));
        assert!(need(None) < 128 << 20);
        // Two hours of FLAC are read in place, a song is not.
        assert!(!fits(1 << 30, 3584 << 20));
        assert!(fits(40 << 20, 512 << 20));
    }
}
