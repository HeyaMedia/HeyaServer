//! Copies of public answers from foreign servers, kept for a short time in
//! memory. Questions that arrive together share one read.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::sync::OnceCell;

struct Slot<T> {
    asked: Instant,
    cell: Arc<OnceCell<(Instant, Arc<T>)>>,
}

pub(super) struct Kept<T> {
    age: Duration,
    limit: usize,
    slots: Mutex<Option<HashMap<String, Slot<T>>>>,
}

impl<T> Kept<T> {
    pub(super) const fn new(age: Duration, limit: usize) -> Self {
        Self {
            age,
            limit,
            slots: Mutex::new(None),
        }
    }

    fn slots(&self) -> MutexGuard<'_, Option<HashMap<String, Slot<T>>>> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fresh(&self, cell: &OnceCell<(Instant, Arc<T>)>) -> Option<Arc<T>> {
        cell.get()
            .filter(|(at, _)| at.elapsed() < self.age)
            .map(|(_, value)| value.clone())
    }

    /// The copy that is here, if it is still fresh.
    pub(super) fn get(&self, key: &str) -> Option<Arc<T>> {
        self.fresh(&self.slots().as_ref()?.get(key)?.cell)
    }

    /// The kept copy, or the answer of `read`. A failed read keeps nothing.
    pub(super) async fn read<E>(
        &self,
        key: &str,
        read: impl AsyncFnOnce() -> Result<T, E>,
    ) -> Result<Arc<T>, E> {
        let cell = {
            let mut guard = self.slots();
            let slots = guard.get_or_insert_default();
            slots.retain(|_, slot| match slot.cell.get() {
                Some((at, _)) => at.elapsed() < self.age,
                None => Arc::strong_count(&slot.cell) > 1,
            });
            if let Some(slot) = slots.get(key) {
                slot.cell.clone()
            } else {
                if slots.len() >= self.limit
                    && let Some(oldest) = slots
                        .iter()
                        .min_by_key(|(_, slot)| slot.asked)
                        .map(|(key, _)| key.clone())
                {
                    slots.remove(&oldest);
                }
                let cell = Arc::new(OnceCell::new());
                let slot = Slot {
                    asked: Instant::now(),
                    cell: cell.clone(),
                };
                slots.insert(key.to_owned(), slot);
                cell
            }
        };
        if let Some(value) = self.fresh(&cell) {
            return Ok(value);
        }
        let (_, value) = cell
            .get_or_try_init(async || Ok((Instant::now(), Arc::new(read().await?))))
            .await?;
        Ok(value.clone())
    }
}
