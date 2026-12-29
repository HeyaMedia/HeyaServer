//! Network storage is scanned one top folder at a time, so a scan keeps its
//! place over restarts. A settled folder is saved and not listed again by the
//! same job. No folder marks a file missing: it records candidates, and the end
//! of the scan decides about them all.
use std::{collections::HashMap, path::Path};

use anyhow::{Result, ensure};
use serde::Serialize;
use sqlx::{Connection, PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::*;
/// How many folders the last scan found media in and took none of it from.
pub async fn absent_count(db: impl sqlx::PgExecutor<'_>, library_id: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT count(*) FROM scan_checkpoints c JOIN library_paths p ON p.id=c.library_path_id
         WHERE p.library_id=$1 AND c.skip_reason='not_in_library'",
    )
    .bind(library_id)
    .fetch_one(db)
    .await
}

pub async fn look(volume: &Volume, path: &str) -> Result<Option<volume::Stat>> {
    let found = match volume.stat(Path::new(path)).await {
        Ok(stat) => Some(stat),
        Err(volume::Error::NotFound(_)) => None,
        Err(error) => return Err(error.into()),
    };
    #[cfg(any(test, feature = "testing"))]
    if let Some(then) = AFTER_LOOK.take() {
        then();
    }
    Ok(found)
}

/// Which of these candidates, files whose exact name no listing had, are gone:
/// those, and those that are still there, each in the order given. `stopped`
/// ends the looking.
///
/// A share that does not tell capitals apart answers the name of a candidate
/// with the other file of a pair such as "In The Room" and "in the Room". So it
/// is gone too if what answers is not the version saved of it, and is the
/// version saved of a file whose path differs only in capitals. A file that
/// merely changed, and one of a pair that only cannot be opened, are not.
pub async fn gone(
    conn: &mut PgConnection,
    volume: &Volume,
    candidates: Vec<(Uuid, String)>,
    stopped: impl Fn() -> bool,
) -> Result<(Vec<Uuid>, Vec<Uuid>)> {
    let mut looked = Vec::with_capacity(candidates.len());
    for (id, path) in candidates {
        ensure!(!stopped(), "library scan cancelled");
        let stat = look(volume, &path).await?;
        looked.push((id, path, stat));
    }
    // One search for all that answered: it reads every path of the root once.
    let answered: Vec<Uuid> = looked
        .iter()
        .filter(|(_, _, stat)| stat.is_some())
        .map(|(id, _, _)| *id)
        .collect();
    let mut twins = HashMap::<Uuid, Vec<(String, String, String)>>::new();
    if !answered.is_empty() {
        let rows: Vec<(Uuid, String, String, String)> = sqlx::query_as(
            "SELECT f.id,f.content_stamp,t.path,t.content_stamp FROM library_files f
             JOIN library_files t ON t.library_path_id=f.library_path_id AND t.id<>f.id
                 AND lower(t.path)=lower(f.path)
             WHERE f.id=ANY($1)",
        )
        .bind(&answered)
        .fetch_all(conn)
        .await?;
        for (id, own, twin, saved) in rows {
            twins.entry(id).or_default().push((own, twin, saved));
        }
    }
    let (mut gone, mut found) = (Vec::new(), Vec::new());
    for (id, path, stat) in looked {
        let other = stat.is_none_or(|stat| {
            twins.get(&id).is_some_and(|twins| {
                twins.iter().any(|(own, twin, saved)| {
                    volume.stamp(Path::new(&path), &stat) != *own
                        && volume.stamp(Path::new(twin), &stat) == *saved
                })
            })
        });
        if other {
            gone.push(id);
        } else {
            found.push(id);
        }
    }
    Ok((gone, found))
}

// What a test does to the storage right after the next look at it.
#[cfg(any(test, feature = "testing"))]
thread_local! {
    pub static AFTER_LOOK: std::cell::Cell<Option<Box<dyn FnOnce()>>> = Default::default();
}

/// Asks the storage, so never call it inside a transaction that holds a lock.
pub async fn root_identity(volume: &Volume) -> Result<String> {
    Ok(volume::answered(volume.identity()).await??.stable)
}

pub async fn same_root(conn: &mut PgConnection, path_id: Uuid, volume: &Volume) -> Result<()> {
    let identity = root_identity(volume).await?;
    inventory::check_root_identity(conn, path_id, &identity).await
}

/// Mark files missing. Their records, matches, ratings and plays stay.
pub async fn mark(
    tx: &mut Transaction<'_, Postgres>,
    library_id: Uuid,
    path_id: Uuid,
    ids: &[Uuid],
) -> Result<()> {
    crate::library::lock_live(tx, library_id).await?;
    // Asked before any link changes.
    let items = catalog::items_of(tx, library_id, ids).await?;
    retire(tx, ids).await?;
    sqlx::query(
        "UPDATE library_files SET primary_file_id=NULL
         WHERE primary_file_id=ANY($1) AND library_path_id=$2",
    )
    .bind(ids)
    .bind(path_id)
    .execute(&mut **tx)
    .await?;
    catalog::reconcile_availability(tx, library_id, &items).await?;
    // Kept for a day, so that many small losses count together.
    sqlx::query("UPDATE scan_missing SET reason='marked',found_at=now() WHERE file_id=ANY($1)")
        .bind(ids)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// One file that was not found and waits for an administrator.
#[derive(Serialize, schemars::JsonSchema, sqlx::FromRow)]
#[schemars(rename = "HeldFile")]
pub struct HeldFile {
    path: String,
    /// `over_limit`: many titles are gone at once. `folder_empty`: their folder is
    /// there and shows nothing. `held`: an earlier version kept it.
    reason: String,
    found_at: crate::Timestamp,
}

pub const HELD: &str = "FROM scan_missing m JOIN library_files f ON f.id=m.file_id
    WHERE f.library_id=$1 AND m.reason IN ('held','over_limit','folder_empty') AND f.status<>'missing'";

/// Files that were not found and are not hidden: they wait for an answer, for
/// their folder, or until a new file beside them was read.
pub async fn waiting(db: impl sqlx::PgExecutor<'_>, library_id: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT count(*) FROM scan_missing m JOIN library_files f ON f.id=m.file_id
         WHERE f.library_id=$1 AND m.reason<>'marked' AND f.status<>'missing'",
    )
    .bind(library_id)
    .fetch_one(db)
    .await
}

#[derive(Serialize, schemars::JsonSchema, sqlx::FromRow)]
#[schemars(rename = "HeldFolder")]
pub struct HeldFolder {
    /// The top folder, or the file name of a file in the root.
    folder: String,
    files: i64,
}

#[derive(Serialize, schemars::JsonSchema)]
#[schemars(rename = "HeldFiles")]
pub struct Held {
    total: i64,
    /// When the newest of them was found. Send it back with `total` to confirm.
    as_of: Option<crate::Timestamp>,
    /// Every top folder, most files first.
    folders: Vec<HeldFolder>,
    /// One page of the files.
    files: Vec<HeldFile>,
}

pub async fn held(pool: &PgPool, library_id: Uuid, limit: i64, offset: i64) -> Result<Held> {
    let mut tx = pool.begin().await?;
    // One view, so that the total, the folders and the time belong together.
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *tx)
        .await?;
    let (total, as_of) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT count(*),max(m.found_at) {HELD}"
    )))
    .bind(library_id)
    .fetch_one(&mut *tx)
    .await?;
    let folders = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT split_part(f.path,'/',1) AS folder,count(*) AS files {HELD}
         GROUP BY 1 ORDER BY 2 DESC,1"
    )))
    .bind(library_id)
    .fetch_all(&mut *tx)
    .await?;
    let files = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT f.path,m.reason,m.found_at {HELD} ORDER BY f.path LIMIT $2 OFFSET $3"
    )))
    .bind(library_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(&mut *tx)
    .await?;
    Ok(Held {
        total,
        as_of,
        folders,
        files,
    })
}

#[derive(Default, Serialize, schemars::JsonSchema)]
#[schemars(rename = "HeldFilesConfirmed")]
pub struct Confirmation {
    /// Marked missing now.
    pub marked: usize,
    /// Found again, so no longer held.
    found: usize,
}

pub enum Refused {
    /// A scan holds the library.
    Busy,
    /// Not the list the administrator saw.
    Changed,
    /// The storage did not answer for a folder or a file of the list.
    Unreadable,
}

/// Folders and files inside a library that the last scan did not read: they did
/// not open, or the storage does not keep their name apart from another one.
/// The rest was read, and what is saved under them stays as it was.
#[derive(Serialize, schemars::JsonSchema)]
#[schemars(rename = "UnreadPaths")]
pub struct Unread {
    total: i64,
    /// At most 500, in name order.
    paths: Vec<UnreadPath>,
}

#[derive(Serialize, schemars::JsonSchema, sqlx::FromRow)]
pub struct UnreadPath {
    path: String,
    /// `unopenable`; `case_collision` for a name that the storage does not keep
    /// apart from another one in the same folder; or `not_in_library` for a
    /// folder with media on the storage and none of it in the library.
    reason: String,
}

const UNREAD: &str = "FROM scan_checkpoints c JOIN library_paths p ON p.id=c.library_path_id
    WHERE p.library_id=$1 AND c.skip_reason IN ('unopenable','case_collision')";

pub async fn unread(pool: &PgPool, library_id: Uuid) -> Result<Unread> {
    let paths = sqlx::query_as(
        "SELECT c.relative_path path,c.skip_reason reason
         FROM scan_checkpoints c JOIN library_paths p ON p.id=c.library_path_id
         WHERE p.library_id=$1
           AND c.skip_reason IN ('unopenable','case_collision','not_in_library')
         ORDER BY c.skip_reason<>'not_in_library',1 LIMIT 500",
    )
    .bind(library_id)
    .fetch_all(pool)
    .await?;
    Ok(Unread {
        total: unread_count(pool, library_id).await? + absent_count(pool, library_id).await?,
        paths,
    })
}

pub async fn unread_count(db: impl sqlx::PgExecutor<'_>, library_id: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) {UNREAD}")))
        .bind(library_id)
        .fetch_one(db)
        .await
}

/// An administrator's answer to the held files they were shown: those found up
/// to `as_of`, `total` of them. Asks the storage for each once more and marks
/// those that are not there.
pub async fn confirm(
    pool: &PgPool,
    library_id: Uuid,
    as_of: crate::Timestamp,
    total: i64,
) -> Result<Result<Confirmation, Refused>> {
    let sqlx::Either::Left(mut guard) = crate::library::scan_lock(library_id)
        .try_acquire(pool.acquire().await?)
        .await?
    else {
        return Ok(Err(Refused::Busy));
    };
    let conn: &mut PgConnection = &mut guard;
    let now: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) {HELD} AND m.found_at<=$2"
    )))
    .bind(library_id)
    .bind(as_of)
    .fetch_one(&mut *conn)
    .await?;
    if now != total {
        guard.release_now().await?;
        return Ok(Err(Refused::Changed));
    }
    let mut result = Confirmation::default();
    for root in Root::for_library(&mut *conn, library_id).await? {
        let rows: Vec<(Uuid, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT f.id,f.path {HELD} AND m.library_path_id=$2 AND m.found_at<=$3"
        )))
        .bind(library_id)
        .bind(root.id)
        .bind(as_of)
        .fetch_all(&mut *conn)
        .await?;
        if rows.is_empty() {
            continue;
        }
        let looked = async {
            let volume = volume::open(pool, &root, volume::Purpose::Scan).await?;
            same_root(&mut *conn, root.id, &volume).await?;
            let (gone, found) = self::gone(&mut *conn, &volume, rows, || false).await?;
            // After the looks above, and before the library is locked.
            let identity = root_identity(&volume).await?;
            anyhow::Ok((gone, found, identity))
        }
        .await;
        let (gone, found, identity) = match looked {
            Ok(looked) => looked,
            Err(error) if error.is::<sqlx::Error>() => return Err(error),
            Err(error) => {
                tracing::warn!(%library_id, "cannot check held files: {error:#}");
                guard.release_now().await?;
                return Ok(Err(Refused::Unreadable));
            }
        };
        let mut tx = conn.begin().await?;
        sqlx::query("DELETE FROM scan_missing WHERE file_id=ANY($1)")
            .bind(&found)
            .execute(&mut *tx)
            .await?;
        if !gone.is_empty() {
            mark(&mut tx, library_id, root.id, &gone).await?;
            // Answered, so these do not count towards the next question.
            sqlx::query("DELETE FROM scan_missing WHERE file_id=ANY($1)")
                .bind(&gone)
                .execute(&mut *tx)
                .await?;
        }
        inventory::check_root_identity(&mut tx, root.id, &identity).await?;
        tx.commit().await?;
        result.marked += gone.len();
        result.found += found.len();
    }
    guard.release_now().await?;
    Ok(Ok(result))
}

#[cfg(test)]
mod tests {

    use super::*;

    /// A share that answers a name in any capitals with the one file it has.
    /// A file's size is its version.
    struct Folding(Vec<(&'static str, u64)>);

    impl volume::Remote for Folding {
        fn list<'a>(
            &'a self,
            _: &'a Path,
        ) -> futures_util::future::BoxFuture<'a, Result<Vec<volume::Entry>, volume::Error>>
        {
            unreachable!()
        }

        fn stat<'a>(
            &'a self,
            path: &'a Path,
        ) -> futures_util::future::BoxFuture<'a, Result<volume::Stat, volume::Error>> {
            let asked = path.to_str().unwrap().to_lowercase();
            let found = self.0.iter().find(|f| f.0.to_lowercase() == asked);
            Box::pin(async move {
                let Some(&(_, size)) = found else {
                    return Err(volume::Error::NotFound(std::io::ErrorKind::NotFound.into()));
                };
                Ok(volume::Stat {
                    kind: volume::Kind::File,
                    size,
                    modified_ns: 0,
                    changed_ns: None,
                    created_ns: None,
                    arrived_ns: None,
                    file_id: None,
                    device: None,
                })
            })
        }

        fn open<'a>(
            &'a self,
            _: &'a Path,
        ) -> futures_util::future::BoxFuture<'a, Result<volume::Opened, volume::Error>> {
            unreachable!()
        }

        fn stamp(&self, _: &Path, stat: &volume::Stat) -> String {
            stat.size.to_string()
        }

        fn object_key(&self, _: &volume::Stat) -> Option<String> {
            unreachable!()
        }

        fn identity(
            &self,
        ) -> futures_util::future::BoxFuture<'_, Result<volume::Identity, volume::Error>> {
            unreachable!()
        }
    }

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn a_name_that_another_file_answers_is_gone() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("scan_capitals_test").await;
        crate::db::migrate(&pool).await?;
        let mut conn = pool.acquire().await?;
        let (library, root) = (Uuid::now_v7(), Uuid::now_v7());
        sqlx::query("INSERT INTO libraries (id,name,kind) VALUES($1,'Capitals','music')")
            .bind(library)
            .execute(&mut *conn)
            .await?;
        sqlx::query("INSERT INTO library_paths (id,library_id,path) VALUES($1,$2,'/music')")
            .bind(root)
            .bind(library)
            .execute(&mut *conn)
            .await?;
        // The share has the lower spelling of the pair, a changed file and a
        // pair that it lists both of but answers with one.
        let volume = Volume::Remote(std::sync::Arc::new(Folding(vec![
            ("Band/01 - Loud in the Room.flac", 22),
            ("Band/02 - Changed.flac", 31),
        ])));
        let mut asked = Vec::new();
        for (path, saved) in [
            ("Band/01 - Loud In The Room.flac", "4"),
            ("Band/01 - Loud in the Room.flac", "22"),
            ("Band/02 - Changed.flac", "30"),
            ("Band/03 - Deleted.flac", "5"),
        ] {
            let id = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO library_files
                     (id,library_id,library_path_id,path,size_bytes,modified_at,class,content_stamp)
                 VALUES($1,$2,$3,$4,1,now(),'primary',$5)",
            )
            .bind(id)
            .bind(library)
            .bind(root)
            .bind(path)
            .bind(saved)
            .execute(&mut *conn)
            .await?;
            asked.push((id, path.to_owned()));
        }
        let ids: Vec<Uuid> = asked.iter().map(|(id, _)| *id).collect();
        // All at once: each is judged against its own pair only.
        let (gone, found) = super::gone(&mut conn, &volume, asked, || false).await?;
        assert_eq!(gone, [ids[0], ids[3]]);
        assert_eq!(found, [ids[1], ids[2]]);
        Ok(())
    }
}
