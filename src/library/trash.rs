//! Files that nobody wants, moved aside within their own library folder.
//!
//! They lie in `.heya-trash/<removal>/<old path>`. A name with a dot is passed
//! over by the scan and the watcher, and a move within the folder neither
//! copies data nor needs room. The rows of the files stay and count as missing,
//! so the plays, marks and playlists of their titles stay as well. Heya
//! deletes nothing from the trash by itself, only when an administrator has seen
//! the list and confirms it.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use anyhow::Result;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    Scan, request_job,
    scan::mark_missing,
    volume::{
        self, Root, paths,
        write::{self, Seen},
    },
};
use crate::{
    Timestamp,
    db::{By, audit_by},
};

pub const FOLDER: &str = ".heya-trash";
/// So many files at once, that a mistake does not empty a library.
pub const MOST: usize = 5_000;
/// The days after which the list calls a removal old.
pub const DAYS: i32 = 30;

/// Where a file lies in the trash.
fn place(removal: Uuid, path: &str) -> PathBuf {
    Path::new(FOLDER).join(removal.to_string()).join(path)
}

#[derive(Clone, sqlx::FromRow)]
pub struct Planned {
    pub id: Uuid,
    pub library_id: Uuid,
    pub library_path_id: Uuid,
    pub path: String,
    pub class: String,
    pub size_bytes: i64,
    modified_us: i64,
}

impl Planned {
    fn seen(&self) -> Seen {
        Seen {
            size: self.size_bytes as u64,
            modified_us: self.modified_us,
        }
    }
}

/// A title that these files play.
#[derive(serde::Serialize, schemars::JsonSchema, sqlx::FromRow)]
#[schemars(rename = "TrashTitle")]
pub struct Title {
    id: Uuid,
    kind: String,
    title: String,
    /// Plays by all accounts.
    plays: i64,
    /// Accounts that love or like it.
    loved: i64,
    /// Playlists and lists that hold it.
    playlists: i64,
    /// Another file of it stays, so it can still be played.
    stays: bool,
}

/// The files that go with these items and files. Subtitles, lyrics and extras
/// go with their file, and the pictures and details of a folder go when no
/// media file stays in it.
pub async fn plan(pool: &PgPool, items: &[Uuid], files: &[Uuid]) -> Result<Vec<Planned>> {
    Ok(sqlx::query_as(
        "WITH RECURSIVE tree(id) AS (
             SELECT id FROM entities WHERE id=ANY($1)
             UNION SELECT e.id FROM entities e JOIN tree ON e.parent_id=tree.id),
         chosen AS MATERIALIZED (
             SELECT DISTINCT f.id,f.library_path_id,f.path FROM library_files f
             JOIN libraries l ON l.id=f.library_id AND l.removed_at IS NULL
             WHERE f.status<>'missing' AND f.class='primary'
               AND (f.id=ANY($2) OR f.id IN (SELECT m.file_id FROM entity_files m
                                             JOIN tree ON tree.id=m.entity_id))),
         -- Every folder above a chosen file, but not the library folder itself.
         above AS (
             SELECT DISTINCT c.library_path_id,array_to_string(p.parts[1:n],'/') COLLATE \"C\" AS folder
             FROM chosen c CROSS JOIN LATERAL (SELECT string_to_array(c.path,'/') AS parts) p
             CROSS JOIN LATERAL generate_series(1,cardinality(p.parts)-1) n),
         emptied AS MATERIALIZED (
             SELECT a.* FROM above a WHERE NOT EXISTS (SELECT FROM library_files r
                 WHERE r.library_path_id=a.library_path_id AND r.path>a.folder||'/'
                   AND r.path<a.folder||'0' AND r.class='primary' AND r.status<>'missing'
                   AND r.id NOT IN (SELECT id FROM chosen))),
         ids AS (
             SELECT id FROM chosen
             UNION SELECT s.id FROM library_files s JOIN chosen c ON c.id=s.primary_file_id
             UNION SELECT s.id FROM emptied a JOIN library_files s
                 ON s.library_path_id=a.library_path_id AND s.path>a.folder||'/'
                AND s.path<a.folder||'0')
         SELECT f.id,f.library_id,f.library_path_id,f.path,f.class,f.size_bytes,
             (extract(epoch FROM f.modified_at)*1000000)::bigint AS modified_us
         FROM ids JOIN library_files f USING (id) WHERE f.status<>'missing'
         ORDER BY f.library_path_id,f.path",
    )
    .bind(items)
    .bind(files)
    .fetch_all(pool)
    .await?)
}

/// What the accounts have done with the titles of these files.
pub async fn titles(pool: &PgPool, files: &[Planned]) -> Result<Vec<Title>> {
    let ids: Vec<Uuid> = files.iter().map(|file| file.id).collect();
    Ok(sqlx::query_as(
        "WITH files AS MATERIALIZED (SELECT unnest($1::uuid[]) AS id),
         played AS MATERIALIZED (
             SELECT DISTINCT m.entity_id AS id FROM files JOIN entity_files m ON m.file_id=files.id)
         SELECT e.id,e.kind,e.display_title AS title,
             (SELECT coalesce(sum(p.play_count),0)::bigint FROM account_items p
              WHERE p.position_unit IS NOT NULL AND p.entity_id=e.id) AS plays,
             (SELECT count(DISTINCT l.account_id) FROM list_items i JOIN lists l ON i.origin='saved' AND l.origin='saved' AND l.id=i.list_id
              WHERE i.entity_id=e.id AND l.type IN ('loved','liked')) AS loved,
             (SELECT count(DISTINCT l.id) FROM list_items i JOIN lists l ON i.origin='saved' AND l.origin='saved' AND l.id=i.list_id
              WHERE i.entity_id=e.id AND l.type IN ('playlist','list','saved')) AS playlists,
             EXISTS (SELECT FROM entity_files m JOIN library_files f ON f.id=m.file_id
                 WHERE m.entity_id=e.id AND f.status<>'missing'
                   AND f.id NOT IN (SELECT id FROM files)) AS stays
         FROM played JOIN entities e USING (id) ORDER BY e.display_title,e.id",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?)
}

/// Why nothing can be moved in a library folder now.
#[derive(serde::Serialize, schemars::JsonSchema)]
#[schemars(rename = "TrashBlocked")]
pub struct Blocked {
    pub library_path_id: Uuid,
    pub reason: String,
}

/// The local folder of each library folder, or why it cannot be written to.
pub async fn folders(
    pool: &PgPool,
    files: &[Planned],
) -> Result<(BTreeMap<Uuid, PathBuf>, Vec<Blocked>)> {
    let libraries: BTreeSet<Uuid> = files.iter().map(|file| file.library_id).collect();
    let wanted: BTreeSet<Uuid> = files.iter().map(|file| file.library_path_id).collect();
    let (mut open, mut blocked) = (BTreeMap::new(), Vec::new());
    for library in libraries {
        for root in Root::for_library(pool, library).await? {
            if !wanted.contains(&root.id) {
                continue;
            }
            match volume::writable(pool, &root).await? {
                Ok(folder) => {
                    open.insert(root.id, folder);
                }
                Err(reason) => blocked.push(Blocked {
                    library_path_id: root.id,
                    reason,
                }),
            }
        }
    }
    Ok((open, blocked))
}

/// A file that stayed where it was.
#[derive(serde::Serialize, schemars::JsonSchema)]
#[schemars(rename = "TrashFailure")]
pub struct Failure {
    path: String,
    reason: String,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
#[schemars(rename = "TrashResult")]
pub struct Outcome {
    /// Names the removal, to put it back.
    pub id: Uuid,
    pub files: u64,
    pub failed: Vec<Failure>,
}

/// Move these files into the trash. The caller has shown them, and `folders`
/// says where they can be moved.
pub async fn remove(
    pool: &PgPool,
    by: Uuid,
    files: Vec<Planned>,
    folders: &BTreeMap<Uuid, PathBuf>,
) -> Result<Outcome> {
    crate::runtime::keeps_files()?;
    let removal = Uuid::now_v7();
    let mut outcome = Outcome {
        id: removal,
        files: 0,
        failed: Vec::new(),
    };
    let mut groups = BTreeMap::<(Uuid, Uuid), Vec<Planned>>::new();
    for file in files {
        let key = (file.library_id, file.library_path_id);
        groups.entry(key).or_default().push(file);
    }
    for ((library, path_id), files) in groups {
        let Some(root) = folders.get(&path_id).cloned() else {
            continue;
        };
        let mut tx = pool.begin().await?;
        // No scan sees a half-moved title.
        paths::lock_soon(&mut tx, library).await?;
        // The rows come before the moves and outside this transaction, so that
        // no file in the trash is ever unknown.
        let ids: Vec<Uuid> = files.iter().map(|file| file.id).collect();
        sqlx::query(
            "INSERT INTO file_operations(operation,removed_at,removal_id,library_path_id,file_id,path,size_bytes,modified_us,removed_by)
             SELECT 'trash',now(),$1,f.library_path_id,f.id,f.path,f.size_bytes,
                 (extract(epoch FROM f.modified_at)*1000000)::bigint,$3
             FROM library_files f WHERE f.id=ANY($2)",
        )
        .bind(removal)
        .bind(&ids)
        .bind(by)
        .execute(pool)
        .await?;
        let (moved, failed) = tokio::task::spawn_blocking(move || {
            let (mut moved, mut failed) = (Vec::new(), Vec::new());
            for file in files {
                let from = Path::new(&file.path);
                match write::relocate(&root, from, &place(removal, &file.path), file.seen()) {
                    Ok(true) => {
                        moved.push(file.id);
                        if let Err(error) = write::remove_empty(&root, from) {
                            tracing::debug!(%error, "an empty folder stays");
                        }
                    }
                    Ok(false) => failed.push((file, "the file is not there any more".to_owned())),
                    Err(write::Refused::Foreign) => {
                        failed.push((file, "the file has changed since the last scan".to_owned()));
                    }
                    Err(error) => failed.push((file, error.to_string())),
                }
            }
            (moved, failed)
        })
        .await?;
        let stayed: Vec<Uuid> = failed.iter().map(|(file, _)| file.id).collect();
        sqlx::query("DELETE FROM file_operations WHERE operation='trash' AND removal_id=$1 AND file_id=ANY($2)")
            .bind(removal)
            .bind(stayed)
            .execute(&mut *tx)
            .await?;
        arrived(&mut tx, library, path_id, removal, &moved).await?;
        audit_by(
            &mut tx,
            By::Account(by),
            "files.trashed",
            "removal",
            removal,
        )
        .await?;
        tx.commit().await?;
        outcome.files += moved.len() as u64;
        outcome
            .failed
            .extend(failed.into_iter().map(|(file, reason)| Failure {
                path: file.path,
                reason,
            }));
    }
    Ok(outcome)
}

/// These files lie in the trash now.
async fn arrived(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    library: Uuid,
    path_id: Uuid,
    removal: Uuid,
    files: &[Uuid],
) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    mark_missing(tx, library, path_id, files).await?;
    sqlx::query("UPDATE file_operations SET moved_at=now() WHERE operation='trash' AND removal_id=$1 AND file_id=ANY($2)")
        .bind(removal)
        .bind(files)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
pub struct Lying {
    id: Uuid,
    pub removal_id: Uuid,
    library_id: Uuid,
    pub library_path_id: Uuid,
    file_id: Option<Uuid>,
    pub path: String,
    pub size_bytes: i64,
    modified_us: i64,
}

impl Lying {
    fn seen(&self) -> Seen {
        Seen {
            size: self.size_bytes as u64,
            modified_us: self.modified_us,
        }
    }
}

const LYING: &str = "SELECT t.id,t.removal_id,p.library_id,t.library_path_id,t.file_id,t.path,
        t.size_bytes,t.modified_us
    FROM file_operations t JOIN library_paths p ON t.operation='trash' AND p.id=t.library_path_id
    JOIN libraries l ON l.id=p.library_id AND l.removed_at IS NULL";

/// Move the files of a removal back to where they were. `None` when there is
/// no such removal. A file whose place is taken stays in the trash.
pub async fn restore(pool: &PgPool, by: Uuid, removal: Uuid) -> Result<Option<Outcome>> {
    crate::runtime::keeps_files()?;
    let rows: Vec<Lying> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{LYING} WHERE t.removal_id=$1 AND t.moved_at IS NOT NULL ORDER BY t.path"
    )))
    .bind(removal)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut outcome = Outcome {
        id: removal,
        files: 0,
        failed: Vec::new(),
    };
    let mut groups = BTreeMap::<(Uuid, Uuid), Vec<Lying>>::new();
    for row in rows {
        let key = (row.library_id, row.library_path_id);
        groups.entry(key).or_default().push(row);
    }
    for ((library, path_id), rows) in groups {
        let failed = |rows: Vec<Lying>, reason: String| {
            rows.into_iter().map(move |row| Failure {
                path: row.path,
                reason: reason.clone(),
            })
        };
        let roots = Root::for_library(pool, library).await?;
        let Some(root) = roots.iter().find(|root| root.id == path_id) else {
            continue;
        };
        let folder = match volume::writable(pool, root).await? {
            Ok(folder) => folder,
            Err(reason) => {
                outcome.failed.extend(failed(rows, reason));
                continue;
            }
        };
        let mut tx = pool.begin().await?;
        paths::lock_soon(&mut tx, library).await?;
        let (back, stayed) = tokio::task::spawn_blocking(move || {
            let (mut back, mut stayed) = (Vec::new(), Vec::new());
            for row in rows {
                let from = place(row.removal_id, &row.path);
                match write::relocate(&folder, &from, Path::new(&row.path), row.seen()) {
                    Ok(true) => {
                        if let Err(error) = write::remove_empty(&folder, &from) {
                            tracing::debug!(%error, "an empty folder stays in the trash");
                        }
                        back.push(row);
                    }
                    // A server that stopped in between has moved it already.
                    Ok(false)
                        if write::is_there(&folder, Path::new(&row.path), row.seen())
                            .unwrap_or(false) =>
                    {
                        back.push(row);
                    }
                    Ok(false) => stayed.push((row, "the file is not in the trash".to_owned())),
                    Err(write::Refused::Foreign) => {
                        let reason = "another file is at its place, or it was changed in the trash";
                        stayed.push((row, reason.to_owned()));
                    }
                    Err(error) => stayed.push((row, error.to_string())),
                }
            }
            (back, stayed)
        })
        .await?;
        outcome.files += back.len() as u64;
        outcome
            .failed
            .extend(stayed.into_iter().map(|(row, reason)| Failure {
                path: row.path,
                reason,
            }));
        if back.is_empty() {
            continue;
        }
        let ids: Vec<Uuid> = back.iter().map(|row| row.id).collect();
        sqlx::query("DELETE FROM file_operations WHERE operation='trash' AND id=ANY($1)")
            .bind(ids)
            .execute(&mut *tx)
            .await?;
        // The scan finds them at their places and shows their titles again.
        request_job(pool, &mut tx, scan_of(library, path_id, &back)).await?;
        audit_by(
            &mut tx,
            By::Account(by),
            "files.restored",
            "removal",
            removal,
        )
        .await?;
        tx.commit().await?;
    }
    Ok(Some(outcome))
}

/// The files in the trash of these removals, and of all that are older than
/// so many days.
pub async fn lying(
    pool: &PgPool,
    removals: &[Uuid],
    older_than_days: Option<i32>,
) -> Result<Vec<Lying>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{LYING} WHERE t.moved_at IS NOT NULL AND (t.removal_id=ANY($1) OR t.removal_id IN (
             SELECT removal_id FROM file_operations WHERE operation='trash' GROUP BY removal_id
             HAVING max(removed_at)<now()-make_interval(days=>$2)))
         ORDER BY t.removal_id,t.library_path_id,t.path"
    )))
    .bind(removals)
    .bind(older_than_days)
    .fetch_all(pool)
    .await?)
}

#[derive(serde::Serialize, schemars::JsonSchema)]
#[schemars(rename = "TrashDeleted")]
pub struct Deleted {
    pub files: u64,
    /// The room that these files took.
    pub size_bytes: i64,
    /// What stays in the trash.
    pub failed: Vec<Failure>,
}

/// Delete these files from the trash for good. The caller has shown them. A
/// file that changed in the trash stays. The rows of the files stay as missing,
/// with the plays and marks of their titles.
pub async fn delete(pool: &PgPool, by: Uuid, rows: Vec<Lying>) -> Result<Deleted> {
    crate::runtime::keeps_files()?;
    let mut outcome = Deleted {
        files: 0,
        size_bytes: 0,
        failed: Vec::new(),
    };
    let mut groups = BTreeMap::<(Uuid, Uuid), Vec<Lying>>::new();
    for row in rows {
        let key = (row.library_id, row.library_path_id);
        groups.entry(key).or_default().push(row);
    }
    for ((library, path_id), rows) in groups {
        let roots = Root::for_library(pool, library).await?;
        let Some(root) = roots.iter().find(|root| root.id == path_id) else {
            continue;
        };
        // Out of reach says nothing about the files.
        let folder = match volume::writable(pool, root).await? {
            Ok(folder) => folder,
            Err(reason) => {
                outcome.failed.extend(rows.into_iter().map(|row| Failure {
                    path: row.path,
                    reason: reason.clone(),
                }));
                continue;
            }
        };
        let mut tx = pool.begin().await?;
        // Nobody puts them back meanwhile.
        paths::lock_soon(&mut tx, library).await?;
        let (gone, files, size_bytes, failed) = tokio::task::spawn_blocking(move || {
            let (mut gone, mut files, mut size_bytes) = (Vec::new(), 0, 0);
            let mut failed = Vec::new();
            for row in rows {
                let at = place(row.removal_id, &row.path);
                match write::discard(&folder, Path::new(FOLDER), &at, row.seen()) {
                    Ok(there) => {
                        if there {
                            files += 1;
                            size_bytes += row.size_bytes;
                        }
                        if let Err(error) = write::remove_empty(&folder, &at) {
                            tracing::debug!(%error, "an empty folder stays in the trash");
                        }
                        gone.push((row.id, row.removal_id));
                    }
                    Err(error) => failed.push(Failure {
                        path: row.path,
                        reason: match error {
                            write::Refused::Foreign => {
                                "the file was changed in the trash".to_owned()
                            }
                            error => error.to_string(),
                        },
                    }),
                }
            }
            (gone, files, size_bytes, failed)
        })
        .await?;
        let ids: Vec<Uuid> = gone.iter().map(|(id, _)| *id).collect();
        sqlx::query("DELETE FROM file_operations WHERE operation='trash' AND id=ANY($1)")
            .bind(ids)
            .execute(&mut *tx)
            .await?;
        let removals: BTreeSet<Uuid> = gone.into_iter().map(|(_, removal)| removal).collect();
        for removal in removals {
            audit_by(
                &mut tx,
                By::Account(by),
                "files.deleted",
                "removal",
                removal,
            )
            .await?;
        }
        tx.commit().await?;
        outcome.files += files;
        outcome.size_bytes += size_bytes;
        outcome.failed.extend(failed);
    }
    Ok(outcome)
}

/// A scan of the top folders that hold these files.
fn scan_of(library: Uuid, path_id: Uuid, files: &[Lying]) -> Scan {
    let tops: BTreeSet<&str> = files
        .iter()
        .map(|file| file.path.split_once('/').map_or("", |(top, _)| top))
        .collect();
    // A file of the library folder itself has no folder to name.
    if tops.contains("") {
        return Scan::asked(library, false, false);
    }
    let tops = tops.into_iter().map(|top| (path_id, top.to_owned()));
    Scan::of_folders(library, tops.collect())
}

/// Finish what a server that stopped in between has begun: a file that arrived
/// in the trash counts as moved, and the row of one that did not goes.
pub async fn settle(pool: &PgPool) -> Result<()> {
    let rows: Vec<Lying> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{LYING} WHERE t.moved_at IS NULL AND t.removed_at<now()-interval '10 minutes'"
    )))
    .fetch_all(pool)
    .await?;
    for row in rows {
        let roots = Root::for_library(pool, row.library_id).await?;
        let Some(root) = roots.iter().find(|root| root.id == row.library_path_id) else {
            continue;
        };
        // Out of reach says nothing about the file.
        let Ok(folder) = volume::writable(pool, root).await? else {
            continue;
        };
        let (at, seen) = (place(row.removal_id, &row.path), row.seen());
        let there =
            tokio::task::spawn_blocking(move || write::is_there(&folder, &at, seen)).await??;
        let mut tx = pool.begin().await?;
        if !super::lock_inventory(&mut tx, row.library_id).await? {
            continue;
        }
        match row.file_id {
            Some(file) if there => {
                arrived(
                    &mut tx,
                    row.library_id,
                    row.library_path_id,
                    row.removal_id,
                    &[file],
                )
                .await?;
            }
            None if there => {
                sqlx::query(
                    "UPDATE file_operations SET moved_at=now() WHERE operation='trash' AND id=$1",
                )
                .bind(row.id)
                .execute(&mut *tx)
                .await?;
            }
            _ => {
                sqlx::query("DELETE FROM file_operations WHERE operation='trash' AND id=$1")
                    .bind(row.id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
    }
    Ok(())
}

/// One removal that can be put back.
#[derive(serde::Serialize, schemars::JsonSchema, sqlx::FromRow)]
#[schemars(rename = "TrashRemoval")]
pub struct Removal {
    id: Uuid,
    removed_at: Timestamp,
    /// The administrator who removed the files.
    removed_by: Option<String>,
    files: i64,
    size_bytes: i64,
    /// The folder that holds the files, one for each library folder.
    folders: Vec<String>,
    /// The first old paths.
    examples: Vec<String>,
    /// More than 30 days ago. Heya keeps the files until somebody deletes them.
    old: bool,
}

pub async fn list(pool: &PgPool, limit: i64, offset: i64) -> sqlx::Result<(Vec<Removal>, i64)> {
    let rows = sqlx::query_as(
        "SELECT t.removal_id AS id,min(t.removed_at) AS removed_at,
             (SELECT a.username FROM accounts a WHERE a.id=(array_agg(t.removed_by))[1]) AS removed_by,
             count(*) AS files,sum(t.size_bytes)::bigint AS size_bytes,
             array_agg(DISTINCT rtrim(coalesce(p.local_path,p.path),'/')||'/'||$1||'/'||t.removal_id) AS folders,
             (array_agg(t.path ORDER BY t.path))[1:5] AS examples,
             min(t.removed_at)<now()-make_interval(days=>$2) AS old
         FROM file_operations t JOIN library_paths p ON t.operation='trash' AND p.id=t.library_path_id
         JOIN libraries l ON l.id=p.library_id AND l.removed_at IS NULL
         WHERE t.moved_at IS NOT NULL GROUP BY t.removal_id
         ORDER BY removed_at DESC,t.removal_id LIMIT $3 OFFSET $4",
    )
    .bind(FOLDER)
    .bind(DAYS)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    let total = sqlx::query_scalar(
        "SELECT count(DISTINCT removal_id) FROM file_operations WHERE operation='trash' AND moved_at IS NOT NULL",
    )
    .fetch_one(pool)
    .await?;
    Ok((rows, total))
}
