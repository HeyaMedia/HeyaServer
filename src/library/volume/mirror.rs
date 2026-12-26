//! A folder of a share that the computer also reaches as a local folder. The
//! local side never makes an identity: only the share does. A file that the
//! disk shows unchanged is the saved version and is read there; everything
//! else is asked at the share, and only it can say that a file is gone.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs, io,
    path::{Component, Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use axum::body::Bytes;
use futures_util::future::BoxFuture;
use tokio::sync::OnceCell;
use uuid::Uuid;

use super::{Entry, Error, Handle, Identity, Kind, Opened, Remote, Stat, local};

/// How long a proof or its failure stands for a reading outside a scan.
const AGAIN: Duration = Duration::from_secs(300);
/// How long the local side may take before the share is read instead. A dead
/// mount answers never.
const LIMIT: Duration = Duration::from_secs(5);
/// A scan waits longer, for disks that sleep or are busy.
const SCAN_LIMIT: Duration = Duration::from_secs(30);
/// Saved files that are compared, and how many of them must be unchanged.
pub(super) const SAMPLE: usize = 20;
const ENOUGH: usize = 3;
/// The disk and the share round a time differently, by some 100 ns.
const ROUNDING_NS: u64 = 1_000;

/// A file as the last scan saved it.
#[derive(Clone, Debug, sqlx::FromRow)]
pub(super) struct Witness {
    pub(super) path: String,
    pub(super) content_stamp: String,
    pub(super) object_key: String,
}

/// Where the saved versions of single files are looked up.
pub(super) trait Book: Send + Sync {
    /// The rows of those of `paths` that are saved.
    fn rows(&self, paths: Vec<String>) -> BoxFuture<'_, Result<Vec<Witness>, Error>>;
}

/// Gets the share ready for its first question.
pub(super) trait Prepare: Send + Sync {
    fn ready(&self) -> BoxFuture<'_, Result<Arc<dyn Remote>, Error>>;
}

/// A share that is not asked anything until something needs it.
pub(super) struct Late {
    /// Good for the text of a file, which needs no question.
    plain: Arc<dyn Remote>,
    prepare: Arc<dyn Prepare>,
    ready: OnceCell<Arc<dyn Remote>>,
}

impl Late {
    pub(super) fn new(plain: Arc<dyn Remote>, prepare: Arc<dyn Prepare>) -> Self {
        Self {
            plain,
            prepare,
            ready: OnceCell::new(),
        }
    }

    async fn ready(&self) -> Result<&Arc<dyn Remote>, Error> {
        self.ready.get_or_try_init(|| self.prepare.ready()).await
    }
}

impl Remote for Late {
    fn list<'a>(&'a self, dir: &'a Path) -> BoxFuture<'a, Result<Vec<Entry>, Error>> {
        Box::pin(async move { self.ready().await?.list(dir).await })
    }

    fn stat<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Stat, Error>> {
        Box::pin(async move { self.ready().await?.stat(path).await })
    }

    fn open<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Opened, Error>> {
        Box::pin(async move { self.ready().await?.open(path).await })
    }

    fn stamp(&self, path: &Path, stat: &Stat) -> String {
        self.plain.stamp(path, stat)
    }

    fn object_key(&self, stat: &Stat) -> Option<String> {
        self.plain.object_key(stat)
    }

    fn identity(&self) -> BoxFuture<'_, Result<Identity, Error>> {
        Box::pin(async move { self.ready().await?.identity().await })
    }

    fn current(&self) -> bool {
        self.plain.current()
    }
}

/// The numbers of the share that a saved row holds.
struct Saved {
    file_id: u64,
    created_ns: i64,
    size: u64,
    modified_ns: i64,
}

impl Saved {
    fn read(row: &Witness) -> Option<Self> {
        let mut key = row.object_key.rsplit(':');
        let created_ns = key.next()?.parse().ok()?;
        let file_id = key.next()?.parse().ok()?;
        let mut stamp = row.content_stamp.rsplit(':');
        let modified_ns = stamp.next()?.parse().ok()?;
        let size = stamp.next()?.parse().ok()?;
        Some(Self {
            file_id,
            created_ns,
            size,
            modified_ns,
        })
    }

    /// The same file: servers put a device word that changes by itself above
    /// the inode, so only the low half is compared.
    fn same_file(&self, inode: Option<u64>) -> bool {
        inode.is_some_and(|inode| inode & 0xffff_ffff == self.file_id & 0xffff_ffff)
    }

    fn unchanged(&self, disk: &Stat) -> bool {
        disk.kind == Kind::File
            && self.same_file(disk.file_id)
            && disk.size == self.size
            && disk.modified_ns.abs_diff(self.modified_ns) <= ROUNDING_NS
    }

    fn stat(&self) -> Stat {
        Stat {
            kind: Kind::File,
            size: self.size,
            modified_ns: self.modified_ns,
            changed_ns: None,
            created_ns: (self.created_ns != 0).then_some(self.created_ns),
            file_id: Some(self.file_id),
            device: None,
        }
    }
}

/// What the share said of this file, where the disk shows it unchanged. The
/// creation time is not compared: a server may keep its own.
fn known(share: &dyn Remote, row: &Witness, disk: &Stat) -> Option<Stat> {
    let saved = Saved::read(row)?;
    if !saved.unchanged(disk) {
        return None;
    }
    let stat = saved.stat();
    // The row must give its own text again, or it is of another kind.
    (share.stamp(Path::new(&row.path), &stat) == row.content_stamp
        && share.object_key(&stat).as_ref() == Some(&row.object_key))
    .then_some(stat)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Folders with a read that has not come back, and how many.
static HUNG: LazyLock<Mutex<HashMap<PathBuf, usize>>> = LazyLock::new(Default::default);

/// Run a read of the local folder, or give up after `limit`. While one hangs
/// no other is started there, so that they cannot use up the blocking threads.
async fn on_disk<T: Send + 'static>(
    folder: &Path,
    limit: Duration,
    read: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    #[derive(PartialEq)]
    enum State {
        Reading,
        Done,
        Left,
    }
    if lock(&HUNG).contains_key(folder) {
        return None;
    }
    let state = Arc::new(Mutex::new(State::Reading));
    let (theirs, at) = (state.clone(), folder.to_owned());
    let task = tokio::task::spawn_blocking(move || {
        let out = read();
        let mut state = lock(&theirs);
        if *state == State::Left {
            let mut hung = lock(&HUNG);
            if let Some(count) = hung.get_mut(&at) {
                *count -= 1;
                if *count == 0 {
                    hung.remove(&at);
                }
            }
        }
        *state = State::Done;
        out
    });
    match tokio::time::timeout(limit, task).await {
        Ok(out) => out.ok(),
        Err(_) => {
            let mut state = lock(&state);
            if *state == State::Reading {
                *state = State::Left;
                *lock(&HUNG).entry(folder.to_owned()).or_default() += 1;
            }
            None
        }
    }
}

/// Whether the local folder is the one that was scanned: the number of saved
/// files found unchanged, or why it is not used. Another folder with the same
/// names has none. Programs that write tags replace files, and each single
/// file is compared again when it is read, so some may differ.
pub(super) fn prove(folder: &Path, saved: &[Witness]) -> Result<u64, String> {
    let (mut same, mut different) = (0, 0);
    for row in saved {
        let disk = match fs::symlink_metadata(folder.join(&row.path)) {
            Ok(meta) => local::stat(&meta).map_err(|_| "A file cannot be read.".to_owned())?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err("The folder cannot be read.".into()),
        };
        let Some(file) = Saved::read(row) else {
            continue;
        };
        if file.unchanged(&disk) {
            same += 1;
        } else if !file.same_file(disk.file_id)
            || disk.modified_ns <= file.modified_ns.saturating_add(ROUNDING_NS as i64)
        {
            // The same file written again in place counts as neither.
            different += 1;
        }
    }
    if same < ENOUGH || same <= different {
        return Err(format!(
            "Of {} saved files {same} are there unchanged and {different} are different.",
            saved.len()
        ));
    }
    Ok(same as u64)
}

/// What the last proof of a folder found.
#[derive(Clone, Debug)]
pub(crate) struct Proof {
    pub(crate) checked: crate::Timestamp,
    /// The saved files found unchanged, or why the share is read.
    pub(crate) result: Result<u64, String>,
    at: Instant,
    folder: PathBuf,
}

static PROOFS: LazyLock<Mutex<HashMap<Uuid, Proof>>> = LazyLock::new(Default::default);

pub(crate) fn last_proof(path_id: Uuid) -> Option<Proof> {
    lock(&PROOFS).get(&path_id).cloned()
}

/// The settings of this folder changed, so the next reading proves it anew.
pub(crate) fn forget(path_id: Uuid) {
    lock(&PROOFS).remove(&path_id);
}

/// The proof of the last minutes, when no new one is due.
pub(super) fn kept(path_id: Uuid, folder: &Path) -> Option<Proof> {
    last_proof(path_id).filter(|proof| proof.folder == folder && proof.at.elapsed() < AGAIN)
}

/// Prove the folder now.
pub(super) async fn check(
    path_id: Uuid,
    folder: &Path,
    saved: Arc<Vec<Witness>>,
    limit: Duration,
) -> Result<u64, String> {
    let at = folder.to_owned();
    let result = on_disk(folder, limit, move || prove(&at, &saved))
        .await
        .unwrap_or_else(|| Err("The folder does not answer.".into()));
    let proof = Proof {
        checked: chrono::Utc::now(),
        result: result.clone(),
        at: Instant::now(),
        folder: folder.to_owned(),
    };
    let before = lock(&PROOFS).insert(path_id, proof);
    // Told when the answer changes, not at each proof.
    if let Err(reason) = &result
        && before.is_none_or(|before| before.result.as_ref() != Err(reason))
    {
        tracing::warn!(path_id = %path_id, %reason, "the local folder is not used");
    }
    result
}

pub(super) fn limit(scanning: bool) -> Duration {
    if scanning { SCAN_LIMIT } else { LIMIT }
}

/// The device and inode of a directory, to see that it is still the same one.
fn key(folder: &Path) -> Option<(u64, u64)> {
    let stat = local::stat(&fs::metadata(folder).ok()?).ok()?;
    (stat.kind == Kind::Directory).then(|| {
        (
            stat.device.unwrap_or_default(),
            stat.file_id.unwrap_or_default(),
        )
    })
}

/// The names that the last scan saved in each folder.
pub(super) type Names = HashMap<PathBuf, HashSet<OsString>>;

pub(super) fn names<'a>(paths: impl IntoIterator<Item = &'a str>) -> Names {
    let mut names = Names::new();
    for path in paths {
        let mut at = Path::new(path);
        while let (Some(parent), Some(name)) = (at.parent(), at.file_name()) {
            if !names
                .entry(parent.to_owned())
                .or_default()
                .insert(name.to_owned())
            {
                break;
            }
            at = parent;
        }
    }
    names
}

/// What a scan keeps: it holds to one side and lists what it knows.
#[derive(Clone)]
pub(super) struct Scan {
    /// The files of the proof, which is made again before the scan settles
    /// what it did not see.
    pub(super) witnesses: Arc<Vec<Witness>>,
    pub(super) names: Arc<Names>,
}

#[derive(Clone)]
pub(super) struct Mirror {
    path_id: Uuid,
    share: Arc<dyn Remote>,
    book: Arc<dyn Book>,
    folder: PathBuf,
    /// The folder as it was proven.
    key: (u64, u64),
    scan: Option<Scan>,
}

impl Mirror {
    pub(super) async fn new(
        path_id: Uuid,
        share: Arc<dyn Remote>,
        book: Arc<dyn Book>,
        folder: PathBuf,
        scan: Option<Scan>,
    ) -> Option<Self> {
        let at = folder.clone();
        let key = on_disk(&folder, limit(scan.is_some()), move || key(&at)).await??;
        Some(Self {
            path_id,
            share,
            book,
            folder,
            key,
            scan,
        })
    }

    async fn unchanged(&self) -> bool {
        let at = self.folder.clone();
        on_disk(&self.folder, limit(self.scan.is_some()), move || key(&at))
            .await
            .flatten()
            == Some(self.key)
    }

    /// Before the share is asked for what the folder could not answer. A scan
    /// whose folder has gone ends here, like one that lost its server, so that
    /// nothing counts as not seen.
    async fn still_there(&self) -> Result<(), Error> {
        if self.scan.is_some() && !self.unchanged().await {
            return Err(gone("the local folder went away"));
        }
        Ok(())
    }

    /// Run a read on the folder. `None` where it has no answer or gave up.
    async fn blocking<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Self) -> Option<T> + Send + 'static,
    ) -> Option<T> {
        let this = self.clone();
        on_disk(&self.folder, limit(self.scan.is_some()), move || {
            read(&this)
        })
        .await
        .flatten()
    }

    fn inside(&self, path: &Path) -> Option<PathBuf> {
        inside(&self.folder, path)
    }

    fn file(&self, path: &Path) -> Option<Stat> {
        let stat = local::stat(&fs::symlink_metadata(self.inside(path)?).ok()?).ok()?;
        (stat.kind == Kind::File).then_some(stat)
    }

    /// The files of a folder that holds exactly the saved names and no folder
    /// or link. Any other folder is listed by the share.
    fn files(&self, dir: &Path) -> Option<Vec<(OsString, Stat)>> {
        let saved = self.scan.as_ref()?.names.get(dir)?;
        let mut files = Vec::with_capacity(saved.len());
        for entry in fs::read_dir(self.inside(dir)?).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let stat = local::stat(&entry.metadata().ok()?).ok()?;
            if stat.kind != Kind::File || !saved.contains(&name) {
                return None;
            }
            files.push((name, stat));
        }
        (files.len() == saved.len()).then_some(files)
    }

    async fn row(&self, path: &Path) -> Result<Option<Witness>, Error> {
        let Some(path) = path.to_str() else {
            return Ok(None);
        };
        Ok(self.book.rows(vec![path.to_owned()]).await?.pop())
    }

    /// The listing without the share, when every file of it is a saved one.
    async fn local_list(&self, dir: &Path) -> Result<Option<Vec<Entry>>, Error> {
        let asked = dir.to_owned();
        let Some(files) = self.blocking(move |this| this.files(&asked)).await else {
            return Ok(None);
        };
        let Some(paths) = files
            .iter()
            .map(|(name, _)| dir.join(name).to_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        let rows: HashMap<String, Witness> = self
            .book
            .rows(paths.clone())
            .await?
            .into_iter()
            .map(|row| (row.path.clone(), row))
            .collect();
        let mut entries = Vec::with_capacity(files.len());
        for ((name, disk), path) in files.into_iter().zip(paths) {
            let Some(stat) = rows
                .get(&path)
                .and_then(|row| known(self.share.as_ref(), row, &disk))
            else {
                return Ok(None);
            };
            entries.push(Entry {
                name,
                kind: Kind::File,
                stat: Some(stat),
            });
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Some(entries))
    }
}

/// A name that stays inside the folder, with no link on the way.
fn inside(folder: &Path, path: &Path) -> Option<PathBuf> {
    let mut at = folder.to_owned();
    for part in path.components() {
        let Component::Normal(part) = part else {
            return None;
        };
        at.push(part);
        if fs::symlink_metadata(&at).ok()?.file_type().is_symlink() {
            return None;
        }
    }
    Some(at)
}

fn gone(why: &'static str) -> Error {
    Error::Unreachable(io::Error::new(io::ErrorKind::NotConnected, why))
}

/// Open a plain file. The kind is looked at first, because opening a pipe
/// would wait for its writer.
fn open_file(at: &Path) -> Option<(fs::File, Stat)> {
    let before = local::stat(&fs::symlink_metadata(at).ok()?).ok()?;
    if before.kind != Kind::File {
        return None;
    }
    let file = fs::File::open(at).ok()?;
    let stat = local::stat(&file.metadata().ok()?).ok()?;
    // The same file as was looked at.
    ((stat.device, stat.file_id) == (before.device, before.file_id)).then_some((file, stat))
}

impl Remote for Mirror {
    fn list<'a>(&'a self, dir: &'a Path) -> BoxFuture<'a, Result<Vec<Entry>, Error>> {
        Box::pin(async move {
            let listed = self.local_list(dir).await?;
            // A folder that went away while it was listed gives half a list.
            self.still_there().await?;
            match listed {
                Some(listed) => Ok(listed),
                None => self.share.list(dir).await,
            }
        })
    }

    fn stat<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Stat, Error>> {
        Box::pin(async move {
            let asked = path.to_owned();
            if let Some(disk) = self.blocking(move |this| this.file(&asked)).await
                && let Some(row) = self.row(path).await?
                && let Some(stat) = known(self.share.as_ref(), &row, &disk)
            {
                return Ok(stat);
            }
            self.still_there().await?;
            self.share.stat(path).await
        })
    }

    fn open<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Opened, Error>> {
        Box::pin(async move {
            let asked = path.to_owned();
            if let Some((file, disk)) = self
                .blocking(move |this| open_file(&this.inside(&asked)?))
                .await
                && let Some(row) = self.row(path).await?
                && let Some(stat) = known(self.share.as_ref(), &row, &disk)
            {
                let handle = Both {
                    local: Arc::new(file),
                    folder: self.folder.clone(),
                    limit: limit(self.scan.is_some()),
                    share: self.share.clone(),
                    path: path.to_owned(),
                    saved: stat,
                    fallback: OnceCell::new(),
                };
                return Ok((Arc::new(handle) as Arc<dyn Handle>, stat));
            }
            self.still_there().await?;
            self.share.open(path).await
        })
    }

    fn stamp(&self, path: &Path, stat: &Stat) -> String {
        self.share.stamp(path, stat)
    }

    fn object_key(&self, stat: &Stat) -> Option<String> {
        self.share.object_key(stat)
    }

    /// A scan asks at its start and before it settles what it did not see, so
    /// the folder is proven again here. The identity itself is the share's.
    fn identity(&self) -> BoxFuture<'_, Result<Identity, Error>> {
        Box::pin(async move {
            if let Some(scan) = &self.scan
                && (check(
                    self.path_id,
                    &self.folder,
                    scan.witnesses.clone(),
                    SCAN_LIMIT,
                )
                .await
                .is_err()
                    || !self.unchanged().await)
            {
                return Err(gone("the local folder is no longer the scanned one"));
            }
            self.share.identity().await
        })
    }

    fn current(&self) -> bool {
        self.share.current()
    }
}

/// An open local file that goes on from the share when the local side fails.
struct Both {
    local: Arc<fs::File>,
    folder: PathBuf,
    limit: Duration,
    share: Arc<dyn Remote>,
    path: PathBuf,
    /// The version that was opened. The share must have the same one.
    saved: Stat,
    fallback: OnceCell<Arc<dyn Handle>>,
}

impl Handle for Both {
    fn read_at(&self, offset: u64, len: usize) -> BoxFuture<'_, Result<Bytes, Error>> {
        Box::pin(async move {
            if self.fallback.get().is_none() {
                let file = self.local.clone();
                let wanted = len.min(self.saved.size.saturating_sub(offset) as usize);
                let read = on_disk(&self.folder, self.limit, move || {
                    read_at(&file, offset, wanted)
                })
                .await;
                if let Some(Ok(bytes)) = read
                    && bytes.len() == wanted
                {
                    return Ok(bytes.into());
                }
            }
            let handle = self
                .fallback
                .get_or_try_init(|| async {
                    tracing::warn!(path = %self.path.display(), "reading on from the share");
                    let (handle, stat) = self.share.open(&self.path).await?;
                    let low = |id: Option<u64>| id.map(|id| id & 0xffff_ffff);
                    if (stat.size, stat.modified_ns, low(stat.file_id))
                        != (
                            self.saved.size,
                            self.saved.modified_ns,
                            low(self.saved.file_id),
                        )
                    {
                        return Err(Error::Changed);
                    }
                    Ok(handle)
                })
                .await?;
            handle.read_at(offset, len).await
        })
    }

    fn near(&self) -> BoxFuture<'_, Option<PathBuf>> {
        Box::pin(async move {
            if self.fallback.get().is_some() {
                return None;
            }
            let (file, folder) = (self.local.clone(), self.folder.clone());
            let path = self.path.clone();
            on_disk(&self.folder, self.limit, move || {
                let at = inside(&folder, &path).filter(|at| at.is_absolute())?;
                let (_, now) = open_file(&at)?;
                let opened = local::stat(&file.metadata().ok()?).ok()?;
                let version = |s: &Stat| (s.device, s.file_id, s.size, s.modified_ns);
                (version(&now) == version(&opened)).then_some(at)
            })
            .await
            .flatten()
        })
    }
}

#[cfg(unix)]
fn read_at(file: &fs::File, mut offset: u64, len: usize) -> io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mut bytes = vec![0; len];
    let mut filled = 0;
    while filled < len {
        match file.read_at(&mut bytes[filled..], offset) {
            Ok(0) => break,
            Ok(read) => {
                filled += read;
                offset += read as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    bytes.truncate(filled);
    Ok(bytes)
}

#[cfg(not(unix))]
fn read_at(file: &fs::File, offset: u64, len: usize) -> io::Result<Vec<u8>> {
    use std::os::windows::fs::FileExt;
    let mut bytes = vec![0; len];
    let read = file.seek_read(&mut bytes, offset)?;
    bytes.truncate(read);
    Ok(bytes)
}

#[cfg(test)]
#[path = "mirror_tests.rs"]
mod tests;
