//! Local directories, including shares that the operator mounts.
use std::{
    collections::{HashMap, hash_map::Entry as Slot},
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result, ensure};
use axum::body::Bytes;
use futures_util::future::BoxFuture;
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

use super::{Entry, Error, Handle, Identity, Kind, Opened, Remote, Stat};

#[cfg(unix)]
const NS: i64 = 1_000_000_000;

pub(crate) struct Local {
    root: PathBuf,
    link_root: Option<PathBuf>,
    // Use the listing walk and a stable root identity, as network storage does.
    fixture: bool,
}

/// A file from the native walk. `entry` describes the name and `stat` its target.
pub(crate) struct Linked {
    pub(crate) target: PathBuf,
    pub(crate) entry: Stat,
    pub(crate) stat: Stat,
}

fn retry<T>(mut read: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    use std::{io::ErrorKind, thread, time::Duration};
    for delay_ms in [25, 100, 250] {
        match read() {
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
            {
                thread::sleep(Duration::from_millis(delay_ms));
            }
            result => return result,
        }
    }
    read()
}

async fn blocking<T: Send + 'static>(
    read: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(read)
        .await
        .map_err(io::Error::other)?
}

fn kind(file_type: fs::FileType) -> Kind {
    if file_type.is_symlink() {
        Kind::Symlink
    } else if file_type.is_dir() {
        Kind::Directory
    } else if file_type.is_file() {
        Kind::File
    } else {
        Kind::Other
    }
}

pub(super) fn stat(meta: &fs::Metadata) -> io::Result<Stat> {
    let modified_ns = match meta.modified()?.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()),
        Err(e) => i64::try_from(e.duration().as_nanos()).map(|ns| -ns),
    }
    .map_err(io::Error::other)?;
    let created_ns = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|t| i64::try_from(t.as_nanos()).ok());
    #[cfg(unix)]
    let (changed_ns, file_id, device) = {
        use std::os::unix::fs::MetadataExt;
        let changed = meta
            .ctime()
            .checked_mul(NS)
            .and_then(|s| s.checked_add(meta.ctime_nsec()));
        (changed, Some(meta.ino()), Some(meta.dev()))
    };
    #[cfg(not(unix))]
    let (changed_ns, file_id, device) = (None, None, None);
    Ok(Stat {
        kind: kind(meta.file_type()),
        size: meta.len(),
        modified_ns,
        changed_ns,
        created_ns,
        file_id,
        device,
    })
}

impl Local {
    pub(super) fn new(root: PathBuf, link_root: Option<PathBuf>) -> Self {
        Self {
            root,
            link_root,
            fixture: false,
        }
    }

    #[cfg(test)]
    pub(super) fn fixture(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            link_root: None,
            fixture: true,
        }
    }

    fn resolve(&self, path: &Path) -> PathBuf {
        if path.as_os_str().is_empty() {
            self.root.clone()
        } else {
            self.root.join(path)
        }
    }

    pub(super) async fn list(&self, dir: &Path) -> Result<Vec<Entry>, Error> {
        let path = self.resolve(dir);
        Ok(blocking(move || {
            retry(|| {
                fs::read_dir(&path)?
                    .map(|entry| -> io::Result<Entry> {
                        let entry = entry?;
                        Ok(Entry {
                            name: entry.file_name(),
                            kind: kind(entry.file_type()?),
                            stat: None,
                        })
                    })
                    .collect::<io::Result<Vec<_>>>()
            })
        })
        .await?)
    }

    pub(super) async fn stat(&self, path: &Path) -> Result<Stat, Error> {
        let path = self.resolve(path);
        Ok(blocking(move || retry(|| stat(&fs::symlink_metadata(&path)?))).await?)
    }

    // Keep ctime and the device. A changed inode or rewritten file is a new version.
    pub(super) fn stamp(&self, path: &Path, stat: &Stat) -> String {
        #[cfg(unix)]
        {
            let _ = path;
            let changed = stat.changed_ns.unwrap_or_default();
            format!(
                "{}:{}:{}:{}:{}:{}",
                stat.device.unwrap_or_default(),
                stat.file_id.unwrap_or_default(),
                changed.div_euclid(NS),
                changed.rem_euclid(NS),
                stat.size,
                stat.modified_ns
            )
        }
        #[cfg(not(unix))]
        format!("{}:{}:{}", path.display(), stat.size, stat.modified_ns)
    }

    #[cfg(unix)]
    pub(super) fn object_key(stat: &Stat) -> Option<String> {
        Some(format!(
            "{}:{}:{}",
            stat.device?,
            stat.file_id?,
            stat.created_ns.unwrap_or_default()
        ))
    }

    #[cfg(not(unix))]
    pub(super) fn object_key(_: &Stat) -> Option<String> {
        None
    }

    pub(super) async fn identity(&self) -> Result<Identity, Error> {
        let stat = self.stat(Path::new("")).await?;
        if stat.kind != Kind::Directory {
            return Err(Error::Io(io::Error::other(
                "library root is offline or changed",
            )));
        }
        let generation = self.stamp(&self.root, &stat);
        let device = stat.device.unwrap_or_default();
        let stable = match (stat.file_id.filter(|&id| id != 0), stat.created_ns) {
            (Some(id), _) if self.fixture => format!("local:{device}:{id}"),
            (Some(id), Some(birth)) if birth > 0 => format!("local:{device}:{id}:{birth}"),
            // Without a birth time a replaced directory looks like a changed one.
            _ => format!("local:{device}:strict:{generation}"),
        };
        Ok(Identity { stable, generation })
    }

    pub(super) async fn open(&self, path: &Path) -> Result<(fs::File, PathBuf, Stat), Error> {
        let target = tokio::fs::canonicalize(self.resolve(path)).await?;
        if !(target.starts_with(&self.root)
            || self
                .link_root
                .as_ref()
                .is_some_and(|p| target.starts_with(p)))
        {
            return Err(Error::Outside);
        }
        let opened = target.clone();
        let (file, stat) = blocking(move || {
            let file = fs::File::open(&opened)?;
            let stat = stat(&file.metadata()?)?;
            Ok((file, stat))
        })
        .await?;
        Ok((file, target, stat))
    }

    /// Walk the tree in name order without following directory links. Only
    /// names `wanted` selects are resolved. Links may point into the link root.
    pub(crate) fn walk<T>(
        &self,
        cancelled: &CancellationToken,
        visited: &AtomicUsize,
        visible: impl Fn(&OsStr) -> bool,
        mut wanted: impl FnMut(&Path) -> Result<Option<T>>,
        mut observe: impl FnMut(T, Linked) -> Result<()>,
    ) -> Result<()> {
        let root = &self.root;
        ensure!(
            root.is_dir() && root.canonicalize()? == *root,
            "library root is offline or changed"
        );
        // A mount that ignores case, such as a macOS SMB mount of a server
        // that does not, lists both "Album" and "ALBUM" and opens one folder
        // for both. Take the first spelling; the other would change under us.
        let mut spellings = HashMap::new();
        for item in WalkDir::new(root)
            .follow_links(false)
            .follow_root_links(false)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| {
                e.depth() == 0 || visible(e.file_name()) && !alias(&mut spellings, e.path())
            })
        {
            ensure!(!cancelled.is_cancelled(), "library scan cancelled");
            let item = item.context("incomplete directory walk")?;
            visited.fetch_add(1, Ordering::Relaxed);
            if item.file_type().is_dir() {
                continue;
            }
            let relative = item.path().strip_prefix(root)?;
            let Some(value) = wanted(relative)? else {
                continue;
            };
            let entry_meta = item.metadata()?;
            let target = item
                .path()
                .canonicalize()
                .with_context(|| format!("resolve {}", relative.display()))?;
            ensure!(
                target.starts_with(root)
                    || self
                        .link_root
                        .as_ref()
                        .is_some_and(|p| target.starts_with(p)),
                "{} points outside the allowed roots",
                relative.display()
            );
            let entry = stat(&entry_meta)?;
            let stat = if entry_meta.is_symlink() {
                stat(&target.metadata()?)?
            } else {
                entry
            };
            observe(
                value,
                Linked {
                    target,
                    entry,
                    stat,
                },
            )?;
        }
        Ok(())
    }
}

// True when this path only differs in case from an earlier one and names the
// same file. Storage that keeps both spellings apart gives them their own inode.
fn alias(spellings: &mut HashMap<String, PathBuf>, path: &Path) -> bool {
    match spellings.entry(path.to_string_lossy().to_lowercase()) {
        Slot::Vacant(slot) => {
            slot.insert(path.to_owned());
            false
        }
        Slot::Occupied(slot) => {
            let id = |path: &Path| {
                let stat = stat(&fs::symlink_metadata(path).ok()?).ok()?;
                Local::object_key(&stat)
            };
            let same = id(path).is_some_and(|this| id(slot.get()) == Some(this));
            if same {
                tracing::debug!(path = %path.display(), "skipped a second spelling of a name");
            }
            same
        }
    }
}

// Read local files the way a network share is read. Tests use this path.
impl Remote for Local {
    fn list<'a>(&'a self, dir: &'a Path) -> BoxFuture<'a, Result<Vec<Entry>, Error>> {
        Box::pin(Local::list(self, dir))
    }

    fn stat<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Stat, Error>> {
        Box::pin(Local::stat(self, path))
    }

    fn open<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Opened, Error>> {
        Box::pin(async move {
            let (file, _, stat) = Local::open(self, path).await?;
            Ok((Arc::new(Pread(Arc::new(file))) as Arc<dyn Handle>, stat))
        })
    }

    fn stamp(&self, path: &Path, stat: &Stat) -> String {
        Local::stamp(self, path, stat)
    }

    fn object_key(&self, stat: &Stat) -> Option<String> {
        Local::object_key(stat)
    }

    fn identity(&self) -> BoxFuture<'_, Result<Identity, Error>> {
        Box::pin(Local::identity(self))
    }
}

struct Pread(Arc<fs::File>);

impl Handle for Pread {
    fn read_at(&self, offset: u64, len: usize) -> BoxFuture<'_, Result<Bytes, Error>> {
        let file = self.0.clone();
        Box::pin(async move {
            Ok(blocking(move || {
                #[cfg(unix)]
                use std::os::unix::fs::FileExt;
                #[cfg(windows)]
                use std::os::windows::fs::FileExt;
                let mut buf = vec![0; len];
                let mut filled = 0;
                while filled < len {
                    let at = offset + filled as u64;
                    #[cfg(unix)]
                    let read = file.read_at(&mut buf[filled..], at);
                    #[cfg(windows)]
                    let read = file.seek_read(&mut buf[filled..], at);
                    match read {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => return Err(error),
                    }
                }
                buf.truncate(filled);
                Ok(Bytes::from(buf))
            })
            .await?)
        })
    }
}
