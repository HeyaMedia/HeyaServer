//! Loading data has no total limit: a slow share is only slow. A file is put
//! aside when nothing has arrived from it for a while.
use std::{
    path::Path,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use axum::body::Bytes;
use futures_util::future::BoxFuture;
use tokio::time::Instant;

use super::volume::{Entry, Error, Handle, Identity, Opened, Remote, Stat};

/// Without a byte or an answer for this long, a file stands still.
const STILL: Duration = Duration::from_secs(5 * 60);

/// When storage last gave something.
#[derive(Clone)]
pub(crate) struct Watch(Arc<Mutex<Instant>>);

impl Watch {
    /// The clock starts now. A local path gives no sign of its own, so for it
    /// this is the longest one file may take.
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    fn arrived(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    fn last(&self) -> Instant {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `work`, which reads through a volume that reports to this watch.
    /// `None` means that it stood still and was dropped.
    pub(crate) async fn run<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        self.arrived();
        let mut work = std::pin::pin!(WATCHED.scope((), work));
        loop {
            tokio::select! {
                done = &mut work => return Some(done),
                () = tokio::time::sleep_until(self.last() + STILL) => {
                    if self.last().elapsed() >= STILL {
                        return None;
                    }
                }
            }
        }
    }
}

tokio::task_local! {
    static WATCHED: ();
}

/// Whether a watch guards this work, so that its tools need no limit of their own.
pub(crate) fn watched() -> bool {
    WATCHED.try_with(|()| ()).is_ok()
}

/// Network storage or one of its handles, reporting each answer to a watch.
pub(crate) struct Reporting<T: ?Sized> {
    pub(crate) inner: Arc<T>,
    pub(crate) watch: Watch,
}

impl<T: ?Sized> Reporting<T> {
    async fn note<V>(&self, read: impl Future<Output = Result<V, Error>>) -> Result<V, Error> {
        let answer = read.await;
        if answer.is_ok() {
            self.watch.arrived();
        }
        answer
    }
}

impl Remote for Reporting<dyn Remote> {
    fn list<'a>(&'a self, dir: &'a Path) -> BoxFuture<'a, Result<Vec<Entry>, Error>> {
        Box::pin(self.note(self.inner.list(dir)))
    }

    fn stat<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Stat, Error>> {
        Box::pin(self.note(self.inner.stat(path)))
    }

    fn open<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Opened, Error>> {
        Box::pin(async move {
            let (inner, stat) = self.note(self.inner.open(path)).await?;
            let handle: Arc<dyn Handle> = Arc::new(Reporting {
                inner,
                watch: self.watch.clone(),
            });
            Ok((handle, stat))
        })
    }

    fn stamp(&self, path: &Path, stat: &Stat) -> String {
        self.inner.stamp(path, stat)
    }

    fn object_key(&self, stat: &Stat) -> Option<String> {
        self.inner.object_key(stat)
    }

    fn identity(&self) -> BoxFuture<'_, Result<Identity, Error>> {
        Box::pin(self.note(self.inner.identity()))
    }
}

impl Handle for Reporting<dyn Handle> {
    fn read_at(&self, offset: u64, len: usize) -> BoxFuture<'_, Result<Bytes, Error>> {
        Box::pin(self.note(self.inner.read_at(offset, len)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn only_standstill_ends_a_file() {
        let watch = Watch::new();
        let slow = async {
            for _ in 0..10 {
                tokio::time::sleep(STILL / 2).await;
                watch.arrived();
            }
        };
        assert!(watch.run(slow).await.is_some());
        assert!(watch.run(std::future::pending::<()>()).await.is_none());
    }
}
