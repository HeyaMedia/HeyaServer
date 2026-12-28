//! Library storage. Every read of a library file goes through a volume.
//! Heya's own files live in `crate::storage`, never here.
//!
//! The crate `heya-files` reads the folders. This module opens the ones that
//! the database knows.
pub(crate) mod paths;
pub(crate) mod pulse;

use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use futures_util::future::BoxFuture;
use sqlx::PgExecutor;
use uuid::Uuid;

#[cfg(unix)]
pub(crate) use heya_files::write;
pub(crate) use heya_files::{
    Blocking, Entry, Error, File, Kind, MediaInput, Purpose, Random, Remote, Stat, Volume, Walked,
    answered, changed,
    mirror::{PROVEN, forget, last_proof},
    portable_key, portable_stamp, range, unreachable,
};
#[cfg(test)]
pub(crate) use heya_files::{Handle, Identity, Opened};
use heya_files::{Share, mirror};

use crate::smb;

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
    let share = unasked(conn, root, purpose).await?;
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
    share: Share,
    pool: sqlx::PgPool,
    root: Root,
}

impl mirror::Prepare for Ready {
    fn ready(&self) -> BoxFuture<'_, Result<Arc<dyn Remote>, Error>> {
        Box::pin(async move {
            let mut conn = self.pool.acquire().await.map_err(database)?;
            let mut share = self.share.clone();
            reconcile(&mut share, &mut conn, &self.root).await?;
            Ok(Arc::new(share) as Arc<dyn Remote>)
        })
    }
}

/// The saved versions of the files of one folder.
struct Saved {
    pool: sqlx::PgPool,
    path_id: Uuid,
}

fn witness((path, content_stamp, object_key): (String, String, String)) -> mirror::Witness {
    mirror::Witness {
        path,
        content_stamp,
        object_key,
    }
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
            .map(|rows| rows.into_iter().map(witness).collect())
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
    .map(|rows| rows.into_iter().map(witness).collect())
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

/// The folder of a share, by the saved address and credentials. The share is
/// not asked yet.
async fn unasked(
    conn: &mut sqlx::PgConnection,
    root: &Root,
    purpose: Purpose,
) -> Result<Share, Error> {
    let server = smb::load_path(conn, root.library_id, root.id, &root.root_path)
        .await
        .map_err(io::Error::other)?
        .ok_or_else(|| Error::NotFound(io::ErrorKind::NotFound.into()))?;
    Ok(Share::new(&server, &root.root_path, purpose))
}

async fn share(
    conn: &mut sqlx::PgConnection,
    root: &Root,
    purpose: Purpose,
) -> Result<Share, Error> {
    let mut share = unasked(conn, root, purpose).await?;
    reconcile(&mut share, conn, root).await?;
    Ok(share)
}

/// Give the share what the last scan saved, to know its files again.
async fn reconcile(
    share: &mut Share,
    conn: &mut sqlx::PgConnection,
    root: &Root,
) -> Result<(), Error> {
    let saved = sqlx::query_scalar(
        "SELECT value FROM libraries_config WHERE library_path_id=$1 AND key='scan_root_identity'",
    )
    .bind(root.id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(database)?;
    let files = async {
        sqlx::query_as(
            "SELECT f.path,f.content_stamp,d.value FROM library_files f
             JOIN library_files_details d ON d.file_id=f.id AND d.key='object_key' AND d.ordinal=0
             WHERE f.library_path_id=$1 AND f.class='primary' AND f.status='ok' AND NOT f.rescan_needed
             ORDER BY f.id LIMIT 10",
        )
        .bind(root.id)
        .fetch_all(conn)
        .await
        .map(|rows| rows.into_iter().map(witness).collect())
        .map_err(database)
    };
    share.reconcile_device(saved, files).await
}

/// SMB roots load the configuration and credential for their own path.
/// Scan connections are independent of playback connections.
pub(crate) async fn open<'a>(
    db: impl Into<Access<'a>>,
    root: &Root,
    purpose: Purpose,
) -> Result<Volume, Error> {
    let db = db.into();
    let pool = match &db {
        Access::Pool(pool) => Some(*pool),
        Access::Connection(_) => None,
    };
    pulse::check(pool, root)?;
    match db {
        Access::Pool(pool) if root.local_path.is_some() && root.storage == Storage::Smb => {
            let mut conn = pool.acquire().await.map_err(database)?;
            if let Some(mirror) = mirror(pool, &mut conn, root, purpose, false).await? {
                return Ok(Volume::Remote(Arc::new(mirror)));
            }
            direct(Access::Connection(&mut conn), root, purpose).await
        }
        // Without a pool nothing can be looked up later, so the share is
        // read.
        db => direct(db, root, purpose).await,
    }
}

/// For a scan of the whole folder. It proves a local side anew, keeps to
/// one side, and knows what the last scan saved there.
pub(crate) async fn open_for_scan(
    pool: &sqlx::PgPool,
    conn: &mut sqlx::PgConnection,
    root: &Root,
) -> Result<Volume, Error> {
    pulse::check(Some(pool), root)?;
    if root.local_path.is_some()
        && root.storage == Storage::Smb
        && let Some(mirror) = mirror(pool, conn, root, Purpose::Scan, true).await?
    {
        return Ok(Volume::Remote(Arc::new(mirror)));
    }
    direct(Access::Connection(conn), root, Purpose::Scan).await
}

async fn direct(db: Access<'_>, root: &Root, purpose: Purpose) -> Result<Volume, Error> {
    match root.storage {
        Storage::Local => Ok(Volume::local(&root.root_path, root.link_root.as_deref())),
        Storage::Smb => {
            let mut borrowed;
            let conn = match db {
                Access::Connection(conn) => conn,
                Access::Pool(pool) => {
                    borrowed = pool.acquire().await.map_err(io::Error::other)?;
                    &mut *borrowed
                }
            };
            Ok(Volume::Remote(Arc::new(share(conn, root, purpose).await?)))
        }
    }
}

pub(crate) async fn for_path(
    db: &sqlx::PgPool,
    path_id: Uuid,
    purpose: Purpose,
) -> Result<Volume, Error> {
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
    open(db, &root, purpose).await
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(open(&pool, &root, Purpose::Scan).await.is_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs FFmpeg"]
    async fn the_ends_of_a_song_are_read_from_a_share() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        // The first two are read whole at once, the last one by its two ends.
        for (name, seconds) in [("a.mp3", 40), ("short.m4a", 136), ("long.m4a", 180)] {
            let mut ffmpeg = std::process::Command::new("ffmpeg");
            ffmpeg.args(["-v", "error", "-f", "lavfi", "-i"]);
            ffmpeg.arg(format!("sine=frequency=440:duration={seconds},volume=4"));
            let path = root.join(name);
            assert!(ffmpeg.arg(&path).status().unwrap().success());
            let volume = Volume::fixture(&root);
            let stat = volume.stat(Path::new(name)).await.unwrap();
            let stamp = volume.stamp(&root.join(name), &stat);
            let file = volume.checked(Path::new(name), &stamp).await.unwrap();
            let input = file.input().await.unwrap();
            let container = if name == "a.mp3" {
                "mp3"
            } else {
                "mov,mp4,m4a"
            };
            let found = crate::sonic::ends::read(&input, Some(seconds * 1000), Some(container));
            let found = found.await.unwrap().expect("the edges of the song");
            let (_, end) = found.edges.sound_ms.unwrap();
            assert!(
                (i64::from(end) - seconds * 1000).abs() < 300,
                "{name} {end}"
            );
        }
    }
}
