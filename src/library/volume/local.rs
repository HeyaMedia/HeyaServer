//! Local directories, including shares that the operator mounts.
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, hash_map::Entry as Slot},
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result, ensure};
use axum::body::Bytes;
use futures_util::future::BoxFuture;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

use super::{
    Entry, Error, Handle, Identity, Kind, Opened, Remote, Stat,
    mount::{self, Mount},
};
use crate::library::inventory::Recorded;

#[cfg(unix)]
const NS: i64 = 1_000_000_000;

pub(crate) struct Local {
    root: PathBuf,
    link_root: Option<PathBuf>,
    // Use the listing walk and a stable root identity, as network storage does.
    fixture: bool,
    mount: OnceLock<Mount>,
    recorded: Option<Arc<Recorded>>,
}

/// What the native walk found, in walk order.
#[allow(clippy::large_enum_variant)] // Nearly every one is a file.
pub(crate) enum Walked<T> {
    File(T, Linked),
    /// A name that a network mount lists but cannot open.
    Unopenable(PathBuf),
}

/// A file from the native walk. `entry` describes the name and `stat` its target.
pub(crate) struct Linked {
    pub(crate) target: PathBuf,
    pub(crate) entry: Stat,
    pub(crate) stat: Stat,
    /// The name, or a folder above it, has a twin that differs only in case.
    /// The mount reports either of them, so its attributes can move.
    pub(crate) twinned: bool,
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
        arrived_ns: created_ns,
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
            mount: OnceLock::new(),
            recorded: None,
        }
    }

    #[cfg(test)]
    pub(super) fn fixture(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            link_root: None,
            fixture: true,
            mount: OnceLock::new(),
            recorded: None,
        }
    }

    fn mount(&self) -> Mount {
        *self.mount.get_or_init(|| mount::detect(&self.root))
    }

    pub(super) fn network(&self) -> bool {
        self.mount().network
    }

    /// The same root, reading observations against what the last scan saved.
    pub(super) fn recording(&self, recorded: Recorded) -> Self {
        Self {
            root: self.root.clone(),
            link_root: self.link_root.clone(),
            fixture: self.fixture,
            mount: self.mount.clone(),
            recorded: Some(Arc::new(recorded)),
        }
    }

    pub(crate) fn recorded(&self) -> Option<&Recorded> {
        self.recorded.as_deref()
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

    // A network mount's stamp leaves out change time and the device.
    pub(super) fn stamp(&self, path: &Path, stat: &Stat) -> String {
        #[cfg(unix)]
        if self.network() {
            return mount::network_stamp(
                stat.file_id.unwrap_or_default(),
                stat.size,
                stat.modified_ns,
            );
        }
        full_stamp(path, stat)
    }

    /// Whether the file still is the version a saved stamp describes. A network
    /// stamp saved with change time and the device stays valid.
    pub(super) fn matches(&self, target: &Path, stat: &Stat, saved: &str) -> bool {
        let live = self.stamp(target, stat);
        live == saved
            || self.network() && mount::portable_stamp(saved).is_some_and(|saved| saved == live)
    }

    /// Whether this name, or a folder above it, has a twin that differs only in
    /// case. Opening either one serves whichever the mount picked.
    pub(super) async fn twinned(&self, path: &Path) -> Result<bool, Error> {
        if !self.mount().folds {
            return Ok(false);
        }
        let (mut dir, path) = (self.root.clone(), path.to_owned());
        Ok(blocking(move || {
            for name in path.components() {
                if twins(&dir)?.contains(&folded(name.as_os_str())) {
                    return Ok(true);
                }
                dir.push(name);
            }
            Ok(false)
        })
        .await?)
    }

    pub(super) fn object_key(&self, stat: &Stat) -> Option<String> {
        let key = entry_key(stat)?;
        if self.network() {
            return mount::portable_key(&key).or(Some(key));
        }
        Some(key)
    }

    pub(super) async fn identity(&self) -> Result<Identity, Error> {
        let stat = self.stat(Path::new("")).await?;
        if stat.kind != Kind::Directory {
            return Err(Error::Io(io::Error::other(
                "library root is offline or changed",
            )));
        }
        let generation = full_stamp(&self.root, &stat);
        let device = stat.device.unwrap_or_default();
        let stable = match (stat.file_id.filter(|&id| id != 0), stat.created_ns) {
            (Some(id), _) if self.fixture => format!("local:{device}:{id}"),
            // `check_root_identity` saves this without the device.
            (Some(id), Some(birth)) if birth > 0 && self.network() => {
                format!("local-net:{device}:{id}:{birth}")
            }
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
    /// Returns every spelling of the names that have a twin differing only in
    /// case, on a mount that cannot tell them apart.
    pub(crate) fn walk<T>(
        &self,
        cancelled: &CancellationToken,
        visited: &AtomicUsize,
        visible: impl Fn(&OsStr) -> bool,
        mut wanted: impl FnMut(&Path) -> Result<Option<T>>,
        mut observe: impl FnMut(Walked<T>) -> Result<()>,
    ) -> Result<Vec<PathBuf>> {
        let root = &self.root;
        ensure!(
            root.is_dir() && root.canonicalize()? == *root,
            "library root is offline or changed"
        );
        // A mount that ignores case, such as a macOS SMB mount of a server
        // that does not, lists both "Album" and "ALBUM" and opens one folder
        // for both. Take the first spelling; the other would change under us.
        let Mount { network, folds } = self.mount();
        // Names to report before the walk goes on.
        let unopened = RefCell::new(Vec::<PathBuf>::new());
        let report = |observe: &mut dyn FnMut(Walked<T>) -> Result<()>| -> Result<()> {
            for path in unopened.take() {
                observe(Walked::Unopenable(path.strip_prefix(root)?.to_owned()))?;
            }
            Ok(())
        };
        let mut spellings = HashMap::new();
        let mut listings = HashMap::<PathBuf, HashSet<String>>::new();
        let found = RefCell::new(HashSet::<PathBuf>::new());
        let under_twin = |path: &Path| {
            let found = found.borrow();
            !found.is_empty() && path.ancestors().any(|path| found.contains(path))
        };
        for item in WalkDir::new(root)
            .follow_links(false)
            .follow_root_links(false)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| {
                if e.depth() == 0 {
                    return true;
                }
                if !visible(e.file_name()) {
                    return false;
                }
                if folds && let Some(parent) = e.path().parent() {
                    // A listing that fails here fails again in the walk.
                    let twice = listings
                        .entry(parent.to_owned())
                        .or_insert_with(|| twins(parent).unwrap_or_default());
                    if twice.contains(&folded(e.file_name())) {
                        found.borrow_mut().insert(e.path().to_owned());
                    }
                }
                if alias(&mut spellings, e.path(), folds) {
                    return false;
                }
                if network && e.file_type().is_dir() && hollow(e.path()) && listed(e.path()) {
                    unopened.borrow_mut().push(e.path().to_owned());
                    return false;
                }
                true
            })
        {
            ensure!(!cancelled.is_cancelled(), "library scan cancelled");
            report(&mut observe)?;
            let item = match item {
                Err(error) if error.path().is_some_and(under_twin) => continue,
                // A folder that really went away leaves its parent's listing.
                Err(error)
                    if network
                        && error.depth() > 0
                        && error
                            .io_error()
                            .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
                        && error.path().is_some_and(listed) =>
                {
                    let path = error.path().context("incomplete directory walk")?;
                    unopened.borrow_mut().push(path.to_owned());
                    continue;
                }
                item => item.context("incomplete directory walk")?,
            };
            visited.fetch_add(1, Ordering::Relaxed);
            if item.file_type().is_dir() {
                continue;
            }
            let relative = item.path().strip_prefix(root)?;
            let Some(value) = wanted(relative)? else {
                continue;
            };
            let twinned = under_twin(item.path());
            let resolved = item.metadata().map_err(io::Error::from).and_then(|entry| {
                let target = item.path().canonicalize()?;
                let followed = entry.is_symlink().then(|| target.metadata()).transpose()?;
                Ok((entry, target, followed))
            });
            let (entry_meta, target, followed) = match resolved {
                Err(error) if twinned && error.kind() == io::ErrorKind::NotFound => continue,
                Err(error)
                    if network
                        && error.kind() == io::ErrorKind::NotFound
                        && listed(item.path()) =>
                {
                    unopened.borrow_mut().push(item.path().to_owned());
                    continue;
                }
                resolved => resolved.with_context(|| format!("resolve {}", relative.display()))?,
            };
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
            let stat = match followed {
                Some(meta) => stat(&meta)?,
                None => entry,
            };
            observe(Walked::File(
                value,
                Linked {
                    target,
                    entry,
                    stat,
                    twinned,
                },
            ))?;
        }
        report(&mut observe)?;
        found
            .into_inner()
            .into_iter()
            .map(|path| Ok(path.strip_prefix(root)?.to_owned()))
            .collect()
    }
}

// Keep ctime and the device. A changed inode or rewritten file is a new version.
fn full_stamp(path: &Path, stat: &Stat) -> String {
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
fn entry_key(stat: &Stat) -> Option<String> {
    Some(format!(
        "{}:{}:{}",
        stat.device?,
        stat.file_id?,
        stat.created_ns.unwrap_or_default()
    ))
}

#[cfg(not(unix))]
fn entry_key(_: &Stat) -> Option<String> {
    None
}

// Whether the parent still lists this name.
fn listed(path: &Path) -> bool {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    retry(|| fs::read_dir(parent)).is_ok_and(|mut entries| {
        entries.any(|entry| entry.is_ok_and(|entry| entry.file_name() == name))
    })
}

// An SMB mount asks the server for another name when a folder's name ends in a
// dot or a space. The first try reports NotFound and later ones list nothing.
fn hollow(path: &Path) -> bool {
    let name = path.file_name().map_or(&b""[..], OsStr::as_encoded_bytes);
    matches!(name.last(), Some(b'.' | b' '))
        && match fs::read_dir(path) {
            Ok(mut entries) => entries.next().is_none(),
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        }
}

fn folded(name: &OsStr) -> String {
    name.to_string_lossy().to_lowercase()
}

// The folded names that a directory lists more than once.
fn twins(dir: &Path) -> io::Result<HashSet<String>> {
    let (mut seen, mut twice) = (HashSet::new(), HashSet::new());
    for entry in retry(|| fs::read_dir(dir))? {
        let name = folded(&entry?.file_name());
        if !seen.insert(name.clone()) {
            twice.insert(name);
        }
    }
    Ok(twice)
}

// True when this path only differs in case from an earlier one and names the
// same file. Storage that keeps both spellings apart gives them their own inode.
// A mount that folds case opens one file for both, whatever it reports.
fn alias(spellings: &mut HashMap<String, PathBuf>, path: &Path, folds: bool) -> bool {
    match spellings.entry(path.to_string_lossy().to_lowercase()) {
        Slot::Vacant(slot) => {
            slot.insert(path.to_owned());
            false
        }
        Slot::Occupied(slot) => {
            let id = |path: &Path| {
                let stat = stat(&fs::symlink_metadata(path).ok()?).ok()?;
                entry_key(&stat)
            };
            let same = folds || id(path).is_some_and(|this| id(slot.get()) == Some(this));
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
        Local::object_key(self, stat)
    }

    fn identity(&self) -> BoxFuture<'_, Result<Identity, Error>> {
        Box::pin(Local::identity(self))
    }

    fn owner(&self) -> Option<super::kept::Owner> {
        let folder = Sha256::digest(self.root.as_os_str().as_encoded_bytes());
        let id = uuid::Uuid::from_slice(&folder[..16]).ok()?;
        Some((id, super::Purpose::Playback))
    }
}

pub(super) struct Pread(pub(super) Arc<fs::File>);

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
