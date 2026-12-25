//! Native filesystem events signal that a library may have changed.
//! The regular scanner remains the authority, including after offline periods.
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use riverqueue::Client;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{Scan, enqueue};

/// Why a library with watching enabled is not fully watched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    FolderUnavailable,
    PermissionDenied,
    LimitReached,
    Other,
}

impl Failure {
    const ALL: [Self; 4] = [
        Self::FolderUnavailable,
        Self::PermissionDenied,
        Self::LimitReached,
        Self::Other,
    ];

    fn code(self) -> &'static str {
        match self {
            Self::FolderUnavailable => "folder_unavailable",
            Self::PermissionDenied => "permission_denied",
            Self::LimitReached => "watch_limit_reached",
            Self::Other => "watch_failed",
        }
    }

    fn io(error: &std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
                Self::FolderUnavailable
            }
            _ => Self::Other,
        }
    }

    fn of(error: &anyhow::Error) -> Self {
        use notify::ErrorKind;
        match error.downcast_ref::<notify::Error>().map(|e| &e.kind) {
            Some(ErrorKind::MaxFilesWatch) => Self::LimitReached,
            Some(ErrorKind::PathNotFound) => Self::FolderUnavailable,
            Some(ErrorKind::Io(error)) => Self::io(error),
            _ => Self::Other,
        }
    }
}

// The watcher can run in a worker process. It publishes its state as shared
// advisory locks, which PostgreSQL drops when that process stops.
fn lock_name(id: Uuid, failure: Option<Failure>) -> String {
    match failure {
        None => format!("heya:watch:{id}"),
        Some(failure) => format!("heya:watch:{id}:{}", failure.code()),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Off,
    Watching,
    /// The library has no local folder. SMB shares cannot be watched.
    Unsupported,
    Failed(&'static str),
}

/// The state of one library's watcher. `local` is whether it has a local folder.
pub(crate) async fn status(
    pool: &PgPool,
    id: Uuid,
    enabled: bool,
    local: bool,
) -> sqlx::Result<Status> {
    if !local {
        return Ok(Status::Unsupported);
    }
    if !enabled {
        return Ok(Status::Off);
    }
    // Failures come first: one unwatched folder outweighs the watched ones.
    let names: Vec<String> = Failure::ALL
        .into_iter()
        .map(Some)
        .chain([None])
        .map(|failure| lock_name(id, failure))
        .collect();
    let held: Option<i64> = sqlx::query_scalar(
        "SELECT min(n.position) FROM unnest($1::text[]) WITH ORDINALITY n(name,position)
         CROSS JOIN LATERAL (SELECT hashtextextended(n.name,0) AS key) k
         JOIN pg_locks l ON l.locktype='advisory' AND l.granted AND l.objsubid=1
             AND l.classid=((k.key>>32)&4294967295)::oid AND l.objid=(k.key&4294967295)::oid
             AND l.database=(SELECT oid FROM pg_database WHERE datname=current_database())",
    )
    .bind(&names)
    .fetch_one(pool)
    .await?;
    Ok(match held {
        Some(position) => Failure::ALL
            .get(position as usize - 1)
            .map_or(Status::Watching, |failure| Status::Failed(failure.code())),
        // No worker holds a lock yet, or no worker is running.
        None => Status::Failed("not_running"),
    })
}

/// The connection that holds the published locks.
#[derive(Default)]
struct Publisher {
    conn: Option<PgConnection>,
    held: HashSet<String>,
}

impl Publisher {
    async fn publish(&mut self, pool: &PgPool, wanted: HashSet<String>) -> sqlx::Result<()> {
        let mut conn = match self.conn.take() {
            Some(conn) => conn,
            None => {
                self.held.clear();
                pool.acquire().await?.detach()
            }
        };
        // An error drops the connection, which releases every lock it held.
        sqlx::query("SELECT 1").execute(&mut conn).await?;
        for name in self.held.difference(&wanted) {
            sqlx::query("SELECT pg_advisory_unlock_shared(hashtextextended($1,0))")
                .bind(name)
                .execute(&mut conn)
                .await?;
        }
        for name in wanted.difference(&self.held) {
            sqlx::query("SELECT pg_advisory_lock_shared(hashtextextended($1,0))")
                .bind(name)
                .execute(&mut conn)
                .await?;
        }
        self.held = wanted;
        self.conn = Some(conn);
        Ok(())
    }
}

/// How long a watch that could not start waits before it is tried again.
const RETRY_WATCH: Duration = Duration::from_secs(300);

/// A watch that could not start, for these folders.
struct Failed {
    roots: Vec<PathBuf>,
    failure: Failure,
    at: Instant,
}

/// Start a watch, or say why there is none. A failed start is not repeated
/// before `RETRY_WATCH` is over, unless the folders changed.
fn start<T>(
    failed: &mut HashMap<Uuid, Failed>,
    id: Uuid,
    roots: Vec<PathBuf>,
    now: Instant,
    watch: impl FnOnce(Vec<PathBuf>) -> Result<T>,
) -> Result<T, Failure> {
    if let Some(last) = failed.get(&id)
        && last.roots == roots
        && now.duration_since(last.at) < RETRY_WATCH
    {
        return Err(last.failure);
    }
    match watch(roots.clone()) {
        Ok(watch) => {
            failed.remove(&id);
            Ok(watch)
        }
        Err(error) => {
            let failure = Failure::of(&error);
            tracing::warn!(%id,%error,"cannot watch library, use scheduled scans");
            failed.insert(
                id,
                Failed {
                    roots,
                    failure,
                    at: now,
                },
            );
            Err(failure)
        }
    }
}

struct Watch {
    _handle: RecommendedWatcher,
    changed: Arc<AtomicBool>,
    due: Option<Instant>,
    roots: Vec<PathBuf>,
}

impl Watch {
    fn new(roots: Vec<PathBuf>) -> Result<Self> {
        let changed = Arc::new(AtomicBool::new(true));
        let flag = changed.clone();
        let mut handle =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if !matches!(event,Ok(ref e) if matches!(e.kind,EventKind::Access(_))) {
                    flag.store(true, Ordering::Relaxed);
                }
            })?;
        for root in &roots {
            handle.watch(root, RecursiveMode::Recursive)?;
        }
        Ok(Self {
            _handle: handle,
            changed,
            due: None,
            roots,
        })
    }
}

async fn refresh(
    pool: &PgPool,
    watches: &mut HashMap<Uuid, Watch>,
    failed: &mut HashMap<Uuid, Failed>,
    publisher: &mut Publisher,
) -> Result<()> {
    use crate::keys::{Key, Scope};

    // Keep the watcher available through the typed settings registry. Only
    // local paths participate, including when a library also has SMB paths.
    let Ok(watch) = Key::lookup(Scope::Library, "watch") else {
        watches.clear();
        return Ok(());
    };
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT l.id,p.path FROM libraries l
         JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id IS NULL
         JOIN library_paths p ON p.library_id=l.id
         JOIN libraries_config s ON s.library_id=l.id AND s.library_path_id=p.id
         WHERE l.removed_at IS NULL AND c.key=$1 AND c.value='true'
           AND s.key='share_type' AND s.value='file' ORDER BY l.id,p.id",
    )
    .bind(watch.name())
    .fetch_all(pool)
    .await?;
    let mut by_library: HashMap<Uuid, Vec<PathBuf>> = HashMap::new();
    let mut failures: HashMap<Uuid, Failure> = HashMap::new();
    for (id, path) in rows {
        let path = PathBuf::from(path);
        match tokio::fs::metadata(&path).await {
            Ok(found) if found.is_dir() => by_library.entry(id).or_default().push(path),
            Ok(_) => {
                failures.insert(id, Failure::FolderUnavailable);
            }
            Err(error) => {
                failures.insert(id, Failure::io(&error));
            }
        }
    }
    watches.retain(|id, _| by_library.contains_key(id));
    failed.retain(|id, _| by_library.contains_key(id));
    for (id, roots) in by_library {
        if watches.get(&id).is_some_and(|w| w.roots == roots) {
            continue;
        }
        match start(failed, id, roots, Instant::now(), Watch::new) {
            Ok(watch) => {
                watches.insert(id, watch);
            }
            Err(failure) => {
                watches.remove(&id);
                failures.insert(id, failure);
            }
        }
    }
    let wanted = watches
        .keys()
        .map(|&id| lock_name(id, None))
        .chain(
            failures
                .into_iter()
                .map(|(id, failure)| lock_name(id, Some(failure))),
        )
        .collect();
    publisher.publish(pool, wanted).await?;
    Ok(())
}

pub async fn run(pool: &PgPool) -> Result<()> {
    let jobs = Client::builder(pool.clone()).build()?;
    let mut watches = HashMap::new();
    let mut failed = HashMap::new();
    let mut publisher = Publisher::default();
    let mut poll = tokio::time::interval(Duration::from_secs(5));
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        tokio::select! {
            _=poll.tick()=>if let Err(error)=refresh(pool,&mut watches,&mut failed,&mut publisher).await {
                tracing::warn!(%error,"could not refresh library watches");
            },
            _=tick.tick()=>{}
        }
        for (&id, watch) in &mut watches {
            if watch.changed.swap(false, Ordering::Relaxed) {
                watch.due = Some(Instant::now() + Duration::from_secs(2));
            }
            if !watch.due.is_some_and(|d| d <= Instant::now()) {
                continue;
            }
            // Keep a trailing scan pending if the library changed mid-scan.
            let busy = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM river_job
                WHERE kind='library_scan' AND state='running' AND args->>'id'=$1)",
            )
            .bind(id.to_string())
            .fetch_one(pool)
            .await;
            if !matches!(busy, Ok(false)) {
                watch.due = Some(Instant::now() + Duration::from_secs(3));
                continue;
            }
            match enqueue(&jobs, Scan::asked(id, false, false)).await {
                Ok(_) => watch.due = None,
                Err(error) => {
                    tracing::warn!(%id,%error,"could not queue library change");
                    watch.due = Some(Instant::now() + Duration::from_secs(10));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watch_that_cannot_start_waits_before_the_next_try() {
        let mut failed = HashMap::new();
        let (id, now) = (Uuid::from_u128(1), Instant::now());
        let tries = std::cell::Cell::new(0);
        let attempt = |failed: &mut HashMap<Uuid, Failed>, root: &str, after: u64, works: bool| {
            start(
                failed,
                id,
                vec![PathBuf::from(root)],
                now + Duration::from_secs(after),
                |_| {
                    tries.set(tries.get() + 1);
                    anyhow::ensure!(works, "no more watches");
                    Ok(())
                },
            )
        };
        assert_eq!(attempt(&mut failed, "/a", 0, false), Err(Failure::Other));
        // The reason stays published, and nothing is tried.
        assert_eq!(attempt(&mut failed, "/a", 5, true), Err(Failure::Other));
        assert_eq!(tries.get(), 1);
        // Other folders are tried at once.
        assert_eq!(attempt(&mut failed, "/b", 10, false), Err(Failure::Other));
        assert_eq!(tries.get(), 2);
        assert_eq!(attempt(&mut failed, "/b", 10 + 300, true), Ok(()));
        assert_eq!(tries.get(), 3);
        assert!(failed.is_empty());
    }
}
