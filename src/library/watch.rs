//! Native filesystem events signal that a library may have changed.
//! The regular scanner remains the authority, including after offline periods.
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::Result;
use heya_watch::{Changes, Options};
use riverqueue::Client;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{
    Scan, enqueue,
    volume::{self, Root, Storage},
};

/// Why a library with watching enabled is not fully watched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    FolderUnavailable,
    PermissionDenied,
    LimitReached,
    Other,
    /// The local folder of a share is not proven to be the scanned one.
    NotUsed,
}

impl Failure {
    const ALL: [Self; 5] = [
        Self::FolderUnavailable,
        Self::PermissionDenied,
        Self::LimitReached,
        Self::Other,
        Self::NotUsed,
    ];

    fn code(self) -> &'static str {
        match self {
            Self::FolderUnavailable => "folder_unavailable",
            Self::PermissionDenied => "permission_denied",
            Self::LimitReached => "watch_limit_reached",
            Self::Other => "watch_failed",
            Self::NotUsed => "local_not_used",
        }
    }

    fn io(error: &std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
                Self::FolderUnavailable
            }
            // Linux says so when it gives out no more watches.
            std::io::ErrorKind::StorageFull => Self::LimitReached,
            #[cfg(unix)]
            _ if error.raw_os_error() == Some(libc::EMFILE) => Self::LimitReached,
            _ => Self::Other,
        }
    }

    fn of(error: &anyhow::Error) -> Self {
        error
            .downcast_ref::<std::io::Error>()
            .map_or(Self::Other, Self::io)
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
    /// The library has no local folder. A share tells of no changes.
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
        // The new state comes before the old one goes. Without any, the watcher
        // would look as if it did not run.
        for name in wanted.difference(&self.held) {
            sqlx::query("SELECT pg_advisory_lock_shared(hashtextextended($1,0))")
                .bind(name)
                .execute(&mut conn)
                .await?;
        }
        for name in self.held.difference(&wanted) {
            sqlx::query("SELECT pg_advisory_unlock_shared(hashtextextended($1,0))")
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
    sides: Vec<Side>,
    failure: Failure,
    at: Instant,
}

/// Start a watch, or say why there is none. A failed start is not repeated
/// before `RETRY_WATCH` is over, unless the folders changed.
async fn start<T>(
    failed: &mut HashMap<Uuid, Failed>,
    id: Uuid,
    sides: Vec<Side>,
    now: Instant,
    watch: impl AsyncFnOnce(Vec<Side>) -> Result<T>,
) -> Result<T, Failure> {
    if let Some(last) = failed.get(&id)
        && last.sides == sides
        && now.duration_since(last.at) < RETRY_WATCH
    {
        return Err(last.failure);
    }
    match watch(sides.clone()).await {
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
                    sides,
                    failure,
                    at: now,
                },
            );
            Err(failure)
        }
    }
}

/// A folder on this computer that shows a library folder.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Side {
    path_id: Uuid,
    folder: PathBuf,
    /// The library folder is a share, so single folders can be scanned.
    share: bool,
}

struct Watch {
    files: heya_watch::Watch,
    sides: Vec<Side>,
}

/// The scan waits for this much quiet.
const QUIET: Duration = Duration::from_secs(2);
/// Folders of a share get music and series file by file.
const SHARE_QUIET: Duration = Duration::from_secs(10);

/// The pictures of the seek bar say nothing about the media, and are most of
/// the folders of a library.
fn sheets(folder: &Path) -> bool {
    folder.extension().is_some_and(|end| end == "trickplay")
}

impl Watch {
    fn new(sides: Vec<Side>) -> Result<Self> {
        let local = sides.iter().any(|side| !side.share);
        let options = Options {
            quiet: if local { QUIET } else { SHARE_QUIET },
            // A whole look at a share can take long. The scheduled scans find
            // what changed while nobody watched.
            begin: local,
            pass_over: sheets,
            // A file under such a name comes under its own when it is whole.
            counts: super::inventory::visible,
        };
        let folders: Vec<_> = sides.iter().map(|side| side.folder.clone()).collect();
        Ok(Self {
            files: heya_watch::Watch::new(&folders, options)?,
            sides,
        })
    }

    /// The library folder of a changed path, and the path in it.
    fn place(&self, path: &Path) -> Option<(&Side, String)> {
        let (n, inside) = self.files.place(path)?;
        Some((&self.sides[n], inside.to_str()?.to_owned()))
    }

    /// The scan that these changes ask for, if any.
    async fn scan(&self, pool: &PgPool, id: Uuid, changes: &Changes) -> sqlx::Result<Option<Scan>> {
        let whole = || Ok(Some(Scan::asked(id, false, false)));
        if changes.all {
            return whole();
        }
        let mut places = HashMap::<Uuid, Vec<(String, &Path)>>::new();
        for path in &changes.paths {
            // A name that is no text, or a folder above.
            let Some((side, inside)) = self.place(path) else {
                return whole();
            };
            if !inside.is_empty() && !hidden(&inside) {
                places.entry(side.path_id).or_default().push((inside, path));
            }
        }
        let mut folders = HashSet::new();
        for side in &self.sides {
            let places = places.remove(&side.path_id).unwrap_or_default();
            for inside in foreign(pool, side.path_id, places).await? {
                if !side.share {
                    return whole();
                }
                let top = inside.split('/').next().unwrap_or(&inside).to_owned();
                folders.insert((side.path_id, top));
            }
        }
        if folders.is_empty() {
            return Ok(None);
        }
        let mut folders: Vec<_> = folders.into_iter().collect();
        // Equal requests are one job.
        folders.sort_unstable();
        Ok(Some(Scan::of_folders(id, folders)))
    }
}

/// The scan passes over these. Heya and others write a file under such a name
/// until it is whole.
fn hidden(path: &str) -> bool {
    path.split('/')
        .any(|name| !super::inventory::visible(name.as_ref()))
}

/// The changes that are not Heya's own writing beside the media.
async fn foreign(
    pool: &PgPool,
    path_id: Uuid,
    places: Vec<(String, &Path)>,
) -> sqlx::Result<Vec<String>> {
    let mut found = Vec::new();
    for places in places.chunks(5_000) {
        found.extend(foreign_of(pool, path_id, places).await?);
    }
    Ok(found)
}

async fn foreign_of(
    pool: &PgPool,
    path_id: Uuid,
    places: &[(String, &Path)],
) -> sqlx::Result<Vec<String>> {
    let names: Vec<&str> = places.iter().map(|(inside, _)| &inside[..]).collect();
    let saved: HashMap<String, i64> = sqlx::query_as(
        "SELECT path,size_bytes FROM saved_files WHERE library_path_id=$1 AND path=ANY($2)",
    )
    .bind(path_id)
    .bind(&names)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    // The folders that Heya makes hold the pictures of the seek bar.
    let ours: HashSet<String> = sqlx::query_scalar(
        "SELECT name FROM unnest($2::text[]) name WHERE name LIKE '%.trickplay%'
           AND EXISTS (SELECT FROM saved_files WHERE library_path_id=$1
               AND path>name||'/' AND path<name||'0')",
    )
    .bind(path_id)
    .bind(&names)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let mut foreign = Vec::new();
    for (inside, path) in places {
        let own = match (saved.get(inside), ours.contains(inside)) {
            // Somebody may have changed it since.
            (Some(&size), _) => tokio::fs::symlink_metadata(path)
                .await
                .is_ok_and(|there| there.is_file() && there.len() as i64 == size),
            (None, folder) => folder && tokio::fs::metadata(path).await.is_ok_and(|m| m.is_dir()),
        };
        if !own {
            foreign.push(inside.clone());
        }
    }
    Ok(foreign)
}

async fn refresh(
    pool: &PgPool,
    watches: &mut HashMap<Uuid, Watch>,
    failed: &mut HashMap<Uuid, Failed>,
    publisher: &mut Publisher,
) -> Result<()> {
    use crate::keys::{Key, Scope};

    // Keep the watcher available through the typed settings registry. A share
    // takes part with the local folder that shows the same files.
    let Ok(watch) = Key::lookup(Scope::Library, "watch") else {
        watches.clear();
        return Ok(());
    };
    let libraries: Vec<Uuid> = sqlx::query_scalar(
        "SELECT l.id FROM libraries l
         JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id IS NULL
         WHERE l.removed_at IS NULL AND c.key=$1 AND c.value='true' ORDER BY l.id",
    )
    .bind(watch.name())
    .fetch_all(pool)
    .await?;
    let mut by_library: HashMap<Uuid, Vec<Side>> = HashMap::new();
    let mut failures: HashMap<Uuid, Failure> = HashMap::new();
    for id in libraries {
        for root in Root::for_library(pool, id).await? {
            let share = root.storage != Storage::Local;
            if share && root.local_path.is_none() {
                continue;
            }
            let folder = match volume::near(pool, &root).await? {
                Ok(folder) => folder,
                Err(_) => {
                    failures.insert(id, Failure::NotUsed);
                    continue;
                }
            };
            match tokio::fs::metadata(&folder).await {
                Ok(found) if found.is_dir() => by_library.entry(id).or_default().push(Side {
                    path_id: root.id,
                    folder,
                    share,
                }),
                Ok(_) => {
                    failures.insert(id, Failure::FolderUnavailable);
                }
                Err(error) => {
                    failures.insert(id, Failure::io(&error));
                }
            }
        }
    }
    watches.retain(|id, _| by_library.contains_key(id));
    failed.retain(|id, _| by_library.contains_key(id));
    let mut over = Vec::new();
    watches.retain(|&id, watch| {
        let Some(why) = watch.files.over() else {
            return true;
        };
        over.push((id, watch.sides.clone(), why));
        false
    });
    for (id, sides, why) in over {
        if let Some(error) = why {
            tracing::warn!(%id,%error,"library watch ended");
            failed.insert(
                id,
                Failed {
                    sides,
                    failure: Failure::io(&error),
                    at: Instant::now(),
                },
            );
        }
    }
    for (id, sides) in by_library {
        if watches.get(&id).is_some_and(|w| w.sides == sides) {
            continue;
        }
        let watch = async |sides| tokio::task::spawn_blocking(|| Watch::new(sides)).await?;
        match start(failed, id, sides, Instant::now(), watch).await {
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
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _=poll.tick()=>if let Err(error)=refresh(pool,&mut watches,&mut failed,&mut publisher).await {
                tracing::warn!(%error,"could not refresh library watches");
            },
            _=tick.tick()=>{}
        }
        for (&id, watch) in &mut watches {
            if !watch.files.due(Instant::now()) {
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
                watch.files.later(Instant::now(), Duration::from_secs(3));
                continue;
            }
            let queued = async {
                if let Some(scan) = watch.scan(pool, id, watch.files.changes()).await? {
                    enqueue(&jobs, scan).await?;
                }
                anyhow::Ok(())
            };
            match queued.await {
                Ok(()) => watch.files.done(),
                Err(error) => {
                    tracing::warn!(%id,%error,"could not queue library change");
                    watch.files.later(Instant::now(), Duration::from_secs(10));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn side(folder: &str, share: bool) -> Side {
        Side {
            path_id: Uuid::from_u128(7),
            folder: folder.into(),
            share,
        }
    }

    #[tokio::test]
    async fn a_watch_that_cannot_start_waits_before_the_next_try() {
        let mut failed = HashMap::new();
        let (id, now) = (Uuid::from_u128(1), Instant::now());
        let tries = std::cell::Cell::new(0);
        let attempt =
            async |failed: &mut HashMap<Uuid, Failed>, root: &str, after: u64, works: bool| {
                let now = now + Duration::from_secs(after);
                start(failed, id, vec![side(root, false)], now, async |_| {
                    tries.set(tries.get() + 1);
                    anyhow::ensure!(works, "no more watches");
                    Ok(())
                })
                .await
            };
        let other = Err(Failure::Other);
        assert_eq!(attempt(&mut failed, "/a", 0, false).await, other);
        // The reason stays published, and nothing is tried.
        assert_eq!(attempt(&mut failed, "/a", 5, true).await, other);
        assert_eq!(tries.get(), 1);
        // Other folders are tried at once.
        assert_eq!(attempt(&mut failed, "/b", 10, false).await, other);
        assert_eq!(tries.get(), 2);
        assert_eq!(attempt(&mut failed, "/b", 10 + 300, true).await, Ok(()));
        assert_eq!(tries.get(), 3);
        assert!(failed.is_empty());
    }

    #[tokio::test]
    #[ignore = "starts PostgreSQL in Docker"]
    async fn a_share_scans_the_changed_folders_and_not_what_heya_wrote() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("watch_test").await;
        crate::db::migrate(&pool).await?;
        let (id, path_id) = (Uuid::from_u128(1), Uuid::from_u128(7));
        sqlx::raw_sql(
            "INSERT INTO libraries(id,name,kind)
             VALUES('00000000-0000-0000-0000-000000000001','Films','movies');
             INSERT INTO library_paths(id,library_id,path)
             VALUES('00000000-0000-0000-0000-000000000007','00000000-0000-0000-0000-000000000001','');
             INSERT INTO saved_files(library_path_id,path,kind,size_bytes,sha256,source,finished_at)
             SELECT '00000000-0000-0000-0000-000000000007',path,kind,4,sha256('text'),'test',now()
             FROM (VALUES ('Alpha/movie.nfo','nfo'),
                 ('Alpha/film.trickplay/320 - 10x10/0.jpg','trickplay')) v(path,kind);",
        )
        .execute(&pool)
        .await?;
        let folder = tempfile::tempdir()?;
        let folder = folder.path().canonicalize()?;
        std::fs::create_dir_all(folder.join("Alpha/film.trickplay/320 - 10x10"))?;
        std::fs::create_dir_all(folder.join("Alpha/other.trickplay"))?;
        std::fs::write(folder.join("Alpha/movie.nfo"), "text")?;
        std::fs::write(
            folder.join("Alpha/film.trickplay/320 - 10x10/0.jpg"),
            "text",
        )?;
        let watch = Watch::new(vec![side(folder.to_str().unwrap(), true)])?;
        let asked = async |changed: &[&str]| -> Result<Option<Vec<(Uuid, String)>>> {
            let changes = Changes {
                paths: changed.iter().map(|path| folder.join(path)).collect(),
                all: false,
            };
            let scan = watch.scan(&pool, id, &changes).await?;
            Ok(scan.map(|scan| scan.folders))
        };
        let own = [
            "",
            "Alpha/movie.nfo",
            "Alpha/.heya-0123.part",
            "Alpha/film.trickplay",
            "Alpha/film.trickplay/320 - 10x10",
            "Alpha/film.trickplay/320 - 10x10/0.jpg",
        ];
        assert_eq!(asked(&own).await?, None);
        let one = |name: &str| Some(vec![(path_id, name.to_owned())]);
        assert_eq!(asked(&["Alpha/other.trickplay"]).await?, one("Alpha"));
        assert_eq!(asked(&["Beta/new.mkv", "Beta"]).await?, one("Beta"));
        assert_eq!(asked(&["Loose.mkv"]).await?, one("Loose.mkv"));
        // Another program wrote the file anew, or removed it.
        std::fs::write(folder.join("Alpha/movie.nfo"), "other text")?;
        assert_eq!(asked(&own).await?, one("Alpha"));
        std::fs::remove_file(folder.join("Alpha/movie.nfo"))?;
        assert_eq!(asked(&own).await?, one("Alpha"));
        // A path outside means that something above changed.
        assert_eq!(asked(&["/elsewhere"]).await?, Some(Vec::new()));
        Ok(())
    }

    #[test]
    fn unfinished_files_are_hidden() {
        assert!(hidden("Film/.heya-0123.part") && !hidden("Film/film.part"));
        assert!(!hidden("Film/.plexmatch"));
        assert!(sheets(Path::new("Film/film.trickplay")) && !sheets(Path::new("Film")));
    }
}
