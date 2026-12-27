//! Library storage. Every read of a library file goes through a volume.
//! Heya's own files live in `crate::storage`, never here.
mod cache;
mod kept;
mod local;
mod loopback;
mod mirror;
mod mount;
pub(crate) mod paths;
mod share;
#[cfg(unix)]
pub(crate) mod write;

use std::{
    ffi::{OsStr, OsString},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, LazyLock},
    task::{Context, Poll, ready},
};

use axum::body::Bytes;
use futures_util::{
    StreamExt,
    future::BoxFuture,
    stream::{self, BoxStream},
};
use sqlx::PgExecutor;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, ReadBuf};
use tokio_util::sync::ReusableBoxFuture;
use uuid::Uuid;

pub(crate) use crate::smb::Purpose;
pub(crate) use local::{Local, Walked};
pub(crate) use mirror::{PROVEN, forget, last_proof};
pub(crate) use mount::{portable_key, portable_stamp};

/// Where a library keeps its files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "lowercase")]
pub(crate) enum Storage {
    Local,
    /// A directory within an SMB share.
    Smb,
}

/// One configured folder. A file's stored path is relative to this folder.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub(crate) struct Root {
    pub(crate) id: Uuid,
    pub(crate) library_id: Uuid,
    pub(crate) storage: Storage,
    /// An absolute local path or a path within an SMB share.
    pub(crate) root_path: String,
    /// A second local directory that file links under this path may point into.
    pub(crate) link_root: Option<String>,
    /// Where this computer also reaches a folder of a share.
    pub(crate) local_path: Option<String>,
}

macro_rules! root_query {
    ($filter:literal) => {
        concat!(
            "SELECT p.id,p.library_id,p.path AS root_path,p.local_path,
            CASE c.value WHEN 'file' THEN 'local' ELSE c.value END AS storage,
            (SELECT k.value FROM libraries_config k WHERE k.library_id=p.library_id
                AND k.library_path_id=p.id AND k.key='link_root') AS link_root
            FROM library_paths p JOIN libraries l ON l.id=p.library_id
            JOIN libraries_config c ON c.library_id=p.library_id
                AND c.library_path_id=p.id AND c.key='share_type'
            WHERE l.removed_at IS NULL AND ",
            $filter,
        )
    };
}

impl Root {
    pub(crate) async fn load(db: impl PgExecutor<'_>, path_id: Uuid) -> anyhow::Result<Self> {
        Ok(sqlx::query_as(root_query!("p.id=$1"))
            .bind(path_id)
            .fetch_one(db)
            .await?)
    }

    pub(crate) async fn for_library(
        db: impl PgExecutor<'_>,
        library_id: Uuid,
    ) -> anyhow::Result<Vec<Self>> {
        Ok(sqlx::query_as(root_query!("p.library_id=$1 ORDER BY p.id"))
            .bind(library_id)
            .fetch_all(db)
            .await?)
    }
}

#[derive(Debug)]
pub(crate) enum Error {
    NotFound(io::Error),
    /// Offline, disconnected or busy. Retry later.
    Unreachable(io::Error),
    /// A link resolves outside the library and its link root.
    Outside,
    /// The file differs from the scanned observation or changed while open.
    Changed,
    Io(io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotFound(_) => "library file not found",
            Self::Unreachable(_) => "library root unreachable",
            Self::Outside => "outside library",
            Self::Changed => "file changed",
            Self::Io(_) => "library storage error",
        })
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotFound(error) | Self::Unreachable(error) | Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

fn outage(kind: io::ErrorKind) -> bool {
    use io::ErrorKind::*;
    matches!(
        kind,
        WouldBlock
            | TimedOut
            | NotConnected
            | ConnectionReset
            | ConnectionAborted
            | HostUnreachable
            | NetworkUnreachable
            | NetworkDown
    )
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::NotFound(error),
            kind if outage(kind) => Self::Unreachable(error),
            _ => Self::Io(error),
        }
    }
}

impl From<Error> for io::Error {
    fn from(error: Error) -> Self {
        match error {
            Error::NotFound(error) | Error::Unreachable(error) | Error::Io(error) => error,
            error => io::Error::other(error),
        }
    }
}

/// The name disappeared or the file changed underneath. Outages never count.
pub(crate) fn changed(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<Error>(),
            Some(Error::NotFound(_) | Error::Changed)
        ) || cause
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
    })
}

/// Storage is temporarily unavailable and the same read can succeed later.
/// Wait a short time for an answer that a transaction needs. A busy server
/// that gives none in time counts as unreachable, so the caller tries again.
pub(crate) async fn answered<T>(read: impl Future<Output = T>) -> Result<T, Error> {
    tokio::time::timeout(std::time::Duration::from_secs(10), read)
        .await
        .map_err(|_| Error::Unreachable(io::ErrorKind::TimedOut.into()))
}

pub(crate) fn unreachable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(cause.downcast_ref::<Error>(), Some(Error::Unreachable(_)))
            || cause
                .downcast_ref::<io::Error>()
                .is_some_and(|e| outage(e.kind()))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Directory,
    /// Symlinks and reparse points.
    Symlink,
    Other,
}

/// Times are nanoseconds since the Unix epoch. `file_id` and `device` are
/// stable identifiers when the storage has them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stat {
    pub(crate) kind: Kind,
    pub(crate) size: u64,
    pub(crate) modified_ns: i64,
    pub(crate) changed_ns: Option<i64>,
    /// Part of the identity of a file. A share may give any old time here.
    pub(crate) created_ns: Option<i64>,
    /// When the file came to the storage, where that is known.
    pub(crate) arrived_ns: Option<i64>,
    pub(crate) file_id: Option<u64>,
    pub(crate) device: Option<u64>,
}

/// A directory entry. Network listings carry attributes. Local ones only the type.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(crate) name: OsString,
    pub(crate) kind: Kind,
    pub(crate) stat: Option<Stat>,
}

/// Opaque values. `stable` survives content changes and `generation`
/// changes with the root directory.
pub(crate) struct Identity {
    pub(crate) stable: String,
    pub(crate) generation: String,
}

/// An open handle and the attributes of the file it opened.
pub(crate) type Opened = (Arc<dyn Handle>, Stat);

/// Network storage. `crate::smb` implements this for a share. Paths are
/// relative to the library root.
pub(crate) trait Remote: Send + Sync {
    /// The complete listing with attributes. Fetch it in batches.
    fn list<'a>(&'a self, dir: &'a Path) -> BoxFuture<'a, Result<Vec<Entry>, Error>>;
    /// Stat a name without following a final link.
    fn stat<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Stat, Error>>;
    fn open<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Opened, Error>>;
    /// The observed version of a file or directory. Use only attributes the
    /// server maintains, and the path when it has no file ID.
    fn stamp(&self, path: &Path, stat: &Stat) -> String;
    fn object_key(&self, stat: &Stat) -> Option<String>;
    fn identity(&self) -> BoxFuture<'_, Result<Identity, Error>>;
    /// Whose files these are, when they may stay open after a request.
    fn owner(&self) -> Option<kept::Owner> {
        None
    }
    /// Whether the settings of the share are still the ones in use.
    fn current(&self) -> bool {
        true
    }
}

/// An open file. Reads at different offsets may run concurrently.
pub(crate) trait Handle: Send + Sync {
    /// Up to `len` bytes. Fewer only at the end of the file.
    fn read_at(&self, offset: u64, len: usize) -> BoxFuture<'_, Result<Bytes, Error>>;

    /// Where this very file lies on this computer, if it does. Ask each time
    /// before a program opens it by name, because the name can change.
    fn near(&self) -> BoxFuture<'_, Option<PathBuf>> {
        Box::pin(std::future::ready(None))
    }
}

// Read local libraries as network storage to test those paths.
static REMOTE: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("HEYA_LIBRARY_TEST_REMOTE").is_some_and(|v| v == "1"));

fn database(error: sqlx::Error) -> Error {
    Error::Io(io::Error::other(error))
}

/// The local side of a folder of a share, when it proves to be the scanned
/// folder. `None` means that the share is read, as without one.
async fn mirror(
    pool: &sqlx::PgPool,
    conn: &mut sqlx::PgConnection,
    root: &Root,
    purpose: Purpose,
    scanning: bool,
) -> Result<Option<mirror::Mirror>, Error> {
    let Some(folder) = root.local_path.as_deref().map(Path::new) else {
        return Ok(None);
    };
    let mut witnessed = None;
    match mirror::kept(root.id, folder).filter(|_| !scanning) {
        Some(proof) if proof.result.is_err() => return Ok(None),
        Some(_) => {}
        None => {
            let saved = Arc::new(witnesses(conn, root.id).await.map_err(database)?);
            if mirror::check(root.id, folder, saved.clone(), mirror::limit(scanning))
                .await
                .is_err()
            {
                return Ok(None);
            }
            witnessed = Some(saved);
        }
    }
    let share = share::Share::unasked(conn, root, purpose).await?;
    // Nothing is asked of the share until the folder cannot answer.
    let ready = Ready {
        share: share.clone(),
        pool: pool.clone(),
        root: root.clone(),
    };
    let share = Arc::new(mirror::Late::new(Arc::new(share), Arc::new(ready)));
    let scan = match witnessed.filter(|_| scanning) {
        Some(witnesses) => {
            let paths: Vec<String> = sqlx::query_scalar(
                "SELECT path FROM library_files WHERE library_path_id=$1 AND status<>'missing'",
            )
            .bind(root.id)
            .fetch_all(&mut *conn)
            .await
            .map_err(database)?;
            Some(mirror::Scan {
                witnesses,
                names: Arc::new(mirror::names(paths.iter().map(String::as_str))),
            })
        }
        None => None,
    };
    let identity = sqlx::query_scalar(
        "SELECT value FROM libraries_config WHERE library_path_id=$1 AND key='scan_root_identity'",
    )
    .bind(root.id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(database)?;
    let book = Arc::new(Saved {
        pool: pool.clone(),
        path_id: root.id,
    });
    Ok(mirror::Mirror::new(root.id, share, book, folder.to_owned(), scan, identity).await)
}

/// The folder on this computer that shows the files of this library folder, or
/// why there is none. For a share it is its proven local side.
pub(crate) async fn near(
    pool: &sqlx::PgPool,
    root: &Root,
) -> Result<Result<PathBuf, String>, Error> {
    if root.storage == Storage::Local {
        return Ok(Ok(PathBuf::from(&root.root_path)));
    }
    let Some(folder) = root.local_path.as_deref().map(Path::new) else {
        return Ok(Err("This share has no local folder.".into()));
    };
    let result = match mirror::kept(root.id, folder) {
        Some(proof) => proof.result,
        None => {
            let mut conn = pool.acquire().await.map_err(database)?;
            let saved = Arc::new(witnesses(&mut conn, root.id).await.map_err(database)?);
            drop(conn);
            mirror::check(root.id, folder, saved, mirror::limit(false)).await
        }
    };
    Ok(result
        .map(|_| folder.to_owned())
        .map_err(|reason| reason.to_string()))
}

/// Where on this computer the files of a library may be written. The local side
/// of a share is proven anew each time.
#[cfg(unix)]
pub(crate) async fn writable(
    pool: &sqlx::PgPool,
    root: &Root,
) -> anyhow::Result<Result<PathBuf, String>> {
    let folder = match (root.storage, root.local_path.as_deref()) {
        (Storage::Local, _) => PathBuf::from(&root.root_path),
        (Storage::Smb, None) => {
            return Ok(Err("this share has no local folder to write to".into()));
        }
        (Storage::Smb, Some(folder)) => {
            let folder = PathBuf::from(folder);
            let mut conn = pool.acquire().await?;
            let saved = Arc::new(witnesses(&mut conn, root.id).await?);
            if let Err(reason) = mirror::check(root.id, &folder, saved, mirror::limit(false)).await
            {
                return Ok(Err(reason.to_string()));
            }
            folder
        }
    };
    Ok(match tokio::fs::canonicalize(&folder).await {
        Ok(real) if real == folder => Ok(folder),
        Ok(_) => Err("a link leads to the folder of this library".into()),
        Err(error) => Err(format!(
            "the folder of this library cannot be read: {error}"
        )),
    })
}

/// Learns the server's own numbers before the share is first asked.
struct Ready {
    share: share::Share,
    pool: sqlx::PgPool,
    root: Root,
}

impl mirror::Prepare for Ready {
    fn ready(&self) -> BoxFuture<'_, Result<Arc<dyn Remote>, Error>> {
        Box::pin(async move {
            let mut conn = self.pool.acquire().await.map_err(database)?;
            let mut share = self.share.clone();
            share.reconcile_device(&mut conn, &self.root).await?;
            Ok(Arc::new(share) as Arc<dyn Remote>)
        })
    }
}

/// The saved versions of the files of one folder.
struct Saved {
    pool: sqlx::PgPool,
    path_id: Uuid,
}

impl mirror::Book for Saved {
    fn rows(&self, paths: Vec<String>) -> BoxFuture<'_, Result<Vec<mirror::Witness>, Error>> {
        Box::pin(async move {
            sqlx::query_as(
                "SELECT f.path,f.content_stamp,d.value AS object_key
                 FROM library_files f JOIN library_files_details d
                     ON d.file_id=f.id AND d.key='object_key' AND d.ordinal=0
                 WHERE f.library_path_id=$1 AND f.path=ANY($2) AND f.status<>'missing'",
            )
            .bind(self.path_id)
            .bind(paths)
            .fetch_all(&self.pool)
            .await
            .map_err(database)
        })
    }
}

/// Saved files spread over the folder. The IDs are in the order of time, so
/// points between the first and the last are looked up in the index, and no
/// row is counted.
async fn witnesses(
    conn: &mut sqlx::PgConnection,
    path_id: Uuid,
) -> sqlx::Result<Vec<mirror::Witness>> {
    macro_rules! settled {
        () => {
            "library_path_id=$1 AND class='primary' AND status='ok' AND NOT inspection_pending
             AND NOT rescan_needed AND NOT verification_needed"
        };
    }
    sqlx::query_as(concat!(
        "WITH ends AS (SELECT
             ('x'||substr(replace(low::text,'-',''),1,12))::bit(48)::bigint AS low,
             ('x'||substr(replace(high::text,'-',''),1,12))::bit(48)::bigint AS high
           FROM (SELECT
             (SELECT id FROM library_files WHERE ",
        settled!(),
        " ORDER BY id LIMIT 1) AS low,
             (SELECT id FROM library_files WHERE ",
        settled!(),
        " ORDER BY id DESC LIMIT 1) AS high) ids)
         SELECT path,content_stamp,object_key FROM (
             SELECT DISTINCT ON (f.id) f.id,f.path,f.content_stamp,d.value AS object_key
             FROM ends CROSS JOIN generate_series(0,$2*2-1) n
             CROSS JOIN LATERAL (SELECT id,path,content_stamp FROM library_files WHERE ",
        settled!(),
        " AND id>=(lpad(to_hex(ends.low+(ends.high-ends.low)*n/($2*2-1)),12,'0')
                     ||'00000000000000000000')::uuid ORDER BY id LIMIT 1) f
             JOIN library_files_details d
                 ON d.file_id=f.id AND d.key='object_key' AND d.ordinal=0
             ORDER BY f.id) found
         LIMIT $2"
    ))
    .bind(path_id)
    .bind(mirror::SAMPLE as i64)
    .fetch_all(conn)
    .await
}

/// An opened library root. Paths are relative to it.
#[derive(Clone)]
pub(crate) enum Volume {
    Local(Arc<Local>),
    Remote(Arc<dyn Remote>),
}

// Reuse the scanner's connection while holding a library lock. Playback
// borrows its own connection only when the file is on a share.
pub(crate) enum Access<'a> {
    Pool(&'a sqlx::PgPool),
    Connection(&'a mut sqlx::PgConnection),
}

impl<'a> From<&'a sqlx::PgPool> for Access<'a> {
    fn from(pool: &'a sqlx::PgPool) -> Self {
        Self::Pool(pool)
    }
}

impl<'a> From<&'a mut sqlx::PgConnection> for Access<'a> {
    fn from(conn: &'a mut sqlx::PgConnection) -> Self {
        Self::Connection(conn)
    }
}

impl Volume {
    /// The same volume, telling `watch` whenever network storage answers.
    pub(crate) fn watched(&self, watch: &super::standstill::Watch) -> Self {
        match self {
            Self::Local(local) => Self::Local(local.clone()),
            Self::Remote(remote) => Self::Remote(Arc::new(super::standstill::Reporting {
                inner: remote.clone(),
                watch: watch.clone(),
            })),
        }
    }

    /// SMB roots load the configuration and credential for their own path.
    /// Scan connections are independent of playback connections.
    pub(crate) async fn open<'a>(
        db: impl Into<Access<'a>>,
        root: &Root,
        purpose: Purpose,
    ) -> Result<Self, Error> {
        match db.into() {
            Access::Pool(pool) if root.local_path.is_some() && root.storage == Storage::Smb => {
                let mut conn = pool.acquire().await.map_err(database)?;
                if let Some(mirror) = mirror(pool, &mut conn, root, purpose, false).await? {
                    return Ok(Self::Remote(Arc::new(mirror)));
                }
                Self::direct(Access::Connection(&mut conn), root, purpose).await
            }
            // Without a pool nothing can be looked up later, so the share is
            // read.
            db => Self::direct(db, root, purpose).await,
        }
    }

    /// For a scan of the whole folder. It proves a local side anew, keeps to
    /// one side, and knows what the last scan saved there.
    pub(crate) async fn open_for_scan(
        pool: &sqlx::PgPool,
        conn: &mut sqlx::PgConnection,
        root: &Root,
    ) -> Result<Self, Error> {
        if root.local_path.is_some()
            && root.storage == Storage::Smb
            && let Some(mirror) = mirror(pool, conn, root, Purpose::Scan, true).await?
        {
            return Ok(Self::Remote(Arc::new(mirror)));
        }
        Self::direct(Access::Connection(conn), root, Purpose::Scan).await
    }

    async fn direct(db: Access<'_>, root: &Root, purpose: Purpose) -> Result<Self, Error> {
        match root.storage {
            Storage::Local => Ok(Self::local(&root.root_path, root.link_root.as_deref())),
            Storage::Smb => {
                let mut borrowed;
                let conn = match db {
                    Access::Connection(conn) => conn,
                    Access::Pool(pool) => {
                        borrowed = pool.acquire().await.map_err(io::Error::other)?;
                        &mut *borrowed
                    }
                };
                Ok(Self::Remote(Arc::new(
                    share::Share::open(conn, root, purpose).await?,
                )))
            }
        }
    }

    pub(crate) async fn for_path(
        db: &sqlx::PgPool,
        path_id: Uuid,
        purpose: Purpose,
    ) -> Result<Self, Error> {
        let root = Root::load(db, path_id).await.map_err(|error| {
            if matches!(
                error.downcast_ref::<sqlx::Error>(),
                Some(sqlx::Error::RowNotFound)
            ) {
                Error::NotFound(io::Error::from(io::ErrorKind::NotFound))
            } else {
                Error::Io(io::Error::other(error))
            }
        })?;
        Self::open(db, &root, purpose).await
    }

    pub(crate) fn local(root: &str, link_root: Option<&str>) -> Self {
        let local = Arc::new(Local::new(root.into(), link_root.map(PathBuf::from)));
        if *REMOTE {
            Self::Remote(local)
        } else {
            Self::Local(local)
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture(root: &Path) -> Self {
        Self::Remote(Arc::new(Local::fixture(root)))
    }

    /// A file outside any library, for operator commands.
    pub(crate) async fn open_path(path: &Path) -> Result<File, Error> {
        let path = tokio::fs::canonicalize(path).await?;
        let (Some(root), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(Error::Outside);
        };
        let volume = Self::Local(Arc::new(Local::new(root.to_owned(), None)));
        let name = Path::new(name);
        let stat = volume.stat(name).await?;
        volume.checked(name, &volume.stamp(&path, &stat)).await
    }

    /// Local trees are walked in place, with links resolved under the link root.
    /// Network storage is listed directory by directory with resumable checkpoints.
    pub(crate) fn native(&self) -> Option<&Arc<Local>> {
        match self {
            Self::Local(local) => Some(local),
            Self::Remote(_) => None,
        }
    }

    pub(crate) async fn list(&self, dir: &Path) -> Result<Vec<Entry>, Error> {
        match self {
            Self::Local(local) => local.list(dir).await,
            Self::Remote(remote) => remote.list(dir).await,
        }
    }

    /// Stat a name without following a final link.
    pub(crate) async fn stat(&self, path: &Path) -> Result<Stat, Error> {
        match self {
            Self::Local(local) => local.stat(path).await,
            Self::Remote(remote) => remote.stat(path).await,
        }
    }

    /// The observed version of a file or directory, independent of its library.
    pub(crate) fn stamp(&self, path: &Path, stat: &Stat) -> String {
        match self {
            Self::Local(local) => local.stamp(path, stat),
            Self::Remote(remote) => remote.stamp(path, stat),
        }
    }

    /// The identity of a directory entry. Several entries can link to one target.
    pub(crate) fn object_key(&self, stat: &Stat) -> Option<String> {
        match self {
            Self::Local(local) => local.object_key(stat),
            Self::Remote(remote) => remote.object_key(stat),
        }
    }

    /// Read a network mount against what the last scan saved, so that a new
    /// change time or device does not read as a change.
    pub(crate) fn recording(
        &self,
        recorded: impl FnOnce() -> crate::library::inventory::Recorded,
    ) -> Self {
        match self {
            Self::Local(local) if local.network() => {
                Self::Local(Arc::new(local.recording(recorded())))
            }
            other => other.clone(),
        }
    }

    pub(crate) async fn identity(&self) -> Result<Identity, Error> {
        match self {
            Self::Local(local) => local.identity().await,
            Self::Remote(remote) => remote.identity().await,
        }
    }

    /// Open a file and confirm that it still matches the scanned stamp.
    pub(crate) async fn checked(&self, path: &Path, stamp: &str) -> Result<File, Error> {
        Ok(self.opened(path, stamp).await?.0)
    }

    /// The same for a file that is likely to be asked for again soon. A file on a
    /// share stays open for a moment after its last reader.
    pub(crate) async fn handy(&self, path: &Path, stamp: &str) -> Result<File, Error> {
        if let Some(owner) = self.owner()
            && let Some(file) = kept::take(owner, path, stamp).await
        {
            return file;
        }
        let (file, file_id) = self.opened(path, stamp).await?;
        kept::keep(&file, file_id);
        Ok(file)
    }

    /// A file that a player just read, without asking the database for its share.
    pub(crate) async fn still_open(
        path_id: Uuid,
        path: &Path,
        stamp: &str,
    ) -> Option<Result<File, Error>> {
        kept::take((path_id, Purpose::Playback), path, stamp).await
    }

    fn owner(&self) -> Option<kept::Owner> {
        match self {
            Self::Local(_) => None,
            Self::Remote(remote) => remote.owner(),
        }
    }

    fn current(&self) -> bool {
        match self {
            Self::Local(_) => true,
            Self::Remote(remote) => remote.current(),
        }
    }

    async fn opened(&self, path: &Path, stamp: &str) -> Result<(File, Option<u64>), Error> {
        let (reader, target, stat) = match self {
            Self::Local(local) => {
                let (file, target, stat) = local.open(path).await?;
                (Reader::Local(tokio::fs::File::from_std(file)), target, stat)
            }
            Self::Remote(remote) => {
                let (handle, stat) = remote.open(path).await?;
                let reader = Reader::Ranged(Ranged::new(handle, stat.size));
                (reader, path.to_owned(), stat)
            }
        };
        if stat.kind != Kind::File {
            return Err(Error::Changed);
        }
        let unchanged = match self {
            // Twins that differ only in case share one name here. Serve either.
            Self::Local(local) => {
                local.matches(&target, &stat, stamp) || local.twinned(path).await?
            }
            Self::Remote(remote) => remote.stamp(&target, &stat) == stamp,
        };
        if !unchanged {
            return Err(Error::Changed);
        }
        let file = File {
            volume: self.clone(),
            path: path.to_owned(),
            target,
            stamp: stamp.to_owned(),
            size: stat.size,
            reader,
        };
        Ok((file, stat.file_id))
    }
}

const CHUNK: usize = 256 << 10;

/// Sequential reads and seeks over `read_at`, one chunk ahead.
pub(crate) struct Ranged {
    handle: Arc<dyn Handle>,
    size: u64,
    position: u64,
    start: u64,
    buffer: Bytes,
    pending: Option<(u64, ReusableBoxFuture<'static, Result<Bytes, Error>>)>,
}

impl Ranged {
    fn new(handle: Arc<dyn Handle>, size: u64) -> Self {
        Self {
            handle,
            size,
            position: 0,
            start: 0,
            buffer: Bytes::new(),
            pending: None,
        }
    }
}

fn seek(position: u64, size: u64, to: SeekFrom) -> io::Result<u64> {
    match to {
        SeekFrom::Start(n) => Some(n),
        SeekFrom::End(n) => size.checked_add_signed(n),
        SeekFrom::Current(n) => position.checked_add_signed(n),
    }
    .ok_or_else(|| io::ErrorKind::InvalidInput.into())
}

impl AsyncRead for Ranged {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.position >= this.start && this.position - this.start < this.buffer.len() as u64
            {
                let at = (this.position - this.start) as usize;
                let n = buf.remaining().min(this.buffer.len() - at);
                buf.put_slice(&this.buffer[at..at + n]);
                this.position += n as u64;
                return Poll::Ready(Ok(()));
            }
            if this.position >= this.size || buf.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            let (at, bytes) = match &mut this.pending {
                Some((at, read)) => (*at, ready!(read.poll(cx))),
                None => {
                    let (handle, at) = (this.handle.clone(), this.position);
                    let len = CHUNK.min(usize::try_from(this.size - at).unwrap_or(CHUNK));
                    let read = ReusableBoxFuture::new(async move { handle.read_at(at, len).await });
                    this.pending = Some((at, read));
                    continue;
                }
            };
            this.pending = None;
            this.buffer = bytes?;
            this.start = at;
            if this.buffer.is_empty() {
                return Poll::Ready(Ok(()));
            }
        }
    }
}

impl AsyncSeek for Ranged {
    fn start_seek(self: Pin<&mut Self>, to: SeekFrom) -> io::Result<()> {
        let this = self.get_mut();
        this.position = seek(this.position, this.size, to)?;
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Poll::Ready(Ok(self.position))
    }
}

/// An async handle with random access.
pub(crate) enum Reader {
    Local(tokio::fs::File),
    Ranged(Ranged),
}

impl AsyncRead for Reader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Local(file) => Pin::new(file).poll_read(cx, buf),
            Self::Ranged(reader) => Pin::new(reader).poll_read(cx, buf),
        }
    }
}

impl AsyncSeek for Reader {
    fn start_seek(self: Pin<&mut Self>, to: SeekFrom) -> io::Result<()> {
        match self.get_mut() {
            Self::Local(file) => Pin::new(file).start_seek(to),
            Self::Ranged(reader) => Pin::new(reader).start_seek(to),
        }
    }

    fn poll_complete(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        match self.get_mut() {
            Self::Local(file) => Pin::new(file).poll_complete(cx),
            Self::Ranged(reader) => Pin::new(reader).poll_complete(cx),
        }
    }
}

/// A checked library file. Reads use the handle that passed the stamp check.
pub(crate) struct File {
    volume: Volume,
    path: PathBuf,
    target: PathBuf,
    stamp: String,
    size: u64,
    reader: Reader,
}

impl File {
    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    /// The resolved name. Compare it after a recheck and use it for extensions.
    pub(crate) fn target(&self) -> &Path {
        &self.target
    }

    /// FFmpeg and FFprobe input. Local files stay plain paths.
    pub(crate) async fn input(&self) -> Result<MediaInput, Error> {
        if matches!(self.reader, Reader::Local(_)) {
            return Ok(MediaInput::Path(self.target.clone()));
        }
        loopback::lease(self.volume.clone(), self.path.clone(), self.stamp.clone())
            .await
            .map(MediaInput::Url)
    }

    /// Convert the checked handle for a synchronous parser.
    pub(crate) async fn into_blocking(self) -> Blocking {
        match self.reader {
            Reader::Local(file) => Blocking::Local(file.into_std().await),
            Reader::Ranged(reader) => Blocking::Bridged(Bridge {
                stamp: self.stamp.into(),
                handle: reader.handle,
                size: reader.size,
                position: reader.position,
                runtime: tokio::runtime::Handle::current(),
            }),
        }
    }

    /// Another checked handle for a synchronous parser, at the start of the file.
    pub(crate) async fn blocking(&self) -> Result<Blocking, Error> {
        let file = self.volume.checked(&self.path, &self.stamp).await?;
        Ok(file.into_blocking().await)
    }

    /// Bytes from `start`, with concurrent read-ahead on network storage.
    pub(crate) async fn stream(
        self,
        start: u64,
        len: u64,
    ) -> io::Result<BoxStream<'static, io::Result<Bytes>>> {
        const AHEAD: u64 = 1 << 20;
        match self.reader {
            Reader::Ranged(reader) => {
                let end = start.saturating_add(len);
                let handle = reader.handle;
                let read = move |at: u64, n: u64| {
                    let handle = handle.clone();
                    async move {
                        let bytes = handle.read_at(at, n as usize).await?;
                        if bytes.len() as u64 != n {
                            return Err(io::ErrorKind::UnexpectedEof.into());
                        }
                        Ok(bytes)
                    }
                };
                // Players ask for the rest of a file only to look at its first
                // bytes, so nothing is read ahead until those are taken.
                let first = len.min(CHUNK as u64);
                let rest = stream::iter((start + first..end).step_by(AHEAD as usize));
                Ok(stream::iter((first > 0).then_some(start))
                    .then({
                        let read = read.clone();
                        move |at| read(at, first)
                    })
                    .chain(
                        rest.map(move |at| read(at, AHEAD.min(end - at)))
                            .buffered(4),
                    )
                    .boxed())
            }
            Reader::Local(mut file) => {
                file.seek(SeekFrom::Start(start)).await?;
                Ok(tokio_util::io::ReaderStream::with_capacity(file.take(len), 64 << 10).boxed())
            }
        }
    }
}

impl AsyncRead for File {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().reader).poll_read(cx, buf)
    }
}

impl AsyncSeek for File {
    fn start_seek(self: Pin<&mut Self>, to: SeekFrom) -> io::Result<()> {
        Pin::new(&mut self.get_mut().reader).start_seek(to)
    }

    fn poll_complete(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Pin::new(&mut self.get_mut().reader).poll_complete(cx)
    }
}

/// `read_at` for a synchronous parser. It blocks on the runtime.
pub(crate) struct Bridge {
    stamp: Arc<str>,
    handle: Arc<dyn Handle>,
    size: u64,
    position: u64,
    runtime: tokio::runtime::Handle,
}

/// A synchronous reader for tag, archive and image parsers. Use it only
/// inside `spawn_blocking`.
pub(crate) enum Blocking {
    Local(std::fs::File),
    Bridged(Bridge),
}

impl Read for Blocking {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let bridge = match self {
            Self::Local(file) => return file.read(buf),
            Self::Bridged(bridge) => bridge,
        };
        if bridge.position >= bridge.size || buf.is_empty() {
            return Ok(0);
        }
        // Parsers read a few bytes at a time, and each read of the share is a
        // round trip. Read whole blocks, which FFprobe has often fetched.
        let bytes = bridge.runtime.block_on(cache::block(
            bridge.handle.clone(),
            bridge.stamp.clone(),
            bridge.position / cache::BLOCK,
            bridge.size,
        ))?;
        let bytes = bytes
            .get((bridge.position % cache::BLOCK) as usize..)
            .unwrap_or_default();
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        bridge.position += n as u64;
        Ok(n)
    }
}

impl Seek for Blocking {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Local(file) => file.seek(to),
            Self::Bridged(bridge) => {
                bridge.position = seek(bridge.position, bridge.size, to)?;
                Ok(bridge.position)
            }
        }
    }
}

/// How FFmpeg opens a library file: a plain local path, or a private
/// loopback URL that stops working when the last clone drops.
#[derive(Clone)]
pub(crate) enum MediaInput {
    Path(PathBuf),
    Url(loopback::Lease),
}

/// Reads at any place of a file, also at the same time.
pub(crate) struct Random {
    handle: Arc<dyn Handle>,
    size: u64,
}

impl Random {
    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    /// `len` bytes, or fewer when the file ends before.
    pub(crate) async fn read(&self, offset: u64, len: usize) -> Result<Bytes, Error> {
        let len = self.size.saturating_sub(offset).min(len as u64) as usize;
        let bytes = self.handle.read_at(offset, len).await?;
        if bytes.len() != len {
            return Err(Error::Changed);
        }
        Ok(bytes)
    }
}

impl MediaInput {
    /// The value for `-protocol_whitelist`.
    pub(crate) fn protocols(&self) -> &'static str {
        match self {
            Self::Path(_) => "file",
            Self::Url(_) => "http,tcp",
        }
    }

    /// The plain path of a file on a share that also lies on this computer.
    /// FFmpeg opens a film with many tracks several times faster that way. It
    /// does not go on from the share when the folder fails, and nothing tells
    /// a failed read from a broken file. So this is for what can be made again
    /// from the address, never for a judgement about the file.
    pub(crate) async fn near(&self) -> Option<Self> {
        let Self::Url(lease) = self else {
            return None;
        };
        let Reader::Ranged(reader) = lease.file().await.ok()?.reader else {
            return None;
        };
        reader.handle.near().await.map(Self::Path)
    }

    /// Read a file of a share into memory, for programs that open it several
    /// times. A plain path stays: there the system keeps what was read.
    pub(crate) async fn hold(&self) -> Result<(), Error> {
        match self {
            Self::Url(lease) => lease.hold().await,
            Self::Path(_) => Ok(()),
        }
    }

    /// An error when the storage went away while a program read this, or the
    /// program never got at it. It cannot tell either from a broken file, so ask
    /// after it ran and before believing its answer.
    pub(crate) fn reached(&self) -> Result<(), Error> {
        match self {
            Self::Url(lease) if !lease.read() => {
                Err(Error::Unreachable(io::ErrorKind::ConnectionAborted.into()))
            }
            _ => Ok(()),
        }
    }

    /// For an answer that may be kept: an error, to try again later, when the
    /// storage went away or a read failed. What a program made of the file may
    /// then be only a part of it, which says nothing about the file.
    pub(crate) fn whole(&self) -> Result<(), Error> {
        self.reached()?;
        if self.unbroken() {
            Ok(())
        } else {
            Err(Error::Unreachable(io::ErrorKind::ConnectionAborted.into()))
        }
    }

    /// The same file, to read parts of it here.
    pub(crate) async fn random(&self) -> Result<Random, Error> {
        match self {
            Self::Url(lease) => {
                let file = lease.file().await?;
                match file.reader {
                    Reader::Ranged(reader) => Ok(Random {
                        handle: reader.handle,
                        size: file.size,
                    }),
                    Reader::Local(_) => Err(Error::Changed),
                }
            }
            Self::Path(path) => {
                let path = path.clone();
                tokio::task::spawn_blocking(move || {
                    // Opening a pipe would wait for its writer.
                    if !std::fs::metadata(&path)?.is_file() {
                        return Err(Error::Io(io::ErrorKind::Unsupported.into()));
                    }
                    let file = std::fs::File::open(path)?;
                    let size = file.metadata()?.len();
                    let handle = Arc::new(local::Pread(Arc::new(file)));
                    Ok(Random { handle, size })
                })
                .await
                .map_err(io::Error::other)?
            }
        }
    }

    /// Whether every read of a program succeeded. FFmpeg can end without an error
    /// after a file broke off, so its answer may be only a part.
    pub(crate) fn unbroken(&self) -> bool {
        !matches!(self, Self::Url(lease) if lease.failed())
    }
}

impl AsRef<OsStr> for MediaInput {
    fn as_ref(&self) -> &OsStr {
        match self {
            Self::Path(path) => path.as_os_str(),
            Self::Url(lease) => OsStr::new(lease.url()),
        }
    }
}

/// Parse a single HTTP byte range against a known size.
pub(crate) fn range(value: &str, size: u64) -> Option<(u64, u64)> {
    if size == 0 {
        return None;
    }
    let (a, b) = value.strip_prefix("bytes=")?.split_once('-')?;
    if a.is_empty() {
        let n = b.parse::<u64>().ok()?;
        return (n > 0).then_some((size.saturating_sub(n), size - 1));
    }
    let start = a.parse::<u64>().ok()?;
    let end = if b.is_empty() {
        size - 1
    } else {
        b.parse::<u64>().ok()?.min(size - 1)
    };
    (start <= end).then_some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_that_stays_open_is_never_an_old_one() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let volume = Volume::fixture(&root);
        let path = Path::new("kept.mkv");
        std::fs::write(root.join(path), b"first").unwrap();
        let first = stamp(&volume, path).await;
        let id = volume.owner().unwrap().0;
        let read = async |file: Option<Result<File, Error>>| {
            let mut text = String::new();
            file?.ok()?.read_to_string(&mut text).await.unwrap();
            Some(text)
        };
        assert!(Volume::still_open(id, path, &first).await.is_none());
        volume.handy(path, &first).await.unwrap();
        // The same path and stamp in another library is another file.
        let other = Volume::still_open(Uuid::now_v7(), path, &first).await;
        assert!(other.is_none());
        let again = Volume::still_open(id, path, &first).await;
        assert_eq!(read(again).await.as_deref(), Some("first"));

        // Another file of the same size and time takes its name.
        let time = std::fs::metadata(root.join(path)).unwrap().modified();
        std::fs::write(root.join("new"), b"other").unwrap();
        let new = std::fs::File::options()
            .write(true)
            .open(root.join("new"))
            .unwrap();
        new.set_modified(time.unwrap()).unwrap();
        std::fs::rename(root.join("new"), root.join(path)).unwrap();
        assert!(Volume::still_open(id, path, &first).await.is_none());
        assert!(matches!(
            volume.handy(path, &first).await,
            Err(Error::Changed)
        ));

        // The same for a file that is written to, and one that is gone.
        let second = stamp(&volume, path).await;
        volume.handy(path, &second).await.unwrap();
        std::fs::write(root.join(path), b"longer than before").unwrap();
        assert!(Volume::still_open(id, path, &second).await.is_none());
        let third = stamp(&volume, path).await;
        volume.handy(path, &third).await.unwrap();
        std::fs::remove_file(root.join(path)).unwrap();
        assert!(matches!(
            volume.handy(path, &third).await,
            Err(Error::NotFound(_))
        ));
    }

    #[test]
    fn bounded_ranges() {
        for (request, expected) in [
            ("bytes=1-3", Some((1, 3))),
            ("bytes=0-99", Some((0, 8))),
            ("bytes=-2", Some((7, 8))),
            ("bytes=5-", Some((5, 8))),
            ("bytes=-0", None),
            ("bytes=4-1", None),
            ("bytes=9-", None),
            ("bytes=0-1,4-5", None),
        ] {
            assert_eq!(range(request, 9), expected);
        }
        assert_eq!(range("bytes=0-", 0), None);
    }

    #[tokio::test]
    async fn opening_a_local_root_does_not_query_the_database() {
        let pool = sqlx::PgPool::connect_lazy("postgres://heya@127.0.0.1:9/none").unwrap();
        let root = Root {
            id: Uuid::nil(),
            library_id: Uuid::nil(),
            storage: Storage::Local,
            root_path: "/srv/media".into(),
            link_root: None,
            local_path: None,
        };
        assert!(Volume::open(&pool, &root, Purpose::Scan).await.is_ok());
    }

    async fn stamp(volume: &Volume, path: &Path) -> String {
        volume.stamp(path, &volume.stat(path).await.unwrap())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn checked_network_reads_seek_reject_changes_and_serve_ranges() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let data: Vec<u8> = (0..5 * CHUNK + 17).map(|n| (n % 251) as u8).collect();
        std::fs::write(root.join("a.mkv"), &data).unwrap();
        let volume = Volume::fixture(&root);
        let path = Path::new("a.mkv");
        let stamp = stamp(&volume, path).await;
        let mut file = volume.checked(path, &stamp).await.unwrap();
        let mut all = Vec::new();
        file.read_to_end(&mut all).await.unwrap();
        assert_eq!((all == data, file.size()), (true, data.len() as u64));
        file.seek(SeekFrom::Start(CHUNK as u64 - 3)).await.unwrap();
        let mut window = [0; 9];
        file.read_exact(&mut window).await.unwrap();
        assert_eq!(window, data[CHUNK - 3..CHUNK + 6]);
        let mut blocking = file.blocking().await.unwrap();
        let tail = tokio::task::spawn_blocking(move || {
            let mut tail = Vec::new();
            blocking.seek(SeekFrom::End(-20)).unwrap();
            blocking.read_to_end(&mut tail).unwrap();
            tail
        })
        .await
        .unwrap();
        assert_eq!(tail, data[data.len() - 20..]);
        let input = file.input().await.unwrap();
        assert_eq!(input.protocols(), "http,tcp");
        let url = AsRef::<OsStr>::as_ref(&input).to_str().unwrap().to_owned();
        assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/a.mkv"));
        let response = reqwest::Client::new()
            .get(&url)
            .header("range", "bytes=10-19")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 206);
        assert_eq!(response.bytes().await.unwrap(), data[10..20]);
        assert!(input.unbroken());
        let later = file.input().await.unwrap();
        let parts: Vec<_> = file
            .stream(5, (1 << 20) + 100)
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<io::Result<_>>()
            .unwrap();
        assert_eq!(parts.concat(), data[5..(1 << 20) + 105]);
        drop(input);
        let gone = reqwest::get(&url).await.unwrap();
        assert_eq!(gone.status(), 404);
        std::fs::write(root.join("a.mkv"), b"changed").unwrap();
        // Not an outage, but FFmpeg may have seen only the first part.
        let url = AsRef::<OsStr>::as_ref(&later).to_str().unwrap().to_owned();
        assert_eq!(reqwest::get(&url).await.unwrap().status(), 404);
        assert!(later.reached().is_ok() && !later.unbroken());
        assert!(unreachable(&later.whole().unwrap_err().into()));
        assert!(matches!(
            volume.checked(path, &stamp).await,
            Err(Error::Changed)
        ));
        assert!(matches!(
            volume.checked(Path::new("b.mkv"), &stamp).await,
            Err(Error::NotFound(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_links_stay_inside_the_allowed_roots() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_path = outside.path().canonicalize().unwrap();
        std::fs::write(outside_path.join("b.mkv"), b"b").unwrap();
        std::os::unix::fs::symlink(outside_path.join("b.mkv"), root.join("b.mkv")).unwrap();
        let root_text = root.to_str().unwrap();
        let volume = Volume::local(root_text, None);
        let path = Path::new("b.mkv");
        assert!(matches!(
            volume.checked(path, "").await,
            Err(Error::Outside)
        ));
        let linked = Volume::local(root_text, outside_path.to_str());
        let target = outside_path.join("b.mkv");
        let stat = linked.stat(Path::new("")).await.unwrap();
        assert_eq!(stat.kind, Kind::Directory);
        let meta = std::fs::metadata(&target).unwrap();
        let stamp = linked.stamp(&target, &local::stat(&meta).unwrap());
        let file = linked.checked(path, &stamp).await.unwrap();
        assert_eq!(file.target(), target);
        assert!(matches!(file.input().await.unwrap(), MediaInput::Path(p) if p == target));
    }
}
