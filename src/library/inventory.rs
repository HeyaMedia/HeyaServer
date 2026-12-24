use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

pub(crate) mod facts;

use super::{
    Kind,
    volume::{self, Stat, Volume},
};

pub(super) fn modified_at(ns: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp_micros(ns.div_euclid(1000))
        .expect("i64 nanoseconds fit in a timestamp")
}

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

/// The extras kind a folder name stands for, such as "Behind the Scenes" or "Trailers".
pub(crate) fn extras_folder(name: &str) -> Option<&'static str> {
    let key = name.to_ascii_lowercase().replace([' ', '-', '_'], "");
    Some(match key.as_str() {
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
        _ => return None,
    })
}

pub(crate) fn extra(path: &Path) -> Option<&'static str> {
    for parent in path.ancestors().skip(1).filter_map(Path::file_name) {
        if let Some(asset) = extras_folder(&parent.to_string_lossy()) {
            return Some(asset);
        }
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

pub(crate) fn classify(kind: Kind, path: &Path) -> Option<(&'static str, Option<&'static str>)> {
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

/// What the last scan saved. A network mount can report an unchanged file in
/// another form, which must not read as a change.
#[derive(Default)]
pub(crate) struct Recorded {
    paths: HashMap<String, Saved>,
    stamps: HashMap<String, String>,
    keys: HashMap<String, String>,
    /// Current paths by folder and folded name.
    spellings: HashMap<(String, String), String>,
}

pub(crate) struct Saved {
    pub(crate) stamp: String,
    pub(crate) object_key: Option<String>,
    pub(crate) size_bytes: i64,
    pub(crate) modified_ns: i64,
    pub(crate) current: bool,
}

impl Recorded {
    pub(crate) fn insert(&mut self, path: &str, saved: Saved) {
        if let Some(portable) = volume::portable_stamp(&saved.stamp) {
            self.stamps.insert(portable, saved.stamp.clone());
        }
        if let Some(key) = &saved.object_key
            && let Some(portable) = volume::portable_key(key)
        {
            self.keys.insert(portable, key.clone());
        }
        if saved.current {
            self.spellings.insert(spelling(path), path.to_owned());
        }
        self.paths.insert(path.to_owned(), saved);
    }

    // Keep the saved form of an unchanged observation. A moved file is found
    // by its identity. A twinned name keeps its whole record, since the mount
    // reports either twin. Under twinned folders it can also list another case.
    fn apply(&self, file: &mut File, twinned: bool) {
        if twinned
            && !self
                .paths
                .get(&file.path)
                .is_some_and(|saved| saved.current)
            && let Some(path) = self.spellings.get(&spelling(&file.path))
        {
            file.path.clone_from(path);
        }
        let saved = self.paths.get(&file.path);
        if twinned && let Some(saved) = saved.filter(|saved| saved.current) {
            file.stamp.clone_from(&saved.stamp);
            file.object_key.clone_from(&saved.object_key);
            file.size_bytes = saved.size_bytes;
            file.modified_ns = saved.modified_ns;
            return;
        }
        if let Some(old) = saved
            .map(|saved| &saved.stamp)
            .filter(|old| volume::portable_stamp(old).as_ref() == Some(&file.stamp))
            .or_else(|| self.stamps.get(&file.stamp))
        {
            file.stamp.clone_from(old);
        }
        if let Some(key) = &file.object_key
            && let Some(old) = saved
                .and_then(|saved| saved.object_key.as_ref())
                .filter(|old| volume::portable_key(old).as_ref() == Some(key))
                .or_else(|| self.keys.get(key))
        {
            file.object_key = Some(old.clone());
        }
    }
}

fn spelling(path: &str) -> (String, String) {
    let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
    (folder.to_owned(), name.to_lowercase())
}

// The stamp identifies the observed version of the target. The object key
// identifies the directory entry, since several files can link to one clip.
fn observe_file(
    volume: &Volume,
    path: String,
    target: &Path,
    (class, asset): (&'static str, Option<&'static str>),
    entry: &Stat,
    stat: &Stat,
) -> Result<File> {
    ensure!(
        stat.kind == volume::Kind::File,
        "{path} is not a regular file"
    );
    Ok(File {
        path,
        object_key: volume.object_key(entry),
        stamp: volume.stamp(target, stat),
        class,
        asset,
        size_bytes: stat.size.try_into()?,
        modified_ns: stat.modified_ns,
    })
}

fn relative_path(relative: &Path) -> Result<String> {
    Ok(relative
        .to_str()
        .context("library path is not UTF-8")?
        .replace(std::path::MAIN_SEPARATOR, "/"))
}

fn walk_local(
    volume: &Volume,
    kind: Kind,
    cancelled: &CancellationToken,
    visited: &AtomicUsize,
    mut observe: impl FnMut(Observation, bool) -> Result<()>,
) -> Result<HashMap<String, SkipReason>> {
    let local = volume.native().context("expected local storage")?;
    let twins = local.walk(
        cancelled,
        visited,
        visible,
        |relative| {
            classify(kind, relative)
                .map(|class| Ok((relative_path(relative)?, class)))
                .transpose()
        },
        |walked| {
            let ((path, class), linked) = match walked {
                volume::Walked::File(value, linked) => (value, linked),
                volume::Walked::Unopenable(path) => {
                    return observe(
                        Observation::Skipped(relative_path(&path)?, SkipReason::Unopenable),
                        false,
                    );
                }
            };
            let mut file = observe_file(
                volume,
                path,
                &linked.target,
                class,
                &linked.entry,
                &linked.stat,
            )?;
            if let Some(recorded) = local.recorded() {
                recorded.apply(&mut file, linked.twinned);
            }
            observe(Observation::File(file), linked.twinned)
        },
    )?;
    twins
        .iter()
        .map(|path| Ok((relative_path(path)?, SkipReason::CaseCollision)))
        .collect()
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
    /// A network mount lists the name but cannot open it.
    Unopenable,
}

#[derive(Clone)]
struct Listed {
    entry: volume::Entry,
    ambiguous: bool,
}

fn case_key(name: &OsStr) -> String {
    name.to_string_lossy().to_lowercase()
}

fn name_groups<'a>(names: impl Iterator<Item = &'a OsStr>) -> HashMap<String, bool> {
    let mut groups = HashMap::new();
    for name in names {
        groups
            .entry(case_key(name))
            .and_modify(|duplicate| *duplicate = true)
            .or_insert(false);
    }
    groups
}

// Network storage can be case-insensitive. Skip every spelling of a name that
// differs only in case instead of guessing which one the server returns.
async fn listing(volume: &Volume, dir: &Path) -> Result<Vec<Listed>> {
    let mut entries: Vec<_> = volume
        .list(dir)
        .await
        .with_context(|| format!("incomplete directory walk at {}", dir.display()))?
        .into_iter()
        .filter(|entry| visible(&entry.name))
        .map(|entry| Listed {
            entry,
            ambiguous: false,
        })
        .collect();
    let groups = name_groups(entries.iter().map(|e| e.entry.name.as_os_str()));
    for listed in &mut entries {
        listed.ambiguous = groups[&case_key(&listed.entry.name)];
    }
    entries.sort_unstable_by(|a, b| a.entry.name.cmp(&b.entry.name));
    tell_apart(volume, dir, &mut entries).await?;
    Ok(entries)
}

/// Names that differ only in case are all read when the storage shows that it
/// keeps them apart: each has an ID of its own, and looking up its exact name
/// answers with that ID. Otherwise one could be read in place of another.
async fn tell_apart(volume: &Volume, dir: &Path, entries: &mut [Listed]) -> Result<()> {
    let mut twins = HashMap::<String, Vec<usize>>::new();
    for (at, listed) in entries.iter().enumerate() {
        if listed.ambiguous {
            let key = case_key(&listed.entry.name);
            twins.entry(key).or_default().push(at);
        }
    }
    for members in twins.into_values() {
        let mut seen = HashSet::new();
        let mut apart = true;
        for &at in &members {
            let entry = &entries[at].entry;
            let Some(id) = entry.stat.and_then(|stat| stat.file_id) else {
                apart = false;
                break;
            };
            apart = seen.insert(id)
                && match volume.stat(&dir.join(&entry.name)).await {
                    Ok(found) => found.file_id == Some(id),
                    Err(error @ (volume::Error::Unreachable(_) | volume::Error::Changed)) => {
                        return Err(error).with_context(|| {
                            format!("incomplete directory walk at {}", dir.display())
                        });
                    }
                    Err(_) => false,
                };
            if !apart {
                break;
            }
        }
        for at in members {
            entries[at].ambiguous = !apart;
        }
    }
    Ok(())
}

// Storage can list a name that it cannot look up, for example after Unicode
// normalization. Never infer that from a transient failure or turn a
// disappearing file or disconnected share into a successful scan.
async fn inspect_entry<T, F: Future<Output = Result<T, volume::Error>>>(
    volume: &Volume,
    path: &Path,
    mut read: impl FnMut() -> F,
) -> Result<Option<T>> {
    match read().await {
        Ok(value) => return Ok(Some(value)),
        Err(volume::Error::NotFound(error)) => {
            let parent = path.parent().context("missing parent")?;
            if !listing(volume, parent).await?.iter().any(|listed| {
                !listed.ambiguous && Some(listed.entry.name.as_os_str()) == path.file_name()
            }) {
                return Err(volume::Error::NotFound(error).into());
            }
        }
        Err(error) => return Err(error.into()),
    }
    match read().await {
        Ok(value) => Ok(Some(value)),
        Err(volume::Error::NotFound(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

// Retry temporary outages before throwing away a batch of directory entries.
async fn read_with_backoff<T, F: Future<Output = Result<T>>>(
    cancelled: &CancellationToken,
    mut operation: impl FnMut() -> F,
) -> Result<T> {
    for delay in [1, 2, 4, 8, 15] {
        match operation().await {
            Err(error) if volume::unreachable(&error) => {
                tokio::select! {
                    _ = cancelled.cancelled() => anyhow::bail!("library scan cancelled"),
                    _ = tokio::time::sleep(Duration::from_secs(delay)) => {}
                }
            }
            result => return result,
        }
    }
    operation().await
}

/// Says something about this one name only. A lost connection, a timeout or
/// anything unknown still fails the whole top folder.
fn passable(error: &anyhow::Error) -> bool {
    !volume::unreachable(error)
        && error.chain().any(|cause| match cause.downcast_ref() {
            // Includes a name that the server calls invalid.
            Some(volume::Error::NotFound(_)) => true,
            Some(volume::Error::Io(error)) => error.kind() == std::io::ErrorKind::PermissionDenied,
            _ => false,
        })
}

/// Note a name inside a top folder that did not open. Nothing under it is
/// compared with what was saved, so none of it counts as missing.
fn pass_over(
    relative: PathBuf,
    error: anyhow::Error,
    passed: &mut Vec<(PathBuf, anyhow::Error)>,
    observe: &mut Observe<'_>,
) -> Result<()> {
    observe(Observation::Skipped(
        relative_path(&relative)?,
        SkipReason::Unopenable,
    ))?;
    passed.push((relative, error));
    Ok(())
}

/// Very many in one top folder is no odd name but, say, its access rights, and
/// takes one line.
fn log_passed(passed: &[(PathBuf, anyhow::Error)], folders: usize) {
    const EACH: usize = 50;
    let many = passed.len() > EACH || passed.len() > 1 && passed.len() * 2 > folders;
    for (path, error) in passed.iter().take(if many { 1 } else { EACH }) {
        tracing::warn!(path=%path.display(), count=passed.len(), error=%format!("{error:#}"), "could not open, the rest is read");
    }
}

type Observe<'a> = dyn FnMut(Observation) -> Result<()> + Send + 'a;

/// Walk storage that has no native tree walk, one listing at a time.
/// Links are never followed.
struct Walker<'a> {
    volume: &'a Volume,
    kind: Kind,
    cancelled: &'a CancellationToken,
    visited: &'a AtomicUsize,
    prove_directories: bool,
}

impl Walker<'_> {
    async fn read<T, F: Future<Output = Result<T>>>(
        &self,
        operation: impl FnMut() -> F,
    ) -> Result<T> {
        read_with_backoff(self.cancelled, operation).await
    }

    async fn branch(&self, first: &Listed, observe: &mut Observe<'_>) -> Result<()> {
        let mut stack: Vec<(PathBuf, std::vec::IntoIter<Listed>)> = Vec::new();
        let mut next = Some((PathBuf::from(&first.entry.name), first.clone(), true));
        // What did not open, and the folders below the top one.
        let (mut passed, mut folders) = (Vec::new(), 0);
        loop {
            ensure!(!self.cancelled.is_cancelled(), "library scan cancelled");
            let (relative, listed, top) = if let Some(next) = next.take() {
                next
            } else if let Some((dir, children)) = stack.last_mut() {
                let Some(listed) = children.next() else {
                    stack.pop();
                    continue;
                };
                (dir.join(&listed.entry.name), listed, false)
            } else {
                break;
            };
            self.visited.fetch_add(1, Ordering::Relaxed);
            if listed.ambiguous {
                observe(Observation::Skipped(
                    relative_path(&relative)?,
                    SkipReason::CaseCollision,
                ))?;
                continue;
            }
            let class = classify(self.kind, &relative);
            // A saved root listing may still carry an old type for a name
            // replaced during this bootstrap.
            let fresh = top && self.prove_directories;
            let entry = &listed.entry;
            if !fresh
                && (entry.kind == volume::Kind::Symlink
                    || (entry.kind != volume::Kind::Directory && class.is_none()))
            {
                continue;
            }
            let stat = match entry.stat.filter(|_| !fresh) {
                Some(stat) => stat,
                None => {
                    let found = self
                        .read(|| {
                            inspect_entry(self.volume, &relative, || self.volume.stat(&relative))
                        })
                        .await
                        .with_context(|| format!("inspect path {}", relative.display()));
                    let found = match found {
                        Err(error) if !top && passable(&error) => {
                            pass_over(relative, error, &mut passed, observe)?;
                            continue;
                        }
                        found => found?,
                    };
                    let Some(stat) = found else {
                        observe(Observation::Skipped(
                            relative_path(&relative)?,
                            SkipReason::MissingName,
                        ))?;
                        continue;
                    };
                    stat
                }
            };
            match (stat.kind, class) {
                (volume::Kind::Directory, _) => {
                    if self.prove_directories {
                        observe(Observation::Directory(DirectoryProof {
                            path: relative_path(&relative)?,
                            generation: self.volume.stamp(&relative, &stat),
                        }))?;
                    }
                    folders += usize::from(!top);
                    match self.read(|| listing(self.volume, &relative)).await {
                        Err(error) if !top && passable(&error) => {
                            pass_over(relative, error, &mut passed, observe)?;
                        }
                        children => stack.push((relative, children?.into_iter())),
                    }
                }
                (volume::Kind::File, Some(class)) => {
                    observe(Observation::File(observe_file(
                        self.volume,
                        relative_path(&relative)?,
                        &relative,
                        class,
                        &stat,
                        &stat,
                    )?))?;
                }
                _ => {}
            }
        }
        log_passed(&passed, folders);
        Ok(())
    }

    // Top-level branches run concurrently. Observations keep name order.
    async fn walk(&self, observe: &mut Observe<'_>) -> Result<()> {
        const WORKERS: usize = 4;
        let entries = self.read(|| listing(self.volume, Path::new(""))).await?;
        let mut branches = stream::iter(entries)
            .map(|entry| async move {
                let mut items = Vec::new();
                self.branch(&entry, &mut |item| {
                    items.push(item);
                    Ok(())
                })
                .await?;
                Ok::<_, anyhow::Error>(items)
            })
            .buffered(WORKERS);
        while let Some(items) = branches.try_next().await? {
            for item in items {
                observe(item)?;
            }
        }
        Ok(())
    }
}

async fn walk(
    volume: &Volume,
    kind: Kind,
    cancelled: &CancellationToken,
    visited: &AtomicUsize,
    observe: &mut Observe<'_>,
) -> Result<()> {
    let before = volume.identity().await?.stable;
    Walker {
        volume,
        kind,
        cancelled,
        visited,
        prove_directories: false,
    }
    .walk(observe)
    .await?;
    ensure!(
        volume.identity().await?.stable == before,
        "library changed during scan"
    );
    Ok(())
}

#[derive(Default)]
pub(super) struct Snapshot {
    pub(super) files: Vec<File>,
    pub(super) skipped: HashMap<String, SkipReason>,
    /// Twinned names on a mount that cannot tell them apart. Nothing under them
    /// is compared between walks or marked missing.
    pub(super) unstable: HashMap<String, SkipReason>,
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

#[derive(Debug, PartialEq, Eq)]
struct DirectoryProof {
    path: String,
    generation: String,
}

pub(super) struct ObservedBranch {
    pub(super) snapshot: Snapshot,
    pub(super) fingerprint: String,
}

/// The root of a resumable inventory. Each top-level entry is one branch.
pub(super) struct BootstrapRoot {
    volume: Volume,
    kind: Kind,
    entries: Vec<Listed>,
    root_stamp: String,
    pub(super) identity: String,
}

impl BootstrapRoot {
    pub(super) async fn open(volume: &Volume, kind: Kind) -> Result<Self> {
        let root = volume.identity().await?;
        let entries = listing(volume, Path::new("")).await?;
        let root = Self {
            volume: volume.clone(),
            kind,
            entries,
            root_stamp: root.generation,
            identity: root.stable,
        };
        root.check_generation().await?;
        Ok(root)
    }

    pub(super) async fn refresh(&self) -> Result<Self> {
        let current = Self::open(&self.volume, self.kind).await?;
        ensure!(current.identity == self.identity, "{ROOT_CHANGED}");
        Ok(current)
    }

    pub(super) fn names(&self) -> Result<Vec<String>> {
        self.entries
            .iter()
            .map(|listed| {
                listed
                    .entry
                    .name
                    .to_str()
                    .context("bootstrap entry name is not UTF-8")
                    .map(str::to_owned)
            })
            .collect()
    }

    async fn check_identity(&self) -> Result<String> {
        let current = self.volume.identity().await?;
        ensure!(current.stable == self.identity, "{ROOT_CHANGED}");
        Ok(current.generation)
    }

    async fn check_generation(&self) -> Result<()> {
        ensure!(
            self.check_identity().await? == self.root_stamp,
            "{BOOTSTRAP_CHANGED}"
        );
        Ok(())
    }

    pub(super) async fn confirm(self: Arc<Self>) -> Result<()> {
        self.check_identity().await.map(drop)
    }

    async fn top_stamp(&self, listed: &Listed) -> Result<Option<String>> {
        if listed.ambiguous {
            return Ok(None);
        }
        let path = Path::new(&listed.entry.name);
        Ok(inspect_entry(&self.volume, path, || self.volume.stat(path))
            .await?
            .map(|stat| self.volume.stamp(path, &stat)))
    }

    pub(super) async fn observe_branch(
        self: Arc<Self>,
        at: usize,
        expected: Option<String>,
        cancelled: &CancellationToken,
    ) -> Result<ObservedBranch> {
        let entry = &self.entries[at];
        let top = self.top_stamp(entry).await?;
        let walk = Walker {
            volume: &self.volume,
            kind: self.kind,
            cancelled,
            visited: &AtomicUsize::new(0),
            prove_directories: true,
        };
        let mut observed = Snapshot::default();
        walk.branch(entry, &mut |item| observed.observe(item))
            .await?;
        let fingerprint = BranchDigest::of(&observed);
        if expected.as_ref() != Some(&fingerprint) {
            let mut check = Verifier::new(&observed);
            walk.branch(entry, &mut |item| check.check(item)).await?;
            check.finish()?;
        }
        ensure!(top == self.top_stamp(entry).await?, "{BOOTSTRAP_CHANGED}");
        Ok(ObservedBranch {
            snapshot: observed,
            fingerprint,
        })
    }
}

const ROOT_CHANGED: &str = "library changed during scan. The bootstrap root identity changed; confirm the root before using --restart-bootstrap";
const BOOTSTRAP_CHANGED: &str =
    "library changed during scan. The bootstrap root or branch generation changed";
const WALK_CHANGED: &str = "library changed during scan. Retry when file transfers finish";

// A missing or replaced child during a verified read is a namespace change.
// Root identity changes and outages must never become absences.
pub(super) fn bootstrap_churn(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    message.starts_with(BOOTSTRAP_CHANGED)
        || message.starts_with(WALK_CHANGED)
        || volume::changed(error)
}

const ROOT_IDENTITY_KEY: &str = "scan_root_identity";

// A network mount's identity is "local-net:device:proof". The device moves
// between mounts, so the saved form leaves it out.
fn root_proof(stable: &str) -> (String, Option<(&str, &str)>) {
    match stable
        .strip_prefix("local-net:")
        .and_then(|rest| rest.split_once(':'))
    {
        Some((device, proof)) => (format!("local-net:{proof}"), Some((device, proof))),
        None => (stable.to_owned(), None),
    }
}

pub(crate) async fn check_root_identity(
    conn: &mut sqlx::PgConnection,
    path_id: uuid::Uuid,
    stable: &str,
) -> Result<()> {
    let digest = |value: &str| hex::encode(Sha256::digest(value.as_bytes()));
    let saved: Option<String> = sqlx::query_scalar(
        "SELECT value FROM libraries_config WHERE library_path_id=$1 AND key=$2",
    )
    .bind(path_id)
    .bind(ROOT_IDENTITY_KEY)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(saved) = saved else { return Ok(()) };
    let (canonical, network) = root_proof(stable);
    if saved == digest(&canonical) {
        return Ok(());
    }
    // An identity saved with its device. Stamps of that time still name it.
    if let Some((device, proof)) = network {
        let mut devices: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT split_part(content_stamp,':',1) FROM library_files
             WHERE library_path_id=$1 AND content_stamp ~ '^[0-9]+:'",
        )
        .bind(path_id)
        .fetch_all(conn)
        .await?;
        devices.push(device.to_owned());
        if devices
            .iter()
            .any(|device| saved == digest(&format!("local:{device}:{proof}")))
        {
            return Ok(());
        }
    }
    anyhow::bail!("library changed during scan. Root identity differs from the published inventory")
}

/// Publish the proof in the same transaction as the first observations.
pub(super) async fn save_root_identity(
    conn: &mut sqlx::PgConnection,
    library_id: uuid::Uuid,
    path_id: uuid::Uuid,
    stable: &str,
) -> Result<()> {
    use crate::keys::{Key, Scope};

    let identity = hex::encode(Sha256::digest(root_proof(stable).0.as_bytes()));
    Key::lookup(Scope::Path, ROOT_IDENTITY_KEY)?.parse(&identity)?;
    sqlx::query(
        "INSERT INTO libraries_config (library_id,library_path_id,key,value)
         VALUES ($1,$2,$3,$4) ON CONFLICT (library_id,library_path_id,key) DO NOTHING",
    )
    .bind(library_id)
    .bind(path_id)
    .bind(ROOT_IDENTITY_KEY)
    .bind(identity)
    .execute(&mut *conn)
    .await?;
    check_root_identity(conn, path_id, stable).await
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
                SkipReason::Unopenable => 2,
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

#[cfg(test)]
#[derive(Serialize, Deserialize)]
struct StagedFile {
    path: String,
    size_bytes: i64,
    modified_ns: i64,
    stamp: String,
    object_key: Option<String>,
}

#[cfg(test)]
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

    pub(super) fn restore(self, kind: Kind) -> Result<File> {
        let path = Path::new(&self.path);
        ensure!(
            !self.path.is_empty()
                && path
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
            "invalid staged file path"
        );
        let (class, asset) = classify(kind, path).context("unknown staged file class")?;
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
    volume: &Volume,
    kind: Kind,
    cancelled: &CancellationToken,
    visited: Arc<AtomicUsize>,
) -> Result<Snapshot> {
    if volume.native().is_some() {
        let (volume, cancelled) = (volume.clone(), cancelled.clone());
        return tokio::task::spawn_blocking(move || {
            let mut snapshot = Snapshot::default();
            let unstable = walk_local(&volume, kind, &cancelled, &visited, |item, _| {
                snapshot.observe(item)
            })?;
            snapshot.unstable = unstable;
            Ok(snapshot)
        })
        .await?;
    }
    let mut snapshot = Snapshot::default();
    walk(volume, kind, cancelled, &visited, &mut |item| {
        snapshot.observe(item)
    })
    .await?;
    Ok(snapshot)
}

pub(super) async fn verify(
    volume: &Volume,
    kind: Kind,
    snapshot: Arc<Snapshot>,
    cancelled: &CancellationToken,
    processed: Arc<AtomicUsize>,
) -> Result<()> {
    if volume.native().is_some() {
        let (volume, cancelled) = (volume.clone(), cancelled.clone());
        return tokio::task::spawn_blocking(move || {
            let mut check = Verifier::new(&snapshot);
            walk_local(
                &volume,
                kind,
                &cancelled,
                &AtomicUsize::new(0),
                |item, twinned| {
                    if !twinned {
                        check.check(item)?;
                        let done = snapshot.files.len() - check.previous.len();
                        processed.store(done, Ordering::Relaxed);
                    }
                    Ok(())
                },
            )?;
            check.finish()
        })
        .await?;
    }
    let mut check = Verifier::new(&snapshot);
    walk(volume, kind, cancelled, &AtomicUsize::new(0), &mut |item| {
        let file = matches!(&item, Observation::File(_));
        check.check(item)?;
        if file {
            processed.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    })
    .await?;
    check.finish()
}

/// Compare a second walk with a snapshot, observation by observation.
struct Verifier<'a> {
    snapshot: &'a Snapshot,
    previous: std::slice::Iter<'a, File>,
    directories: std::slice::Iter<'a, DirectoryProof>,
    skipped: usize,
    /// Names that either walk could not open. Nothing under them is compared.
    unopened: HashMap<String, SkipReason>,
}

impl<'a> Verifier<'a> {
    fn new(snapshot: &'a Snapshot) -> Self {
        Self {
            snapshot,
            previous: snapshot.files.iter(),
            directories: snapshot.directories.iter(),
            skipped: 0,
            unopened: snapshot
                .skipped
                .iter()
                .filter(|&(_, &reason)| reason == SkipReason::Unopenable)
                .map(|(path, &reason)| (path.clone(), reason))
                .collect(),
        }
    }

    fn check(&mut self, item: Observation) -> Result<()> {
        const CHANGED: &str = WALK_CHANGED;
        match item {
            Observation::File(file) => {
                // The first walk could not open it, so it is not in the snapshot.
                if under_skipped(&file.path, &self.unopened) {
                    return Ok(());
                }
                let (unstable, unopened) = (&self.snapshot.unstable, &self.unopened);
                let before = self
                    .previous
                    .find(|before| {
                        !under_skipped(&before.path, unstable)
                            && !under_skipped(&before.path, unopened)
                    })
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
                        anyhow::bail!(
                            "{CHANGED} ({}: file identity changed; sizes {} and {})",
                            file.path,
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
            Observation::Skipped(path, reason @ SkipReason::Unopenable) => {
                self.unopened.insert(path, reason);
            }
            Observation::Skipped(path, reason) => {
                ensure!(
                    self.snapshot.skipped.get(&path) == Some(&reason),
                    "{CHANGED}"
                );
                self.skipped += 1;
            }
            Observation::Directory(proof) => {
                ensure!(
                    self.directories.next() == Some(&proof),
                    "{CHANGED} (directory {})",
                    proof.path
                );
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        ensure!(
            !self.previous.any(|before| {
                !under_skipped(&before.path, &self.snapshot.unstable)
                    && !under_skipped(&before.path, &self.unopened)
            }) && self.directories.next().is_none()
                && self.skipped
                    == self
                        .snapshot
                        .skipped
                        .values()
                        .filter(|&&reason| reason != SkipReason::Unopenable)
                        .count(),
            "{WALK_CHANGED}"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        (temp, root)
    }

    fn walker<'a>(
        volume: &'a Volume,
        cancelled: &'a CancellationToken,
        visited: &'a AtomicUsize,
    ) -> Walker<'a> {
        Walker {
            volume,
            kind: Kind::Movies,
            cancelled,
            visited,
            prove_directories: false,
        }
    }

    #[tokio::test]
    async fn checkpoint_uses_only_stat_data_and_ignores_legacy_hints() {
        let (_temp, root) = scratch();
        let volume = Volume::fixture(&root);
        fs::write(
            root.join("Show.nfo"),
            "<tvshow><title>Saved show</title></tvshow>",
        )
        .unwrap();
        let path = Path::new("Show.nfo");
        let stat = volume.stat(path).await.unwrap();
        let file = observe_file(
            &volume,
            "Show.nfo".into(),
            path,
            ("nfo", None),
            &stat,
            &stat,
        )
        .unwrap();
        let staged = StagedFile::stage(&file);
        let mut encoded = serde_json::to_value(&staged).unwrap();
        assert!(encoded.get("hints").is_none());
        encoded["hints"] = serde_json::json!({"title":"Untrusted legacy title"});
        fs::remove_file(root.join(path)).unwrap();
        let saved: StagedFile = serde_json::from_value(encoded).unwrap();
        assert_eq!(saved.restore(Kind::Tv).unwrap(), file);
    }

    /// Invented folders whose names differ only in case, which the file system
    /// of the machine that runs the test may not be able to hold.
    struct Twins {
        ids: [u64; 2],
        /// The server answers either spelling with the first.
        folds: bool,
    }

    impl volume::Remote for Twins {
        fn list<'a>(
            &'a self,
            dir: &'a Path,
        ) -> futures_util::future::BoxFuture<'a, Result<Vec<volume::Entry>, volume::Error>>
        {
            Box::pin(async move {
                if !dir.as_os_str().is_empty() {
                    return Ok(Vec::new());
                }
                Ok(["Radwimps", "RADWIMPS"]
                    .into_iter()
                    .zip(self.ids)
                    .map(|(name, id)| volume::Entry {
                        name: name.into(),
                        kind: volume::Kind::Directory,
                        stat: Some(folder(id)),
                    })
                    .collect())
            })
        }

        fn stat<'a>(
            &'a self,
            path: &'a Path,
        ) -> futures_util::future::BoxFuture<'a, Result<Stat, volume::Error>> {
            let second = !self.folds && path == Path::new("RADWIMPS");
            Box::pin(async move { Ok(folder(self.ids[usize::from(second)])) })
        }

        fn open<'a>(
            &'a self,
            _: &'a Path,
        ) -> futures_util::future::BoxFuture<'a, Result<volume::Opened, volume::Error>> {
            unreachable!()
        }

        fn stamp(&self, _: &Path, _: &Stat) -> String {
            unreachable!()
        }

        fn object_key(&self, _: &Stat) -> Option<String> {
            unreachable!()
        }

        fn identity(
            &self,
        ) -> futures_util::future::BoxFuture<'_, Result<volume::Identity, volume::Error>> {
            unreachable!()
        }
    }

    fn folder(id: u64) -> Stat {
        Stat {
            kind: volume::Kind::Directory,
            size: 0,
            modified_ns: 0,
            changed_ns: None,
            created_ns: None,
            file_id: (id != 0).then_some(id),
            device: None,
        }
    }

    #[tokio::test]
    async fn names_that_differ_in_case_are_read_only_when_the_server_keeps_them_apart() {
        for (ids, folds, read) in [
            ([1, 2], false, true),
            ([1, 2], true, false),
            ([1, 1], false, false),
            ([0, 0], false, false),
        ] {
            let volume = Volume::Remote(Arc::new(Twins { ids, folds }));
            let listed = listing(&volume, Path::new("")).await.unwrap();
            assert_eq!(listed.len(), 2);
            assert!(
                listed.iter().all(|name| name.ambiguous != read),
                "{ids:?} {folds}"
            );
        }
    }

    #[tokio::test]
    async fn listing_walk_preserves_sorted_order_across_concurrent_branches() {
        let (_temp, root) = scratch();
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
        let (volume, cancelled, visited) = (
            Volume::fixture(&root),
            CancellationToken::new(),
            AtomicUsize::new(0),
        );
        let walk = walker(&volume, &cancelled, &visited);
        let mut files = Vec::new();
        walk.walk(&mut |item| {
            let Observation::File(file) = item else {
                panic!("skipped a readable name")
            };
            files.push(file.path);
            Ok(())
        })
        .await
        .unwrap();
        let mut expected = files.clone();
        expected.sort_unstable();
        assert_eq!(files, expected);
        assert_eq!(files.len(), names.len() * 70);
        assert_eq!(visited.load(Ordering::Relaxed), names.len() * 71);
        assert!(walk.walk(&mut |_| anyhow::bail!("stop")).await.is_err());
    }

    #[tokio::test]
    async fn listing_inventory_checks_assets_and_rejects_a_changed_walk() {
        let (_temp, root) = scratch();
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
        let (volume, cancelled, visited) = (
            Volume::fixture(&root),
            CancellationToken::new(),
            AtomicUsize::new(0),
        );
        let walk = walker(&volume, &cancelled, &visited);
        let mut snapshot = Snapshot::default();
        walk.walk(&mut |item| snapshot.observe(item)).await.unwrap();
        let count = |class| snapshot.files.iter().filter(|f| f.class == class).count();
        assert_eq!((count("primary"), count("index")), (1, 2));
        let mut check = Verifier::new(&snapshot);
        walk.walk(&mut |item| check.check(item)).await.unwrap();
        check.finish().unwrap();
        fs::write(root.join("movie.nfo"), b"new data during inventory").unwrap();
        let mut check = Verifier::new(&snapshot);
        let changed = walk
            .walk(&mut |item| check.check(item))
            .await
            .and_then(|()| check.finish());
        assert!(
            changed
                .unwrap_err()
                .to_string()
                .contains("library changed during scan")
        );
        cancelled.cancel();
        let mut later = Snapshot::default();
        assert!(walk.walk(&mut |item| later.observe(item)).await.is_err());
    }

    #[tokio::test]
    async fn skips_only_names_still_listed_after_failed_lookup() {
        use std::io::ErrorKind::{NotFound, PermissionDenied};
        let (_temp, root) = scratch();
        let volume = Volume::fixture(&root);
        let missing = || async { Err::<(), _>(volume::Error::NotFound(NotFound.into())) };
        for name in ["Listed.", "Listed ", "Che\u{301}ri", "track.mp3"] {
            fs::create_dir(root.join(name)).unwrap();
            let entry = listing(&volume, Path::new(""))
                .await
                .unwrap()
                .pop()
                .unwrap();
            let path = Path::new(&entry.entry.name);
            assert_eq!(inspect_entry(&volume, path, missing).await.unwrap(), None);
            let mut first = true;
            let retried = inspect_entry(&volume, path, || {
                let fail = std::mem::take(&mut first);
                async move {
                    if fail {
                        Err(volume::Error::NotFound(NotFound.into()))
                    } else {
                        Ok(())
                    }
                }
            });
            assert_eq!(retried.await.unwrap(), Some(()));
            let denied = || async { Err::<(), _>(volume::Error::Io(PermissionDenied.into())) };
            assert!(inspect_entry(&volume, path, denied).await.is_err());
            fs::remove_dir(root.join(path)).unwrap();
            assert!(inspect_entry(&volume, path, missing).await.is_err());
            let skipped = HashMap::from([(
                entry.entry.name.to_string_lossy().into_owned(),
                SkipReason::MissingName,
            )]);
            assert!(under_skipped(&format!("{name}/Track.flac"), &skipped));
            assert!(!under_skipped("Other/Track.flac", &skipped));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_walk_follows_file_links_only_into_the_link_root() {
        let (_temp, root) = scratch();
        let (_links, link_root) = scratch();
        fs::write(link_root.join("clip.mkv"), b"clip").unwrap();
        std::os::unix::fs::symlink(link_root.join("clip.mkv"), root.join("Film.mkv")).unwrap();
        let read = |link_root: Option<&Path>| {
            let volume = Volume::local(root.to_str().unwrap(), link_root.and_then(Path::to_str));
            async move {
                read(
                    &volume,
                    Kind::Movies,
                    &CancellationToken::new(),
                    Arc::default(),
                )
                .await
            }
        };
        let snapshot = read(Some(&link_root)).await.unwrap();
        let [file] = snapshot.files.as_slice() else {
            panic!("expected one file")
        };
        let target = fs::metadata(link_root.join("clip.mkv")).unwrap();
        assert_eq!((file.path.as_str(), file.size_bytes), ("Film.mkv", 4));
        assert!(file.stamp.contains(&format!(":{}:", {
            use std::os::unix::fs::MetadataExt;
            target.ino()
        })));
        assert!(
            read(None)
                .await
                .is_err_and(|e| e.to_string().contains("points outside the allowed roots"))
        );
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

/// A scanned file and the library that holds it.
#[derive(sqlx::FromRow)]
pub(crate) struct Source {
    #[sqlx(flatten)]
    root: volume::Root,
    pub(super) path: String,
    pub stamp: String,
}

impl Source {
    pub(crate) async fn load(
        conn: &mut sqlx::PgConnection,
        id: uuid::Uuid,
    ) -> Result<Option<Self>> {
        let row: Option<(uuid::Uuid, String, String)> = sqlx::query_as(
            "SELECT f.library_path_id,f.path,f.content_stamp FROM library_files f
             JOIN library_paths p ON p.id=f.library_path_id JOIN libraries l ON l.id=p.library_id
             WHERE f.id=$1 AND f.status<>'missing' AND l.removed_at IS NULL",
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some((path_id, path, stamp)) = row else {
            return Ok(None);
        };
        let root = volume::Root::load(conn, path_id).await?;
        Ok(Some(Self { root, path, stamp }))
    }

    async fn open<'a>(
        &self,
        db: impl Into<volume::Access<'a>>,
        purpose: volume::Purpose,
    ) -> Result<volume::File, volume::Error> {
        Volume::open(db, &self.root, purpose)
            .await?
            .checked(Path::new(&self.path), &self.stamp)
            .await
    }

    pub async fn checked<'a>(
        &self,
        db: impl Into<volume::Access<'a>>,
        purpose: volume::Purpose,
    ) -> Result<volume::File> {
        Ok(self.open(db, purpose).await?)
    }
}
