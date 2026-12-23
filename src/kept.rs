//! Totals that take long to count in a large library. A reader gets the kept
//! answer at once, and an older one is counted again behind it. Answers that
//! are quick to count are never kept, so a small library is always exact.
use std::{
    collections::HashMap,
    future::Future,
    hash::Hash,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const SLOW: Duration = Duration::from_millis(50);
const FRESH: Duration = Duration::from_secs(30);
/// Nobody asked for this long: count again before answering.
const OLD: Duration = Duration::from_secs(12 * 3600);
const MOST: usize = 256;

static EDITS: AtomicU64 = AtomicU64::new(0);

/// Someone changed the library by hand and expects to see it.
pub(crate) fn forget() {
    EDITS.fetch_add(1, Ordering::Relaxed);
}

struct Entry<V> {
    value: V,
    read: Instant,
    edits: u64,
    refreshing: bool,
}

pub(crate) struct Kept<K, V>(Mutex<HashMap<K, Entry<V>>>);

impl<K, V> Default for Kept<K, V> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<K, V> Kept<K, V>
where
    K: Clone + Eq + Hash + Send + 'static,
    V: Clone + Send + 'static,
{
    fn entries(&self) -> MutexGuard<'_, HashMap<K, Entry<V>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) async fn get<E, F>(&'static self, key: K, load: F) -> Result<V, E>
    where
        E: Send + 'static,
        F: Future<Output = Result<V, E>> + Send + 'static,
    {
        let kept = self.entries().get_mut(&key).and_then(|entry| {
            let age = entry.read.elapsed();
            if entry.edits != EDITS.load(Ordering::Relaxed) || age > OLD {
                return None;
            }
            let refresh = age > FRESH && !entry.refreshing;
            entry.refreshing |= refresh;
            Some((entry.value.clone(), refresh))
        });
        match kept {
            Some((value, false)) => Ok(value),
            Some((value, true)) => {
                tokio::spawn(async move {
                    // A failure is logged where it happens. The next reader tries again.
                    if self.read(key.clone(), load).await.is_err()
                        && let Some(entry) = self.entries().get_mut(&key)
                    {
                        entry.refreshing = false;
                    }
                });
                Ok(value)
            }
            None => self.read(key, load).await,
        }
    }

    async fn read<E, F>(&self, key: K, load: F) -> Result<V, E>
    where
        F: Future<Output = Result<V, E>>,
    {
        let edits = EDITS.load(Ordering::Relaxed);
        let start = Instant::now();
        let value = load.await?;
        let mut entries = self.entries();
        if start.elapsed() < SLOW {
            entries.remove(&key);
            return Ok(value);
        }
        if entries.len() >= MOST {
            entries.retain(|_, entry| entry.read.elapsed() < FRESH);
        }
        entries.insert(
            key,
            Entry {
                value: value.clone(),
                read: Instant::now(),
                edits,
                refreshing: false,
            },
        );
        Ok(value)
    }
}
