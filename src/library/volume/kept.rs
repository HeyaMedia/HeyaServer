//! Files on a share that were just read, still open.
//!
//! A player and FFmpeg ask for a file again with each jump, often many times in
//! a row. To open it anew, the server asks the database for the share, checks
//! the root folder and opens the file, one round trip after the other. A file
//! that is still open needs one: what is at its path now. Only when that has the
//! same stamp, with the same file ID, the open file is used. So a file that was
//! changed, replaced or removed is never served from here.
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::body::Bytes;
use futures_util::future::BoxFuture;
use tokio::{sync::OnceCell, time::Instant};
use uuid::Uuid;

use super::{Error, File, Handle, Kind, Purpose, Ranged, Reader, Volume};

/// How long a file stays open after its last reader.
const KEEP: Duration = Duration::from_secs(15);
const MOST: usize = 32;

/// The library folder, and whether a player or a scan reads.
pub(super) type Owner = (Uuid, Purpose);

struct Open {
    owner: Owner,
    volume: Volume,
    path: PathBuf,
    stamp: String,
    handle: Arc<dyn Handle>,
    size: u64,
    used: Instant,
}

impl Open {
    fn is(&self, owner: Owner, path: &Path, stamp: &str) -> bool {
        self.owner == owner && self.stamp == stamp && self.path == path
    }

    fn read(&self) -> bool {
        Arc::strong_count(&self.handle) > 1
    }
}

/// A kept file as one request reads it. When its first read fails, the file is
/// opened again once. After any failure the next request opens it anew.
struct Again {
    kept: Arc<dyn Handle>,
    volume: Volume,
    path: PathBuf,
    stamp: String,
    /// Bytes were read, so they may be with the player already.
    read: AtomicBool,
    anew: OnceCell<Arc<dyn Handle>>,
}

impl Handle for Again {
    fn read_at(&self, offset: u64, len: usize) -> BoxFuture<'_, Result<Bytes, Error>> {
        Box::pin(async move {
            if let Some(anew) = self.anew.get() {
                return anew.read_at(offset, len).await;
            }
            let error = match self.kept.read_at(offset, len).await {
                Ok(bytes) => {
                    self.read.store(true, Ordering::Relaxed);
                    return Ok(bytes);
                }
                Err(error) => error,
            };
            close(&self.kept);
            // A storage that does not answer is not asked twice.
            if self.read.load(Ordering::Relaxed)
                || matches!(error, Error::Unreachable(_) | Error::Changed)
            {
                return Err(error);
            }
            let open = async || {
                let (file, _) = self.volume.opened(&self.path, &self.stamp).await?;
                match file.reader {
                    Reader::Ranged(reader) => Ok(reader.handle),
                    Reader::Local(_) => Err(Error::Changed),
                }
            };
            let anew = self.anew.get_or_try_init(open).await?;
            anew.read_at(offset, len).await
        })
    }

    fn near(&self) -> BoxFuture<'_, Option<PathBuf>> {
        self.anew.get().unwrap_or(&self.kept).near()
    }
}

fn close(handle: &Arc<dyn Handle>) {
    OPEN.lock()
        .unwrap()
        .retain(|one| !Arc::ptr_eq(&one.handle, handle));
}

static OPEN: Mutex<Vec<Open>> = Mutex::new(Vec::new());

/// Leave the file open for the next request. A server without file IDs cannot
/// tell a replaced file from the old one, so its files are not kept.
pub(super) fn keep(file: &File, file_id: Option<u64>) {
    let Reader::Ranged(reader) = &file.reader else {
        return;
    };
    let (Some(owner), Some(_)) = (file.volume.owner(), file_id) else {
        return;
    };
    let mut open = OPEN.lock().unwrap();
    open.retain(|one| !one.is(owner, &file.path, &file.stamp));
    if open.len() >= MOST {
        // One that nobody reads goes first.
        let oldest = (0..open.len()).min_by_key(|&at| (open[at].read(), open[at].used));
        oldest.map(|at| open.swap_remove(at));
    }
    open.push(Open {
        owner,
        volume: file.volume.clone(),
        path: file.path.clone(),
        stamp: file.stamp.clone(),
        handle: reader.handle.clone(),
        size: file.size,
        used: Instant::now(),
    });
    let (path, stamp) = (file.path.clone(), file.stamp.clone());
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(KEEP).await;
            if expire(owner, &path, &stamp) {
                return;
            }
        }
    });
}

/// Close the file when its last reader left long enough ago.
fn expire(owner: Owner, path: &Path, stamp: &str) -> bool {
    let mut open = OPEN.lock().unwrap();
    let Some(at) = open.iter().position(|one| one.is(owner, path, stamp)) else {
        return true;
    };
    if open[at].read() {
        open[at].used = Instant::now();
    }
    let done = open[at].used.elapsed() >= KEEP;
    if done {
        open.swap_remove(at);
    }
    done
}

/// The file, when it is still open and still what is at its path. None asks the
/// caller to open it, which also finds the right error. A storage that does not
/// answer is an error here, so nobody asks it twice.
pub(super) async fn take(owner: Owner, path: &Path, stamp: &str) -> Option<Result<File, Error>> {
    let (volume, handle, size) = {
        let mut open = OPEN.lock().unwrap();
        let at = open
            .iter()
            .position(|one| one.is(owner, path, stamp) && one.volume.current())?;
        open[at].used = Instant::now();
        (
            open[at].volume.clone(),
            open[at].handle.clone(),
            open[at].size,
        )
    };
    let error = match volume.stat(path).await {
        Ok(now) if now.kind == Kind::File && volume.stamp(path, &now) == stamp => {
            let handle = Arc::new(Again {
                kept: handle,
                volume: volume.clone(),
                path: path.to_owned(),
                stamp: stamp.to_owned(),
                read: AtomicBool::new(false),
                anew: OnceCell::new(),
            });
            return Some(Ok(File {
                volume,
                path: path.to_owned(),
                target: path.to_owned(),
                stamp: stamp.to_owned(),
                size,
                reader: Reader::Ranged(Ranged::new(handle, size)),
            }));
        }
        Ok(_) => None,
        Err(error) => Some(error),
    };
    close(&handle);
    error
        .filter(|error| matches!(error, Error::Unreachable(_)))
        .map(Err)
}

#[cfg(test)]
mod tests {
    use std::{io, sync::atomic::AtomicUsize};

    use super::*;
    use crate::library::volume::{Entry, Identity, Opened, Remote, Stat};

    /// Files on a share whose handles or answers can fail.
    #[derive(Default)]
    struct Nas {
        id: Uuid,
        opened: AtomicUsize,
        asked: AtomicUsize,
        /// Handles opened before this one fail.
        lost: Arc<AtomicUsize>,
        silent: AtomicBool,
    }

    struct Numbered(usize, Arc<AtomicUsize>);

    impl Handle for Numbered {
        fn read_at(&self, _: u64, len: usize) -> BoxFuture<'_, Result<Bytes, Error>> {
            Box::pin(async move {
                if self.0 < self.1.load(Ordering::SeqCst) {
                    return Err(Error::Io(io::Error::other("file closed")));
                }
                Ok(vec![self.0 as u8; len].into())
            })
        }
    }

    fn stat() -> Stat {
        Stat {
            kind: Kind::File,
            size: 100,
            modified_ns: 1,
            changed_ns: None,
            created_ns: None,
            arrived_ns: None,
            file_id: Some(1),
            device: None,
        }
    }

    impl Nas {
        async fn answer(&self) -> Result<(), Error> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            if self.silent.load(Ordering::SeqCst) {
                // The SMB client gives up after this.
                tokio::time::sleep(Duration::from_secs(15)).await;
                return Err(Error::Unreachable(io::ErrorKind::TimedOut.into()));
            }
            Ok(())
        }
    }

    impl Remote for Nas {
        fn list<'a>(&'a self, _: &'a Path) -> BoxFuture<'a, Result<Vec<Entry>, Error>> {
            unreachable!()
        }
        fn stat<'a>(&'a self, _: &'a Path) -> BoxFuture<'a, Result<Stat, Error>> {
            Box::pin(async { self.answer().await.map(|()| stat()) })
        }
        fn open<'a>(&'a self, _: &'a Path) -> BoxFuture<'a, Result<Opened, Error>> {
            Box::pin(async {
                self.answer().await?;
                let number = self.opened.fetch_add(1, Ordering::SeqCst);
                let handle = Numbered(number, self.lost.clone());
                Ok((Arc::new(handle) as Arc<dyn Handle>, stat()))
            })
        }
        fn stamp(&self, _: &Path, _: &Stat) -> String {
            "stamp".into()
        }
        fn object_key(&self, _: &Stat) -> Option<String> {
            None
        }
        fn identity(&self) -> BoxFuture<'_, Result<Identity, Error>> {
            unreachable!()
        }
        fn owner(&self) -> Option<Owner> {
            Some((self.id, Purpose::Playback))
        }
    }

    fn nas() -> (Arc<Nas>, Volume) {
        let nas = Arc::new(Nas {
            id: Uuid::now_v7(),
            ..Nas::default()
        });
        (nas.clone(), Volume::Remote(nas))
    }

    /// The number of the handle that answers.
    async fn first(file: &File) -> Result<u8, Error> {
        let Reader::Ranged(reader) = &file.reader else {
            unreachable!()
        };
        reader.handle.read_at(0, 1).await.map(|bytes| bytes[0])
    }

    fn kept(id: Uuid) -> usize {
        let open = OPEN.lock().unwrap();
        open.iter().filter(|one| one.owner.0 == id).count()
    }

    // One test, because the limit counts the files of all of them.
    #[tokio::test(start_paused = true)]
    async fn kept_files_survive_failures_and_close() {
        let path = Path::new("film.mkv");
        let (nas, volume) = nas();
        let file = volume.handy(path, "stamp").await.unwrap();
        assert_eq!(first(&file).await.unwrap(), 0);

        // The handle dies between two requests: opened again, in the same one.
        nas.lost.store(1, Ordering::SeqCst);
        let file = volume.handy(path, "stamp").await.unwrap();
        assert_eq!(first(&file).await.unwrap(), 1);
        assert_eq!(kept(nas.id), 0);
        // The next request keeps a new one.
        let file = volume.handy(path, "stamp").await.unwrap();
        assert_eq!(first(&file).await.unwrap(), 2);
        let file = volume.handy(path, "stamp").await.unwrap();
        assert_eq!(first(&file).await.unwrap(), 2);
        // It dies after bytes were read: an error, and nothing stays.
        nas.lost.store(3, Ordering::SeqCst);
        assert!(matches!(first(&file).await, Err(Error::Io(_))));
        assert_eq!(kept(nas.id), 0);

        // A silent storage is asked once and is not a missing file.
        drop(volume.handy(path, "stamp").await.unwrap());
        nas.silent.store(true, Ordering::SeqCst);
        let (asked, start) = (nas.asked.load(Ordering::SeqCst), Instant::now());
        let error = volume.handy(path, "stamp").await.err();
        assert!(matches!(error, Some(Error::Unreachable(_))));
        assert_eq!(nas.asked.load(Ordering::SeqCst), asked + 1);
        assert_eq!(start.elapsed().as_secs(), 15);
        nas.silent.store(false, Ordering::SeqCst);

        // Closed some time after the last reader, not while one reads.
        let reader = volume.handy(path, "stamp").await.unwrap();
        tokio::time::sleep(KEEP * 4).await;
        assert_eq!(kept(nas.id), 1);
        drop(reader);
        tokio::time::sleep(KEEP * 2 + Duration::from_secs(1)).await;
        assert_eq!(kept(nas.id), 0);

        // The one that was used last and is read stays.
        let reader = volume.handy(path, "stamp").await.unwrap();
        for n in 0..MOST * 2 {
            let name = PathBuf::from(n.to_string());
            volume.handy(&name, "stamp").await.unwrap();
        }
        assert!(OPEN.lock().unwrap().len() <= MOST);
        let open = nas.opened.load(Ordering::SeqCst);
        volume.handy(path, "stamp").await.unwrap();
        assert_eq!(nas.opened.load(Ordering::SeqCst), open);
        drop(reader);
    }
}
