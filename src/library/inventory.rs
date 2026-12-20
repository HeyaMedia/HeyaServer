#[cfg(target_os = "macos")]
mod bulk;

use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::sync_channel,
    },
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use walkdir::{DirEntry, WalkDir};

use super::{Kind, Library, smb};

#[derive(Debug, PartialEq, Eq)]
pub struct File {
    pub path: String,
    pub class: &'static str,
    pub asset: Option<&'static str>,
    pub size_bytes: i64,
    pub modified_ns: i64,
    pub stamp: String,
    pub object_key: Option<String>,
}

fn visit(entry: &DirEntry) -> bool {
    entry.depth() == 0 || visible(entry.file_name())
}

fn visible(name: &OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_lowercase();
    if name.starts_with('.') && name != ".plexmatch" {
        return false;
    }
    !matches!(
        name.as_str(),
        "@eadir" | "#recycle" | "lost+found" | "$recycle.bin" | "system volume information"
    )
}

fn extra(path: &Path) -> Option<&'static str> {
    for parent in path.ancestors().skip(1).filter_map(Path::file_name) {
        let key = parent
            .to_string_lossy()
            .to_ascii_lowercase()
            .replace([' ', '-', '_'], "");
        let asset = match key.as_str() {
            "behindthescenes" => "behindthescenes",
            "deletedscenes" => "deleted",
            "ed" | "eds" | "ending" | "endings" | "nced" | "nceds" => "ending",
            "op" | "ops" | "opening" | "openings" | "ncop" | "ncops" => "opening",
            "pv" | "pvs" | "trailer" | "trailers" => "trailer",
            "featurette" | "featurettes" => "featurette",
            "interview" | "interviews" => "interview",
            "sample" | "samples" => "sample",
            "short" | "shorts" => "short",
            "scene" | "scenes" => "scene",
            "extras" | "other" => "other",
            _ => continue,
        };
        return Some(asset);
    }
    let stem = path.file_stem()?.to_str()?.to_ascii_lowercase();
    if stem == "sample" {
        return Some("sample");
    }
    [
        "trailer",
        "deleted",
        "featurette",
        "sample",
        "behindthescenes",
        "interview",
        "other",
        "short",
        "scene",
    ]
    .into_iter()
    .find(|suffix| stem.ends_with(&format!("-{suffix}")))
}

fn artwork(stem: &str) -> Option<&'static str> {
    Some(match stem {
        "poster" | "folder" | "cover" | "primary" => "poster",
        "banner" => "banner",
        "clearart" | "art" => "art",
        "cdart" | "disc" | "discart" => "disc",
        "clearlogo" | "logo" => "logo",
        "landscape" | "thumb" => "thumb",
        _ if stem.starts_with("season") && stem.ends_with("-poster") => "season_poster",
        _ if stem.ends_with("-thumb") => "thumb",
        _ if stem.ends_with("-poster") || stem.ends_with("-cover") => "poster",
        _ if stem.ends_with("-fanart") || stem.ends_with("-backdrop") => "backdrop",
        _ if stem.ends_with("-logo") => "logo",
        _ if matches!(
            stem.trim_end_matches(|c: char| c.is_ascii_digit())
                .trim_end_matches(['-', '_']),
            "backdrop" | "fanart"
        ) =>
        {
            "backdrop"
        }
        _ => return None,
    })
}

pub(super) fn audio_extension(ext: &str) -> bool {
    matches!(
        ext,
        "flac"
            | "mp3"
            | "m4a"
            | "m4b"
            | "aac"
            | "ogg"
            | "oga"
            | "wav"
            | "opus"
            | "wma"
            | "alac"
            | "aiff"
            | "aif"
    )
}

fn classify(kind: Kind, path: &Path) -> Option<(&'static str, Option<&'static str>)> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    if name == ".plexmatch" {
        return Some(("plexmatch", None));
    }
    let (stem, ext) = name.rsplit_once('.')?;
    let video = matches!(kind, Kind::Movies | Kind::Tv | Kind::Anime);
    if video
        && path
            .ancestors()
            .skip(1)
            .filter_map(Path::file_name)
            .any(|name| {
                name.to_str()
                    .is_some_and(|s| s.to_ascii_lowercase().ends_with(".trickplay"))
            })
    {
        return matches!(
            ext,
            "jpg" | "jpeg" | "png" | "webp" | "bif" | "vtt" | "json"
        )
        .then_some(("index", Some("trickplay")));
    }
    match ext {
        "bif" | "tpi" | "mta" if video => Some(("index", Some("trickplay"))),
        "vtt" | "json"
            if video
                && [
                    "-trickplay",
                    ".trickplay",
                    "-thumbnails",
                    ".thumbnails",
                    "-sprites",
                ]
                .iter()
                .any(|suffix| stem.ends_with(suffix)) =>
        {
            Some(("index", Some("trickplay")))
        }
        "nfo" if !stem.is_empty() => Some(("nfo", None)),
        "jpg" | "jpeg" | "png" | "webp" | "gif" => {
            Some(("artwork", Some(artwork(stem).unwrap_or("adjacent"))))
        }
        "srt" | "vtt" | "ssa" | "ass" | "sub" | "idx" | "sup" | "smi" | "ttml" if video => {
            Some(("subtitle", None))
        }
        "lrc" if kind == Kind::Music => Some(("lyrics", None)),
        "mkv" | "mp4" | "avi" | "mov" | "m4v" | "wmv" | "webm" | "ts" | "m2ts" | "mpg" | "mpeg"
            if video =>
        {
            Some(match extra(path) {
                Some(asset) => ("extra", Some(asset)),
                None => ("primary", None),
            })
        }
        ext if audio_extension(ext) && matches!(kind, Kind::Music | Kind::Audiobooks) => {
            Some(("primary", None))
        }
        "epub" | "pdf" | "mobi" | "azw3" | "cbz" | "cbr" | "cb7" | "cbt" | "fb2" | "txt"
            if kind == Kind::Books =>
        {
            Some(("primary", None))
        }
        _ => None,
    }
}

// This stamp identifies the observed version of the target, independent of its library ID.
fn stamp(path: &Path, meta: &fs::Metadata, modified_ns: i64) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        format!(
            "{}:{}:{}:{}:{}:{}",
            meta.dev(),
            meta.ino(),
            meta.ctime(),
            meta.ctime_nsec(),
            meta.len(),
            modified_ns
        )
    }
    #[cfg(not(unix))]
    format!("{}:{}:{}", path.display(), meta.len(), modified_ns)
}

#[cfg(unix)]
fn birth_ns(meta: &fs::Metadata) -> Option<u128> {
    meta.created()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|t| t.as_nanos())
}

#[cfg(unix)]
fn creation_stamp(device: u64, inode: u64, birth: u128, size: u64, modified_ns: i64) -> String {
    format!("{device}:{inode}:born:{birth}:{size}:{modified_ns}")
}

// Permission maintenance on a NAS can rewrite ctime across an entire tree.
// Prefer a stable creation time on SMB. Keep local and legacy stamps strict.
fn smb_stamp(path: &Path, meta: &fs::Metadata, modified_ns: i64) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Some(birth) = birth_ns(meta)
            && birth != 0
            && meta.ino() != 0
        {
            return creation_stamp(meta.dev(), meta.ino(), birth, meta.len(), modified_ns);
        }
    }
    stamp(path, meta, modified_ns)
}

fn current_smb_stamp(path: &Path, meta: &fs::Metadata, ns: i64, expected: &str) -> String {
    if expected.split(':').nth(2) == Some("born") {
        smb_stamp(path, meta, ns)
    } else {
        stamp(path, meta, ns)
    }
}

// Use the directory entry, not its target. Several files can link to one clip.
#[cfg(unix)]
fn object_key(meta: &fs::Metadata, mounted: Option<&smb::Mounted>) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let birth = birth_ns(meta).unwrap_or_default();
    let ino = meta.ino();
    if mounted.is_some() {
        // The client can assign a different device number after a remount.
        return (ino != 0).then(|| format!("smb:{ino}:{birth}"));
    }
    Some(format!("{}:{ino}:{birth}", meta.dev()))
}

#[cfg(not(unix))]
fn object_key(_: &fs::Metadata, _: Option<&smb::Mounted>) -> Option<String> {
    None
}

pub fn same_file(path: &Path, meta: &fs::Metadata, expected: &str) -> bool {
    let Ok(ns) = modified_ns(meta) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    if let Some((_, file_stamp)) = smb::stamp_parts(expected) {
        file_stamp == current_smb_stamp(path, meta, ns, file_stamp)
            && smb::file_on_mount(path, expected)
    } else {
        expected == stamp(path, meta, ns)
    }
}

fn modified_ns(meta: &fs::Metadata) -> Result<i64> {
    Ok(match meta.modified()?.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos())?,
        Err(e) => -i64::try_from(e.duration().as_nanos())?,
    })
}

fn observe_file(
    path: String,
    target: &Path,
    (class, asset): (&'static str, Option<&'static str>),
    entry_meta: &fs::Metadata,
    meta: &fs::Metadata,
    mount: Option<&smb::Mounted>,
) -> Result<File> {
    ensure!(meta.is_file(), "{path} is not a regular file");
    let modified_ns = modified_ns(meta)?;
    let stamp = if let Some(mount) = mount {
        mount.stamp_prefix.clone() + &smb_stamp(target, meta, modified_ns)
    } else {
        stamp(target, meta, modified_ns)
    };
    Ok(File {
        path,
        object_key: object_key(entry_meta, mount),
        stamp,
        class,
        asset,
        size_bytes: meta.len().try_into()?,
        modified_ns,
    })
}

fn relative_path(relative: &Path) -> Result<String> {
    Ok(relative
        .to_str()
        .context("library path is not UTF-8")?
        .replace(std::path::MAIN_SEPARATOR, "/"))
}

fn walk_local(
    library: &Library,
    cancelled: &CancellationToken,
    visited: &AtomicUsize,
    mut observe: impl FnMut(File) -> Result<()>,
) -> Result<()> {
    let root = Path::new(&library.root_path);
    ensure!(
        root.is_dir() && root.canonicalize()? == root,
        "library root is offline or changed"
    );
    for entry in WalkDir::new(root)
        .follow_links(false)
        .follow_root_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(visit)
    {
        ensure!(!cancelled.is_cancelled(), "library scan cancelled");
        let entry = entry.context("incomplete directory walk")?;
        visited.fetch_add(1, Ordering::Relaxed);
        if entry.file_type().is_dir() {
            continue;
        }
        let relative = entry.path().strip_prefix(root)?;
        let Some(class) = classify(library.kind, relative) else {
            continue;
        };
        let path = relative_path(relative)?;
        let entry_meta = entry.metadata()?;
        let target = entry
            .path()
            .canonicalize()
            .with_context(|| format!("resolve {path}"))?;
        ensure!(
            target.starts_with(root)
                || library
                    .link_root
                    .as_ref()
                    .is_some_and(|p| target.starts_with(p)),
            "{path} points outside the allowed roots"
        );
        let resolved_meta;
        let meta = if entry_meta.is_symlink() {
            resolved_meta = target.metadata()?;
            &resolved_meta
        } else {
            &entry_meta
        };
        observe(observe_file(path, &target, class, &entry_meta, meta, None)?)?;
    }
    Ok(())
}

enum Observation {
    File(File),
    Skipped(String, SkipReason),
    Directory(DirectoryProof),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub(super) enum SkipReason {
    MissingName,
    CaseCollision,
}

struct SmbEntry {
    name: OsString,
    entry: fs::DirEntry,
    ambiguous: bool,
    #[cfg(target_os = "macos")]
    bulk: Option<bulk::Attributes>,
}

fn name_groups<'a>(names: impl Iterator<Item = &'a OsStr>) -> HashMap<String, bool> {
    let mut groups = HashMap::new();
    for name in names {
        groups
            .entry(smb::case_key(name))
            .and_modify(|duplicate| *duplicate = true)
            .or_insert(false);
    }
    groups
}

fn entries(path: &Path) -> Result<Vec<SmbEntry>> {
    let mut entries = smb::retry_io(|| {
        fs::read_dir(path).and_then(|entries| {
            entries
                .filter_map(|entry| match entry {
                    Ok(entry) => {
                        let name = entry.file_name();
                        visible(&name).then_some(Ok(SmbEntry {
                            name,
                            entry,
                            ambiguous: false,
                            #[cfg(target_os = "macos")]
                            bulk: None,
                        }))
                    }
                    Err(error) => Some(Err(error)),
                })
                .collect::<std::io::Result<Vec<_>>>()
        })
    })
    .with_context(|| format!("incomplete directory walk at {}", path.display()))?;
    let groups = name_groups(entries.iter().map(|entry| entry.name.as_os_str()));
    for entry in &mut entries {
        entry.ambiguous = groups[&smb::case_key(&entry.name)];
    }
    entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

// SMB can list a name which the mounted client cannot look up, for example
// after Unicode normalization. Never infer that from a transient failure or
// turn a disappearing file or disconnected share into a successful scan.
fn inspect_entry<T>(
    path: &Path,
    mut read: impl FnMut() -> std::io::Result<T>,
) -> Result<Option<T>> {
    use std::io::ErrorKind::NotFound;
    match smb::retry_io(&mut read) {
        Ok(value) => return Ok(Some(value)),
        Err(error) if error.kind() == NotFound => {
            let parent = path.parent().context("missing SMB parent")?;
            if !entries(parent)?
                .iter()
                .any(|entry| !entry.ambiguous && Some(entry.name.as_os_str()) == path.file_name())
            {
                return Err(error.into());
            }
        }
        Err(error) => return Err(error.into()),
    }
    match smb::retry_io(read) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

struct SmbWalk<'a> {
    root: &'a Path,
    kind: Kind,
    mount: &'a smb::Mounted,
    cancelled: &'a CancellationToken,
    visited: &'a AtomicUsize,
    prove_directories: bool,
}

// The blocking walk runs outside Tokio. Retry temporary outages before
// throwing away a batch of directory entries.
fn read_with_backoff<T>(
    cancelled: &CancellationToken,
    mut operation: impl FnMut() -> Result<T>,
) -> Result<T> {
    for delay in [1, 2, 4, 8, 15] {
        match operation() {
            Err(error) if smb::reconnecting(&error) => {
                for _ in 0..delay * 10 {
                    ensure!(!cancelled.is_cancelled(), "library scan cancelled");
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            result => return result,
        }
    }
    operation()
}

impl SmbWalk<'_> {
    fn read<T>(&self, operation: impl FnMut() -> Result<T>) -> Result<T> {
        read_with_backoff(self.cancelled, operation)
    }

    fn branch(
        &self,
        first: &SmbEntry,
        mut observe: impl FnMut(Observation) -> Result<()>,
    ) -> Result<()> {
        let mut stack = Vec::new();
        let mut first = Some(first);
        loop {
            ensure!(!self.cancelled.is_cancelled(), "library scan cancelled");
            let next;
            let top = first.is_some();
            let SmbEntry {
                entry,
                ambiguous,
                #[cfg(target_os = "macos")]
                bulk,
                ..
            } = if let Some(first) = first.take() {
                first
            } else if let Some(children) = stack.last_mut() {
                next = Iterator::next(children);
                let Some(ref entry) = next else {
                    stack.pop();
                    continue;
                };
                entry
            } else {
                break;
            };
            self.visited.fetch_add(1, Ordering::Relaxed);
            let path = entry.path();
            let relative = path.strip_prefix(self.root)?;
            if *ambiguous {
                observe(Observation::Skipped(
                    relative_path(relative)?,
                    SkipReason::CaseCollision,
                ))?;
                continue;
            }
            let class = classify(self.kind, relative);
            #[cfg(target_os = "macos")]
            if let (Some(attributes), Some(class)) = (*bulk, class) {
                observe(Observation::File(attributes.observe(
                    relative_path(relative)?,
                    class,
                    self.mount,
                )))?;
                continue;
            }
            let Some(result) = self
                .read(|| {
                    inspect_entry(&path, || {
                        if top && self.prove_directories {
                            // A saved root listing may still carry an old type
                            // for a name replaced during this bootstrap.
                            return fs::symlink_metadata(&path).map(Some);
                        }
                        let file_type = entry.file_type()?;
                        if file_type.is_symlink() || (!file_type.is_dir() && class.is_none()) {
                            return Ok(None);
                        }
                        entry.metadata().map(Some)
                    })
                })
                .with_context(|| format!("inspect SMB path {}", relative.display()))?
            else {
                observe(Observation::Skipped(
                    relative_path(relative)?,
                    SkipReason::MissingName,
                ))?;
                continue;
            };
            let Some(meta) = result else { continue };
            if meta.is_symlink() {
                continue;
            }
            if meta.is_dir() {
                ensure!(
                    self.mount.contains(&path, &meta)
                        && self
                            .read(|| Ok(smb::retry_io(|| path.canonicalize())?))
                            .with_context(|| format!("resolve SMB path {}", relative.display()))?
                            == path,
                    "SMB directory leaves the mounted library"
                );
                if self.prove_directories {
                    observe(Observation::Directory(DirectoryProof {
                        path: relative_path(relative)?,
                        generation: stamp(&path, &meta, modified_ns(&meta)?),
                    }))?;
                }
                let children = self.read(|| entries(&path))?;
                #[cfg(target_os = "macos")]
                let children = {
                    let mut children = children;
                    if children.len() >= 4 {
                        // Only cache children of this pass. Top-level entries are
                        // shared with the verification walk and must stay fresh.
                        bulk::fill(&path, &mut children, self.mount);
                    }
                    children
                };
                stack.push(children.into_iter());
            } else if let Some(class) = class {
                ensure!(
                    self.mount.contains(&path, &meta),
                    "SMB file leaves the mounted library"
                );
                observe(Observation::File(observe_file(
                    relative_path(relative)?,
                    &path,
                    class,
                    &meta,
                    &meta,
                    Some(self.mount),
                )?))?;
            }
        }
        Ok(())
    }

    fn walk(&self, mut observe: impl FnMut(Observation) -> Result<()>) -> Result<()> {
        self.walk_entries(&self.read(|| entries(self.root))?, &mut observe)
    }

    fn walk_entries(
        &self,
        entries: &[SmbEntry],
        mut observe: impl FnMut(Observation) -> Result<()>,
    ) -> Result<()> {
        const WORKERS: usize = 4;
        const BUFFER: usize = 64;
        let width = WORKERS.min(entries.len());
        std::thread::scope(|scope| {
            let mut receivers = Vec::with_capacity(width);
            for slot in 0..width {
                let (send, receive) = sync_channel(BUFFER);
                receivers.push(receive);
                scope.spawn(move || {
                    for entry in entries.iter().skip(slot).step_by(width) {
                        let end = self
                            .branch(entry, |item| {
                                send.send(Ok(Some(item))).context("scan stopped")
                            })
                            .map(|()| None);
                        let failed = end.is_err();
                        if send.send(end).is_err() || failed {
                            break;
                        }
                    }
                });
            }
            // Merge in sorted traversal order. Drop all receivers on error so senders can exit.
            for n in 0..entries.len() {
                while let Some(item) = receivers[n % width]
                    .recv()
                    .context("SMB directory walk stopped")??
                {
                    observe(item)?;
                }
            }
            Ok(())
        })
    }
}

fn walk(
    library: &Library,
    cancelled: &CancellationToken,
    visited: &AtomicUsize,
    mut observe: impl FnMut(Observation) -> Result<()>,
) -> Result<()> {
    let Some(url) = &library.smb_url else {
        return walk_local(library, cancelled, visited, |file| {
            observe(Observation::File(file))
        });
    };
    let root = Path::new(&library.root_path);
    let mount = smb::scan_mount(url, root)?;
    SmbWalk {
        root,
        kind: library.kind,
        mount: &mount,
        cancelled,
        visited,
        prove_directories: false,
    }
    .walk(observe)?;
    ensure!(
        smb::scan_mount(url, root)? == mount,
        "library changed during scan"
    );
    Ok(())
}

#[derive(Default)]
pub(super) struct Snapshot {
    pub(super) files: Vec<File>,
    pub(super) skipped: HashMap<String, SkipReason>,
    directories: Vec<DirectoryProof>,
}

impl Snapshot {
    fn observe(&mut self, item: Observation) -> Result<()> {
        match item {
            Observation::File(file) => self.files.push(file),
            Observation::Skipped(path, reason) => {
                self.skipped.insert(path, reason);
            }
            Observation::Directory(proof) => self.directories.push(proof),
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum BootstrapMount {
    Smb,
    #[cfg(test)]
    Fixture,
}

impl BootstrapMount {
    fn open(self, library: &Library, path: &Path) -> Result<smb::Mounted> {
        match self {
            Self::Smb => {
                let url = library
                    .smb_url
                    .as_deref()
                    .context("batched initial inventory requires an SMB library")?;
                smb::scan_mount(url, path)
            }
            #[cfg(test)]
            Self::Fixture => Ok(smb::Mounted::fixture(path)),
        }
    }

    fn identity(self, mount: &smb::Mounted, meta: &fs::Metadata, generation: &str) -> String {
        #[cfg(test)]
        if matches!(self, Self::Fixture)
            && let Some(key) = object_key(meta, Some(mount))
        {
            // Model a server with stable directory identifiers even when the
            // test's temporary filesystem does not expose a creation time.
            return format!("{}{}:{key}", mount.stamp_prefix, mount.device);
        }
        root_identity(mount, meta, generation)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct DirectoryProof {
    path: String,
    generation: String,
}

pub(super) struct BranchProof {
    // None represents a case collision or a listed name that cannot be looked up.
    stamp: Option<String>,
    ambiguous: bool,
    directories: Vec<DirectoryProof>,
}

pub(super) struct ObservedBranch {
    pub(super) snapshot: Snapshot,
    pub(super) fingerprint: String,
    pub(super) proof: BranchProof,
}

pub(super) struct BootstrapRoot {
    library: Library,
    source: BootstrapMount,
    mount: smb::Mounted,
    entries: Vec<SmbEntry>,
    root_stamp: String,
    pub(super) identity: String,
    pub(super) manifest: String,
}

impl BootstrapRoot {
    pub(super) async fn open(library: &Library) -> Result<Self> {
        Self::open_from(library.clone(), BootstrapMount::Smb).await
    }

    #[cfg(test)]
    pub(super) async fn fixture(library: &Library) -> Result<Self> {
        Self::open_from(library.clone(), BootstrapMount::Fixture).await
    }

    async fn open_from(library: Library, source: BootstrapMount) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            let path = Path::new(&library.root_path);
            let mount = source.open(&library, path)?;
            let meta = directory_metadata(path)?;
            ensure!(
                mount.contains(path, &meta),
                "library root leaves the mounted share"
            );
            let root_stamp = stamp(path, &meta, modified_ns(&meta)?);
            let identity = source.identity(&mount, &meta, &root_stamp);
            let entries = entries(path)?;
            let manifest = root_manifest(&root_stamp, &mount, &entries);
            let root = Self {
                library,
                source,
                mount,
                entries,
                root_stamp,
                identity,
                manifest,
            };
            root.check_generation()?;
            Ok(root)
        })
        .await?
    }

    pub(super) async fn refresh(&self) -> Result<Self> {
        let current = Self::open_from(self.library.clone(), self.source).await?;
        ensure!(current.identity == self.identity, "{ROOT_CHANGED}");
        Ok(current)
    }

    pub(super) fn names(&self) -> Result<Vec<String>> {
        self.entries
            .iter()
            .map(|e| {
                e.name
                    .to_str()
                    .context("SMB bootstrap entry name is not UTF-8")
                    .map(str::to_owned)
            })
            .collect()
    }

    fn check_identity(&self) -> Result<fs::Metadata> {
        let path = Path::new(&self.library.root_path);
        let mount = self.source.open(&self.library, path)?;
        let meta = directory_metadata(path)?;
        let generation = stamp(path, &meta, modified_ns(&meta)?);
        ensure!(
            mount == self.mount
                && mount.contains(path, &meta)
                && self.source.identity(&mount, &meta, &generation) == self.identity,
            "{ROOT_CHANGED}"
        );
        Ok(meta)
    }

    fn check_generation(&self) -> Result<()> {
        let path = Path::new(&self.library.root_path);
        let meta = self.check_identity()?;
        ensure!(
            stamp(path, &meta, modified_ns(&meta)?) == self.root_stamp,
            "{BOOTSTRAP_CHANGED}"
        );
        Ok(())
    }

    pub(super) async fn check_mount(self: Arc<Self>) -> Result<()> {
        tokio::task::spawn_blocking(move || self.check_identity().map(drop)).await?
    }

    pub(super) async fn guard_generation(self: Arc<Self>) -> Result<()> {
        tokio::task::spawn_blocking(move || self.check_generation()).await?
    }

    pub(super) async fn finish(self: Arc<Self>) -> Result<()> {
        tokio::task::spawn_blocking(move || {
            self.check_generation()?;
            let current = entries(Path::new(&self.library.root_path))?;
            ensure!(
                root_manifest(&self.root_stamp, &self.mount, &current) == self.manifest,
                "{BOOTSTRAP_CHANGED}"
            );
            self.check_generation()
        })
        .await?
    }

    fn top_stamp(&self, entry: &SmbEntry) -> Result<Option<String>> {
        if entry.ambiguous {
            return Ok(None);
        }
        let path = entry.entry.path();
        inspect_entry(&path, || fs::symlink_metadata(&path))?
            .map(|meta| {
                ensure!(
                    self.mount.contains(&path, &meta),
                    "SMB entry leaves the mounted library"
                );
                Ok(stamp(&path, &meta, modified_ns(&meta)?))
            })
            .transpose()
    }

    pub(super) async fn observe_branch(
        self: Arc<Self>,
        at: usize,
        expected: Option<String>,
        cancelled: &CancellationToken,
    ) -> Result<ObservedBranch> {
        let cancelled = cancelled.clone();
        tokio::task::spawn_blocking(move || {
            let entry = &self.entries[at];
            let top = self.top_stamp(entry)?;
            let walk = SmbWalk {
                root: Path::new(&self.library.root_path),
                kind: self.library.kind,
                mount: &self.mount,
                cancelled: &cancelled,
                visited: &AtomicUsize::new(0),
                prove_directories: true,
            };
            let mut observed = Snapshot::default();
            walk.branch(entry, |item| observed.observe(item))?;
            let fingerprint = BranchDigest::of(&observed);
            if expected.as_ref() != Some(&fingerprint) {
                verify_snapshot(&observed, |check| walk.branch(entry, check))?;
            }
            ensure!(top == self.top_stamp(entry)?, "{BOOTSTRAP_CHANGED}");
            let proof = BranchProof {
                stamp: top,
                ambiguous: entry.ambiguous,
                directories: std::mem::take(&mut observed.directories),
            };
            Ok(ObservedBranch {
                snapshot: observed,
                fingerprint,
                proof,
            })
        })
        .await?
    }

    pub(super) async fn validate_branch(
        self: Arc<Self>,
        at: usize,
        proof: Arc<BranchProof>,
        cancelled: &CancellationToken,
    ) -> Result<bool> {
        let cancelled = cancelled.clone();
        tokio::task::spawn_blocking(move || {
            let root = Path::new(&self.library.root_path);
            if self.entries[at].ambiguous != proof.ambiguous
                || self.top_stamp(&self.entries[at])? != proof.stamp
            {
                return Ok(false);
            }
            for directory in &proof.directories {
                ensure!(!cancelled.is_cancelled(), "library scan cancelled");
                let path = root.join(&directory.path);
                let meta = smb::retry_io(|| fs::symlink_metadata(&path))?;
                if !meta.is_dir()
                    || !self.mount.contains(&path, &meta)
                    || stamp(&path, &meta, modified_ns(&meta)?) != directory.generation
                {
                    return Ok(false);
                }
            }
            Ok(true)
        })
        .await?
    }
}

const ROOT_CHANGED: &str = "library changed during scan. The SMB bootstrap root identity changed; confirm the root before using --restart-bootstrap";
const BOOTSTRAP_CHANGED: &str =
    "library changed during scan. The SMB bootstrap root or branch generation changed";
const WALK_CHANGED: &str = "library changed during scan. Retry when file transfers finish";

// A missing child during a verified mount read is a namespace change. Root
// identity and mount errors take precedence and must never become absences.
pub(super) fn bootstrap_churn(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    message.starts_with(BOOTSTRAP_CHANGED)
        || message.starts_with(WALK_CHANGED)
        || error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
        })
}

fn directory_metadata(path: &Path) -> Result<fs::Metadata> {
    let meta = smb::retry_io(|| fs::symlink_metadata(path))?;
    ensure!(meta.is_dir(), "library root is offline or changed");
    Ok(meta)
}

fn root_identity(mount: &smb::Mounted, _meta: &fs::Metadata, generation: &str) -> String {
    #[cfg(unix)]
    if birth_ns(_meta).is_some_and(|birth| birth != 0)
        && let Some(key) = object_key(_meta, Some(mount))
    {
        return format!("{}{}:{key}", mount.stamp_prefix, mount.device);
    }
    // Without a birth time and stable file number, a changed root generation
    // cannot safely be distinguished from a replaced directory.
    format!("{}{}:strict:{generation}", mount.stamp_prefix, mount.device)
}

pub(super) async fn processing_identity(library: &Library, expected: Vec<u8>) -> Result<()> {
    let library = library.clone();
    tokio::task::spawn_blocking(move || {
        let path = Path::new(&library.root_path);
        let mount = BootstrapMount::Smb.open(&library, path)?;
        let meta = directory_metadata(path)?;
        let generation = stamp(path, &meta, modified_ns(&meta)?);
        let current = root_identity(&mount, &meta, &generation);
        ensure!(mount.contains(path, &meta) && Sha256::digest(current.as_bytes()).to_vec()==expected,
            "library root changed since inventory publication");
        Ok(())
    }).await?
}

fn root_manifest(root_stamp: &str, mount: &smb::Mounted, entries: &[SmbEntry]) -> String {
    let mut digest = Sha256::new();
    digest.update(root_stamp);
    digest.update([0]);
    digest.update(&mount.stamp_prefix);
    for entry in entries {
        digest.update([0]);
        digest.update(entry.name.as_encoded_bytes());
    }
    hex::encode(digest.finalize())
}

#[derive(Default)]
pub(super) struct BranchDigest {
    files: Sha256,
    skipped: Vec<(String, SkipReason)>,
}

impl BranchDigest {
    pub(super) fn file(&mut self, file: &File) {
        for field in [
            &*file.path,
            &*file.stamp,
            file.object_key.as_deref().unwrap_or(""),
        ] {
            self.files.update((field.len() as u64).to_le_bytes());
            self.files.update(field);
        }
        self.files.update(file.size_bytes.to_le_bytes());
        self.files.update(file.modified_ns.to_le_bytes());
    }

    pub(super) fn skipped(&mut self, path: String, reason: SkipReason) {
        self.skipped.push((path, reason));
    }

    pub(super) fn finish(mut self) -> String {
        self.skipped.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut digest = Sha256::new();
        digest.update(self.files.finalize());
        for (path, reason) in self.skipped {
            digest.update((path.len() as u64).to_le_bytes());
            digest.update(path);
            digest.update([match reason {
                SkipReason::MissingName => 0,
                SkipReason::CaseCollision => 1,
            }]);
        }
        hex::encode(digest.finalize())
    }

    fn of(snapshot: &Snapshot) -> String {
        let mut digest = Self::default();
        for file in &snapshot.files {
            digest.file(file);
        }
        for (path, reason) in &snapshot.skipped {
            digest.skipped(path.clone(), *reason);
        }
        digest.finish()
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct StagedFile {
    path: String,
    size_bytes: i64,
    modified_ns: i64,
    stamp: String,
    object_key: Option<String>,
}

impl StagedFile {
    pub(super) fn stage(file: &File) -> Self {
        Self {
            path: file.path.clone(),
            size_bytes: file.size_bytes,
            modified_ns: file.modified_ns,
            stamp: file.stamp.clone(),
            object_key: file.object_key.clone(),
        }
    }

    // Pre-creation-time checkpoints already stored birth time in object_key.
    // Upgrade only when the stored inode and object key agree.
    fn upgrade_stamp(&mut self) {
        let Some((mapping, inner)) = smb::stamp_parts(&self.stamp) else {
            return;
        };
        let Some((inode, birth)) = self
            .object_key
            .as_deref()
            .and_then(|key| key.strip_prefix("smb:"))
            .and_then(|key| key.split_once(':'))
        else {
            return;
        };
        let mut fields = inner.split(':');
        let Some(device) = fields.next() else { return };
        if fields.next() == Some(inode)
            && fields.next().is_some_and(|s| s.parse::<i64>().is_ok())
            && birth.parse::<u128>().is_ok_and(|ns| ns > 0)
            && inode != "0"
        {
            self.stamp = format!(
                "smb1:{mapping}:{device}:{inode}:born:{birth}:{}:{}",
                self.size_bytes, self.modified_ns
            );
        }
    }

    pub(super) fn restore(mut self, library: &Library) -> Result<File> {
        self.upgrade_stamp();
        let path = Path::new(&self.path);
        ensure!(
            !self.path.is_empty()
                && path
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
            "invalid staged SMB file path"
        );
        let (class, asset) =
            classify(library.kind, path).context("unknown staged SMB file class")?;
        Ok(File {
            path: self.path,
            class,
            asset,
            size_bytes: self.size_bytes,
            modified_ns: self.modified_ns,
            stamp: self.stamp,
            object_key: self.object_key,
        })
    }
}

pub(super) fn under_skipped(path: &str, skipped: &HashMap<String, SkipReason>) -> bool {
    !skipped.is_empty()
        && Path::new(path)
            .ancestors()
            .filter_map(Path::to_str)
            .any(|p| skipped.contains_key(p))
}

pub(super) async fn read(
    library: &Library,
    cancelled: &CancellationToken,
    visited: Arc<AtomicUsize>,
) -> Result<Snapshot> {
    let library = library.clone();
    let cancelled = cancelled.clone();
    tokio::task::spawn_blocking(move || {
        let mut snapshot = Snapshot::default();
        walk(&library, &cancelled, &visited, |item| {
            snapshot.observe(item)
        })?;
        Ok(snapshot)
    })
    .await?
}

pub(super) async fn verify(
    library: &Library,
    snapshot: Arc<Snapshot>,
    cancelled: &CancellationToken,
    processed: Arc<AtomicUsize>,
) -> Result<()> {
    let library = library.clone();
    let cancelled = cancelled.clone();
    tokio::task::spawn_blocking(move || {
        verify_snapshot(&snapshot, |check| {
            walk(&library, &cancelled, &AtomicUsize::new(0), |item| {
                let file = matches!(&item, Observation::File(_));
                check(item)?;
                if file {
                    processed.fetch_add(1, Ordering::Relaxed);
                }
                Ok(())
            })
        })
    })
    .await?
}

fn verify_snapshot(
    snapshot: &Snapshot,
    walk: impl FnOnce(&mut dyn FnMut(Observation) -> Result<()>) -> Result<()>,
) -> Result<()> {
    const CHANGED: &str = WALK_CHANGED;
    let mut previous = snapshot.files.iter();
    let mut directories = snapshot.directories.iter();
    let mut skipped = 0;
    walk(&mut |item| {
        match item {
            Observation::File(file) => {
                let before = previous
                    .next()
                    .with_context(|| format!("{CHANGED} (added {})", file.path))?;
                if before != &file {
                    if before.path != file.path {
                        anyhow::bail!(
                            "{CHANGED} (expected {} and found {})",
                            before.path,
                            file.path
                        );
                    }
                    if before.stamp != file.stamp {
                        let old = smb::stamp_parts(&before.stamp)
                            .map_or(before.stamp.as_str(), |(_, stamp)| stamp);
                        let new = smb::stamp_parts(&file.stamp)
                            .map_or(file.stamp.as_str(), |(_, stamp)| stamp);
                        anyhow::bail!(
                            "{CHANGED} ({}: {}; sizes {} and {})",
                            file.path,
                            changed_stamp_fields(old, new),
                            before.size_bytes,
                            file.size_bytes,
                        );
                    }
                    if before.object_key != file.object_key {
                        anyhow::bail!(
                            "{CHANGED} ({}: directory entry identity changed)",
                            file.path
                        );
                    }
                    anyhow::bail!("{CHANGED} ({}: file record changed)", file.path);
                }
            }
            Observation::Skipped(path, reason) => {
                ensure!(snapshot.skipped.get(&path) == Some(&reason), "{CHANGED}");
                skipped += 1;
            }
            Observation::Directory(proof) => {
                ensure!(
                    directories.next() == Some(&proof),
                    "{CHANGED} (directory {})",
                    proof.path
                );
            }
        }
        Ok(())
    })?;
    ensure!(
        previous.next().is_none()
            && directories.next().is_none()
            && skipped == snapshot.skipped.len(),
        "{CHANGED}"
    );
    Ok(())
}

fn changed_stamp_fields(expected: &str, actual: &str) -> String {
    let fields = [
        "device",
        "inode",
        "timestamp kind or change time",
        if expected.contains(":born:") {
            "creation time"
        } else {
            "change time precision"
        },
        "size",
        "modification time",
    ];
    let changed = expected
        .split(':')
        .zip(actual.split(':'))
        .zip(fields)
        .filter_map(|((before, after), field)| (before != after).then_some(field))
        .collect::<Vec<_>>();
    format!("file identity changed: {}", changed.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("heya-smb-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn checkpoint_uses_only_stat_data_and_ignores_legacy_hints() {
        let scratch = Scratch::new();
        let library = Library {
            id: uuid::Uuid::new_v4(),
            name: "TV".into(),
            kind: Kind::Tv,
            root_path: scratch.0.to_str().unwrap().into(),
            link_root: None,
            smb_url: Some("smb://test.invalid/storage".into()),
        };
        let path = scratch.0.join("Show.nfo");
        fs::write(&path, "<tvshow><title>Saved show</title></tvshow>").unwrap();
        let meta = path.metadata().unwrap();
        let file = observe_file(
            "Show.nfo".into(),
            &path,
            ("nfo", None),
            &meta,
            &meta,
            Some(&smb::Mounted::fixture(&scratch.0)),
        )
        .unwrap();
        let staged = StagedFile::stage(&file);
        let mut encoded = serde_json::to_value(&staged).unwrap();
        assert!(encoded.get("hints").is_none());
        encoded["hints"] = serde_json::json!({"title":"Untrusted legacy title"});
        fs::remove_file(path).unwrap();
        let saved: StagedFile = serde_json::from_value(encoded).unwrap();
        assert_eq!(saved.restore(&library).unwrap(), file);
    }

    #[test]
    fn only_upgrade_matching_legacy_smb_checkpoint_stamps() {
        let mut staged = StagedFile {
            path: "track.flac".into(),
            size_bytes: 90,
            modified_ns: 456,
            stamp: "smb1:fixture:7:8:12:34:90:456".into(),
            object_key: Some("smb:9:123".into()),
        };
        staged.upgrade_stamp();
        assert_eq!(staged.stamp, "smb1:fixture:7:8:12:34:90:456");
        staged.object_key = Some("smb:8:123".into());
        staged.upgrade_stamp();
        staged.upgrade_stamp();
        assert_eq!(staged.stamp, "smb1:fixture:7:8:born:123:90:456");
    }

    #[test]
    #[cfg(unix)]
    fn smb_identity_survives_permission_changes_but_rejects_rewrites_and_replacements() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = Scratch::new();
        let path = scratch.0.join("episode.mkv");
        fs::write(&path, b"episode").unwrap();
        let before = path.metadata().unwrap();
        let ns = modified_ns(&before).unwrap();
        let original = smb_stamp(&path, &before, ns);
        let local = stamp(&path, &before, ns);
        std::thread::sleep(std::time::Duration::from_millis(10));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let after = path.metadata().unwrap();
        if original.contains(":born:") {
            assert_eq!(
                original,
                smb_stamp(&path, &after, modified_ns(&after).unwrap())
            );
        }
        assert_eq!(
            current_smb_stamp(&path, &after, ns, &local),
            stamp(&path, &after, ns)
        );
        assert_ne!(original, smb_stamp(&path, &after, ns + 1));
        fs::write(&path, b"episode extended").unwrap();
        assert_ne!(original, smb_stamp(&path, &path.metadata().unwrap(), ns));
        fs::rename(&path, scratch.0.join("old")).unwrap();
        fs::write(&path, b"episode").unwrap();
        assert_ne!(original, smb_stamp(&path, &path.metadata().unwrap(), ns));
    }

    #[test]
    fn smb_parallel_walk_preserves_sorted_order_with_bounded_buffers() {
        let scratch = Scratch::new();
        let root = &scratch.0;
        let names = [
            "Nine", "Eight", "Five", "Four", "One.", "Seven ", "Six", "Three", "Two",
        ];
        for name in names {
            let directory = root.join(name);
            fs::create_dir(&directory).unwrap();
            for n in (0..70).rev() {
                fs::write(directory.join(format!("Media {n:02}.mkv")), []).unwrap();
            }
        }
        let visited = AtomicUsize::new(0);
        let walk = SmbWalk {
            root,
            kind: Kind::Movies,
            mount: &smb::Mounted::fixture(root),
            cancelled: &CancellationToken::new(),
            visited: &visited,
            prove_directories: false,
        };
        let mut files = Vec::new();
        walk.walk(|item| {
            let Observation::File(file) = item else {
                panic!("skipped a readable name")
            };
            files.push(file.path);
            Ok(())
        })
        .unwrap();
        let mut expected = files.clone();
        expected.sort_unstable();
        assert_eq!(files, expected);
        assert_eq!(files.len(), names.len() * 70);
        assert_eq!(visited.load(Ordering::Relaxed), names.len() * 71);
        assert!(walk.walk(|_| anyhow::bail!("stop")).is_err());
    }

    #[test]
    fn simulated_smb_inventory_checks_assets_and_rejects_a_changed_walk() {
        let scratch = Scratch::new();
        let root = &scratch.0;
        fs::create_dir(root.join("Film (2024).trickplay")).unwrap();
        for path in [
            "Film (2024).mkv",
            "Film (2024).bif",
            "Film (2024).en.forced.srt",
            "Film (2024).trickplay/000.jpg",
            "poster.jpg",
            "movie.nfo",
        ] {
            fs::write(root.join(path), b"unread content").unwrap();
        }
        let walk = SmbWalk {
            root,
            kind: Kind::Movies,
            mount: &smb::Mounted::fixture(root),
            cancelled: &CancellationToken::new(),
            visited: &AtomicUsize::new(0),
            prove_directories: false,
        };
        let mut snapshot = Snapshot::default();
        walk.walk(|item| snapshot.observe(item)).unwrap();
        assert_eq!(
            snapshot
                .files
                .iter()
                .filter(|file| file.class == "primary")
                .count(),
            1
        );
        assert_eq!(
            snapshot
                .files
                .iter()
                .filter(|file| file.class == "index")
                .count(),
            2
        );
        verify_snapshot(&snapshot, |check| walk.walk(check)).unwrap();
        fs::write(root.join("movie.nfo"), b"new data during inventory").unwrap();
        assert!(
            verify_snapshot(&snapshot, |check| walk.walk(check))
                .unwrap_err()
                .to_string()
                .contains("library changed during scan")
        );
        walk.cancelled.cancel();
        assert!(walk.walk(|item| snapshot.observe(item)).is_err());
    }

    #[test]
    fn smb_skips_only_names_still_listed_after_failed_lookup() {
        use std::io::ErrorKind::{NotFound, PermissionDenied};
        let scratch = Scratch::new();
        let root = &scratch.0;
        for name in ["Listed.", "Listed ", "Che\u{301}ri", "track.mp3"] {
            fs::create_dir(root.join(name)).unwrap();
            let entry = entries(root).unwrap().pop().unwrap();
            let path = entry.entry.path();
            let missing = || Err::<(), _>(std::io::Error::from(NotFound));
            assert_eq!(inspect_entry(&path, missing).unwrap(), None);
            let mut first = true;
            let retried = inspect_entry(&path, || {
                if std::mem::take(&mut first) {
                    missing()
                } else {
                    Ok(())
                }
            });
            assert_eq!(retried.unwrap(), Some(()));
            assert!(
                inspect_entry(&path, || Err::<(), _>(std::io::Error::from(
                    PermissionDenied
                )))
                .is_err()
            );
            fs::remove_dir(&path).unwrap();
            assert!(inspect_entry(&path, missing).is_err());
            let skipped = HashMap::from([(
                entry.name.to_string_lossy().into_owned(),
                SkipReason::MissingName,
            )]);
            assert!(under_skipped(&format!("{name}/Track.flac"), &skipped));
            assert!(!under_skipped("Other/Track.flac", &skipped));
        }
    }

    #[test]
    fn case_collisions_include_all_spellings_at_each_directory_level() {
        let groups = name_groups(
            [
                "Tickets On Sale Now.mkv",
                "Tickets on Sale Now.mkv",
                "Tickets On Sale Now (2).mkv",
                "Artist",
                "artist",
                "Solo Artist",
            ]
            .into_iter()
            .map(OsStr::new),
        );
        assert!(groups["tickets on sale now.mkv"]);
        assert!(groups["artist"]);
        assert!(!groups["tickets on sale now (2).mkv"]);
        assert!(!groups["solo artist"]);
        let skipped = HashMap::from([
            ("Artist".to_owned(), SkipReason::CaseCollision),
            (
                "Movie/other/Teaser.mkv".to_owned(),
                SkipReason::CaseCollision,
            ),
        ]);
        assert!(under_skipped("Artist/Album/Track.flac", &skipped));
        assert!(under_skipped("Movie/other/Teaser.mkv", &skipped));
        assert!(!under_skipped("Artist 2/Album/Track.flac", &skipped));
    }

    #[test]
    fn classes_respect_the_library_and_extra_markers() {
        for (kind, path, class) in [
            (
                Kind::Tv,
                "TV/NCOPs/intro.mkv",
                Some(("extra", Some("opening"))),
            ),
            (
                Kind::Movies,
                "Trailer Park Boys (2006).MKV",
                Some(("primary", None)),
            ),
            (
                Kind::Movies,
                "Film-trailer.mp4",
                Some(("extra", Some("trailer"))),
            ),
            (
                Kind::Music,
                "Sample/01 - Track.mp3",
                Some(("primary", None)),
            ),
            (Kind::Tv, "theme.mp3", None),
            (
                Kind::Tv,
                "season01-poster.JPG",
                Some(("artwork", Some("season_poster"))),
            ),
            (Kind::Books, "Volume 1.CBZ", Some(("primary", None))),
            (Kind::Music, "copy.flac.part", None),
        ] {
            assert_eq!(classify(kind, Path::new(path)), class, "{path}");
        }
    }
}

#[derive(sqlx::FromRow)]
pub(crate) struct Source {
    root_path: String,
    link_root: Option<String>,
    pub(super) path: String,
    pub stamp: String,
}

#[derive(Debug)]
enum SourceChanged {
    OutsideLibrary,
    Identity,
}

impl std::fmt::Display for SourceChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::OutsideLibrary => "outside library",
            Self::Identity => "file changed",
        })
    }
}

impl std::error::Error for SourceChanged {}

impl Source {
    pub async fn checked(&self) -> Result<PathBuf> {
        smb::check_before_open(&self.root_path, &self.stamp).await?;
        let target =
            tokio::fs::canonicalize(PathBuf::from(&self.root_path).join(&self.path)).await?;
        if !(target.starts_with(&self.root_path)
            || self
                .link_root
                .as_ref()
                .is_some_and(|p| target.starts_with(p)))
        {
            return Err(SourceChanged::OutsideLibrary.into());
        }
        let meta = tokio::fs::metadata(&target).await?;
        if !same_file(&target, &meta, &self.stamp) {
            return Err(SourceChanged::Identity.into());
        }
        Ok(target)
    }

    pub(super) async fn checked_probe(&self) -> Result<Option<PathBuf>> {
        let open = async {
            let target = self.checked().await?;
            let handle = tokio::fs::File::open(&target).await?;
            if !same_file(&target, &handle.metadata().await?, &self.stamp) {
                return Err(SourceChanged::Identity.into());
            }
            Ok::<_, anyhow::Error>(target)
        };
        match open.await {
            Ok(path) => Ok(Some(path)),
            Err(error)
                if error.is::<SourceChanged>()
                    || error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                smb::check_before_open(&self.root_path, &self.stamp).await?;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}
