use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, Weak},
    time::{Duration, Instant, SystemTime},
};

use axum::body::Bytes;
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;
use walkdir::WalkDir;

use super::{
    Original, Role,
    library::{self, Place, Stored},
};

const NEGATIVE_TTL: Duration = Duration::from_secs(600);
const MAX_NEGATIVE: usize = 4096;
/// Room for the sizes made ahead of a library of 80,000 albums.
const DEFAULT_BYTES: u64 = 8 << 30;
// Change this with the output format or encoder so stored sizes are regenerated.
const ENCODER: &str = "webp-q82-alpha-lossless-v2";
const MARKER: &str = ".sizes";

type Flight = OnceCell<Option<Bytes>>;
type Gate = tokio::sync::Mutex<()>;

#[derive(Default)]
struct Work {
    running: HashMap<String, Weak<Flight>>,
    fetching: HashMap<String, Weak<Gate>>,
    missing: HashMap<String, Instant>,
}

impl Work {
    fn failed(&self, identity: &str) -> bool {
        self.missing
            .get(identity)
            .is_some_and(|time| time.elapsed() < NEGATIVE_TTL)
    }

    fn fail(&mut self, identity: &str) {
        self.missing.retain(|_, time| time.elapsed() < NEGATIVE_TTL);
        if self.missing.len() >= MAX_NEGATIVE
            && let Some(oldest) = self
                .missing
                .iter()
                .min_by_key(|(_, time)| *time)
                .map(|(key, _)| key.clone())
        {
            self.missing.remove(&oldest);
        }
        self.missing.insert(identity.to_owned(), Instant::now());
    }

    fn gate(&mut self, identity: &str) -> Arc<Gate> {
        if let Some(gate) = self.fetching.get(identity).and_then(Weak::upgrade) {
            return gate;
        }
        self.fetching.retain(|_, gate| gate.strong_count() > 0);
        let gate = Arc::new(Gate::default());
        self.fetching
            .insert(identity.to_owned(), Arc::downgrade(&gate));
        gate
    }
}

static WORK: LazyLock<Mutex<Work>> = LazyLock::new(Default::default);
static SIZES: LazyLock<Mutex<Sizes>> = LazyLock::new(Sizes::open);

pub(super) fn directory() -> PathBuf {
    crate::storage::dir("artwork")
}

pub(super) async fn get_or_render<F>(
    place: &Place,
    identity: &str,
    role: Role,
    width: u32,
    render: impl FnOnce() -> F,
) -> Option<Bytes>
where
    F: Future<Output = Option<Original>>,
{
    let key = hex::encode(Sha256::digest(format!(
        "{identity}\n{}\n{width}\n{ENCODER}",
        role.name()
    )));
    let flight = {
        let mut work = WORK.lock().unwrap();
        if work.failed(identity) {
            return None;
        }
        if let Some(active) = work.running.get(&key).and_then(Weak::upgrade) {
            active
        } else {
            work.running.retain(|_, flight| flight.strong_count() > 0);
            let active = Arc::new(OnceCell::new());
            work.running.insert(key, Arc::downgrade(&active));
            active
        }
    };
    flight
        .get_or_init(|| async {
            if let Some(bytes) = stored(place, identity, role, width).await {
                return Some(bytes);
            }
            // Every width of one source waits for a single download.
            let gate = WORK.lock().unwrap().gate(identity);
            let _fetch = gate.lock().await;
            if WORK.lock().unwrap().failed(identity) {
                return None;
            }
            if let Some(bytes) = stored(place, identity, role, width).await {
                return Some(bytes);
            }
            if let Some(original) = render().await {
                let preview = original.preview.clone();
                let (place, identity) = (place.clone(), identity.to_owned());
                _ = tokio::task::spawn_blocking(move || {
                    library::save(&place, &identity, &original, width)
                })
                .await;
                return Some(preview);
            }
            WORK.lock().unwrap().fail(identity);
            None
        })
        .await
        .clone()
}

/// Read a stored size, or generate it from the stored original.
async fn stored(place: &Place, identity: &str, role: Role, width: u32) -> Option<Bytes> {
    let (place, identity) = (place.clone(), identity.to_owned());
    let lookup = (place.clone(), identity.clone());
    let data =
        match tokio::task::spawn_blocking(move || library::stored(&lookup.0, &lookup.1, width))
            .await
            .ok()?
        {
            Stored::Size(bytes) => return Some(bytes),
            Stored::Original(data) => data,
            Stored::Missing => return None,
        };
    let original = Original::new(data, role, width, true).await?;
    let preview = original.preview.clone();
    _ = tokio::task::spawn_blocking(move || {
        library::keep(&place, &identity, width, &original.preview)
    })
    .await;
    Some(preview)
}

/// Sizes in every item folder share one least recently used budget.
#[derive(Default)]
struct Sizes {
    files: BTreeMap<PathBuf, (u64, SystemTime)>,
    order: BTreeSet<(SystemTime, PathBuf)>,
    used: u64,
    limit: u64,
    /// Eviction waits for the first count of existing sizes.
    ready: bool,
    /// Sizes written before this time came from another encoder.
    stale: Option<SystemTime>,
}

impl Sizes {
    fn open() -> Mutex<Self> {
        std::thread::spawn(count);
        let marker = fs::read_to_string(directory().join(MARKER));
        Mutex::new(Self {
            limit: std::env::var("HEYA_ARTWORK_CACHE_BYTES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(DEFAULT_BYTES),
            stale: marker.is_ok_and(|v| v != ENCODER).then(SystemTime::now),
            ..Default::default()
        })
    }

    fn insert(&mut self, path: PathBuf, size: u64, used: SystemTime) {
        self.remove(&path);
        self.used += size;
        self.order.insert((used, path.clone()));
        self.files.insert(path, (size, used));
    }

    fn remove(&mut self, path: &Path) {
        if let Some((size, used)) = self.files.remove(path) {
            self.used -= size;
            self.order.remove(&(used, path.to_owned()));
        }
    }

    fn make_room(&mut self) {
        while self.ready
            && self.used > self.limit
            && let Some((_, path)) = self.order.pop_first()
        {
            if let Some((size, _)) = self.files.remove(&path) {
                self.used -= size;
            }
            _ = fs::remove_file(&path);
        }
    }
}

// Count stored sizes in the background so no request waits for a full walk.
fn count() {
    let root = directory();
    let stale = SIZES.lock().unwrap().stale;
    let mut found = Vec::new();
    for entry in WalkDir::new(&root).max_depth(6).into_iter().flatten() {
        if !entry.file_type().is_file()
            || entry.path().parent().and_then(Path::file_name) != Some("sizes".as_ref())
        {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let used = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if stale.is_some_and(|time| used < time) {
            _ = fs::remove_file(entry.path());
        } else {
            found.push((entry.into_path(), meta.len(), used));
        }
    }
    if !fs::read_to_string(root.join(MARKER)).is_ok_and(|v| v == ENCODER) {
        _ = fs::create_dir_all(&root).and_then(|()| fs::write(root.join(MARKER), ENCODER));
    }
    let mut sizes = SIZES.lock().unwrap();
    for (path, size, used) in found {
        if !sizes.files.contains_key(&path) {
            sizes.insert(path, size, used);
        }
    }
    sizes.ready = true;
    sizes.make_room();
}

pub(super) fn limit() -> u64 {
    SIZES.lock().unwrap().limit
}

/// Whether a stored size came from the current encoder.
pub(super) fn current(modified: SystemTime) -> bool {
    SIZES
        .lock()
        .unwrap()
        .stale
        .is_none_or(|time| modified >= time)
}

pub(super) fn record(path: PathBuf, size: u64) {
    let mut sizes = SIZES.lock().unwrap();
    sizes.insert(path, size, SystemTime::now());
    sizes.make_room();
}

pub(super) fn forget(path: &Path) {
    SIZES.lock().unwrap().remove(path);
}

pub(super) fn moved(from: &Path, to: &Path) {
    let mut sizes = SIZES.lock().unwrap();
    let inside: Vec<_> = sizes
        .files
        .range(from.to_owned()..)
        .take_while(|(path, _)| path.starts_with(from))
        .map(|(path, entry)| (path.clone(), *entry))
        .collect();
    for (path, (size, used)) in inside {
        sizes.remove(&path);
        if let Ok(rest) = path.strip_prefix(from) {
            sizes.insert(to.join(rest), size, used);
        }
    }
}
