//! What becomes of files that a scan did not find. A scan records them. Here
//! they are hidden, their rows are removed, or a question is asked, because so
//! much is gone at once that a disk may be away. No file is ever touched.
use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Context, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

use super::{
    inventory,
    scan::{absent, mark_missing, root_identity, same_root},
    volume::{self, Root, Volume},
};

/// More titles than this never vanish without a question, nor more than a
/// twentieth of a library that is not small, nor most of a small one.
const MOST: i64 = 500;
const SHARE: i64 = 20;
const FEW: i64 = 50;
const SMALL: i64 = 10;
/// Rows that one transaction removes.
const BATCH: usize = 2_000;
/// One day without an answer of a folder is ordinary. A longer time does not
/// count towards the days after which a row goes.
const PAUSE: &str = "36 hours";

/// The items that a file plays. The others only contain them.
const PLAYED: &str = "('movie','episode','music_video','track','book','audiobook')";
/// Missing files whose rows may go. What lies in the trash can come back.
const MISSING: &str = "f.status='missing' AND NOT EXISTS (SELECT FROM file_operations t WHERE t.operation='trash' AND t.file_id=f.id)";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Removed {
    pub files: u64,
    pub titles: u64,
    /// Seasons, series, albums and artists that had no title left.
    pub groups: u64,
}

impl Removed {
    pub fn add(&mut self, other: &Self) {
        self.files += other.files;
        self.titles += other.titles;
        self.groups += other.groups;
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Settled {
    pub hidden_files: usize,
    pub hidden_titles: usize,
    /// Files that wait for an answer.
    pub asked: usize,
    /// Rows of replaced files.
    pub replaced: Removed,
}

fn too_many(lost: i64, titles: i64) -> bool {
    lost > MOST.min((titles / SHARE).max(FEW)) || (lost > SMALL && lost * 2 > titles)
}

fn top(path: &str) -> &str {
    path.split_once('/').map_or("", |(top, _)| top)
}

/// The folders of a library that answer as the folder that was scanned.
struct Folders(Vec<(Root, Volume)>);

impl Folders {
    async fn open(pool: &PgPool, conn: &mut PgConnection, library: Uuid) -> Result<Self> {
        let mut open = Vec::new();
        for root in Root::for_library(&mut *conn, library).await? {
            let answer = async {
                let volume = volume::open(pool, &root, volume::Purpose::Scan).await?;
                same_root(&mut *conn, root.id, &volume).await?;
                anyhow::Ok(volume)
            };
            match answer.await {
                Ok(volume) => open.push((root, volume)),
                Err(error) if error.is::<sqlx::Error>() => return Err(error),
                Err(error) => {
                    tracing::warn!(%library, path_id=%root.id, "the missing files of a folder wait: {error:#}");
                }
            }
        }
        Ok(Self(open))
    }

    fn get(&self, root: Uuid) -> Option<&Volume> {
        let mut found = self.0.iter().filter(|(of, _)| of.id == root);
        found.next().map(|(_, volume)| volume)
    }

    fn ids(&self) -> Vec<Uuid> {
        self.0.iter().map(|(root, _)| root.id).collect()
    }
}

/// Decide about what the last scan did not find. The caller holds the scan lock
/// of the library on this connection.
pub async fn settle(pool: &PgPool, conn: &mut PgConnection, library: Uuid) -> Result<Settled> {
    let mut settled = Settled::default();
    let waiting: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM scan_missing m JOIN library_files f ON f.id=m.file_id
             WHERE f.library_id=$1 AND m.reason<>'marked' AND f.status<>'missing')",
    )
    .bind(library)
    .fetch_one(&mut *conn)
    .await?;
    let old: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS(SELECT FROM library_paths p JOIN library_files f ON f.library_path_id=p.id
             WHERE p.library_id=$1 AND f.status<>'ok' AND {MISSING})"
    )))
    .bind(library)
    .fetch_one(&mut *conn)
    .await?;
    if !waiting && !old {
        return Ok(settled);
    }
    let folders = Folders::open(pool, conn, library).await?;
    if waiting {
        hide(conn, library, &folders, &mut settled).await?;
    }
    settled.replaced = remove_replaced(conn, library, &folders).await?;
    if settled != Settled::default() {
        tracing::info!(
            library_id=%library,
            hidden_files = settled.hidden_files,
            hidden_titles = settled.hidden_titles,
            waiting_for_an_answer = settled.asked,
            removed_rows = settled.replaced.files,
            "settled missing files"
        );
    }
    Ok(settled)
}

struct Gone {
    root: Uuid,
    identity: String,
    files: Vec<Uuid>,
}

async fn hide(
    conn: &mut PgConnection,
    library: Uuid,
    folders: &Folders,
    settled: &mut Settled,
) -> Result<()> {
    let mut gone = Vec::new();
    for (root, volume) in &folders.0 {
        let rows: Vec<(Uuid, String, bool)> = sqlx::query_as(
            "SELECT f.id,f.path,m.found_at<now()-interval '1 day'
             FROM scan_missing m JOIN library_files f ON f.id=m.file_id
             WHERE m.library_path_id=$1 AND m.reason<>'marked' AND f.status<>'missing' ORDER BY f.path",
        )
        .bind(root.id)
        .fetch_all(&mut *conn)
        .await?;
        if rows.is_empty() {
            continue;
        }
        // A new file beside it may replace it. That is known once it was read,
        // and no title should leave and come back until then. One that is gone
        // itself replaces nothing, also when it was never read.
        let unread: HashSet<String> = sqlx::query_scalar(
            "SELECT DISTINCT CASE WHEN path LIKE '%/%' THEN split_part(path,'/',1) ELSE '' END
             FROM library_files f WHERE library_path_id=$1 AND status<>'missing'
               AND inspection_pending AND class='primary'
               AND NOT EXISTS (SELECT FROM scan_missing m WHERE m.file_id=f.id)",
        )
        .bind(root.id)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect();
        let rows = rows
            .into_iter()
            .filter(|(_, path, old)| *old || !unread.contains(top(path)))
            .map(|(id, path, _)| (id, path))
            .collect();
        let looked = async {
            let (files, found) = absent(&mut *conn, volume, rows, || false).await?;
            anyhow::Ok((files, found, root_identity(volume).await?))
        };
        let (files, found, identity) = match looked.await {
            Ok(looked) => looked,
            Err(error) if error.is::<sqlx::Error>() => return Err(error),
            Err(error) => {
                tracing::warn!(%library, path_id=%root.id, "cannot look at missing files: {error:#}");
                continue;
            }
        };
        sqlx::query("DELETE FROM scan_missing WHERE file_id=ANY($1)")
            .bind(&found)
            .execute(&mut *conn)
            .await?;
        gone.push(Gone {
            root: root.id,
            identity,
            files,
        });
    }
    let all: Vec<Uuid> = gone.iter().flat_map(|gone| gone.files.clone()).collect();
    if all.is_empty() {
        return Ok(());
    }
    let lost = lost(conn, &all).await?;
    let (titles, before): (i64, i64) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT (SELECT count(*) FROM entities WHERE library_id=$1 AND available AND kind IN {PLAYED}),
                (SELECT count(DISTINCT m.entity_id) FROM scan_missing s
                 JOIN library_files f ON f.id=s.file_id AND f.library_id=$1 AND f.status='missing'
                 JOIN entity_files m ON m.file_id=f.id
                 JOIN entities e ON e.id=m.entity_id AND NOT e.available AND e.kind IN {PLAYED}
                 WHERE s.reason='marked' AND s.found_at>now()-interval '1 day')"
    )))
    .bind(library)
    .fetch_one(&mut *conn)
    .await?;
    // A folder that is there and shows nothing is asked about when it held
    // more than a few titles.
    let emptied: HashSet<Uuid> = sqlx::query_scalar(
        "SELECT file_id FROM scan_missing WHERE file_id=ANY($1) AND reason='folder_empty'",
    )
    .bind(&all)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let mut of_folder = HashMap::<(Uuid, &str), HashSet<Uuid>>::new();
    for title in lost.iter().filter(|title| emptied.contains(&title.file)) {
        of_folder
            .entry((title.root, title.top.as_str()))
            .or_default()
            .insert(title.id);
    }
    let everything = too_many(before + distinct(&lost, |_| true) as i64, before + titles);
    let ask: HashSet<Uuid> = lost
        .iter()
        .filter(|title| {
            everything
                || of_folder
                    .get(&(title.root, title.top.as_str()))
                    .is_some_and(|titles| titles.len() as i64 >= SMALL)
        })
        .map(|title| title.file)
        .collect();
    if everything {
        sqlx::query(
            "UPDATE scan_missing SET reason='over_limit' WHERE file_id=ANY($1) AND reason<>'folder_empty'",
        )
        .bind(ask.iter().copied().collect::<Vec<_>>())
        .execute(&mut *conn)
        .await?;
    }
    settled.asked = ask.len();
    settled.hidden_titles = distinct(&lost, |file| !ask.contains(&file));
    for mut gone in gone {
        gone.files.retain(|id| !ask.contains(id));
        settled.hidden_files += gone.files.len();
        mark(conn, library, &gone).await?;
    }
    Ok(())
}

async fn mark(conn: &mut PgConnection, library: Uuid, gone: &Gone) -> Result<()> {
    if gone.files.is_empty() {
        return Ok(());
    }
    let mut tx = crate::db::begin_found(conn).await?;
    mark_missing(&mut tx, library, gone.root, &gone.files).await?;
    inventory::check_root_identity(&mut tx, gone.root, &gone.identity).await?;
    tx.commit().await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Lost {
    /// The title, or the file itself while it has none.
    id: Uuid,
    file: Uuid,
    root: Uuid,
    top: String,
}

fn distinct(lost: &[Lost], file: impl Fn(Uuid) -> bool) -> usize {
    let titles: HashSet<Uuid> = lost
        .iter()
        .filter(|title| file(title.file))
        .map(|title| title.id)
        .collect();
    titles.len()
}

/// The titles that have no file left without these.
async fn lost(conn: &mut PgConnection, files: &[Uuid]) -> Result<Vec<Lost>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT coalesce(e.id,f.id) AS id,f.id AS file,f.library_path_id AS root,
                CASE WHEN f.path LIKE '%/%' THEN split_part(f.path,'/',1) ELSE '' END AS top
         FROM library_files f LEFT JOIN (entity_files m
             JOIN entities e ON e.id=m.entity_id AND e.kind IN {PLAYED}) ON m.file_id=f.id
         WHERE f.id=ANY($1) AND f.class='primary' AND NOT EXISTS (
             SELECT FROM entity_files o JOIN library_files n ON n.id=o.file_id AND n.status<>'missing'
             WHERE o.entity_id=m.entity_id AND o.file_id NOT IN (SELECT unnest($1::uuid[])))"
    )))
    .bind(files)
    .fetch_all(conn)
    .await?)
}

/// A missing file, and the file that has its title now: its folder and path.
type Rival = (Uuid, Option<Uuid>, Option<Uuid>, Option<String>);

/// Remove the rows that nobody needs: another file has the path, another file
/// has the title, or what the file belonged to has left.
async fn remove_replaced(
    conn: &mut PgConnection,
    library: Uuid,
    folders: &Folders,
) -> Result<Removed> {
    let roots = folders.ids();
    let mut removed = Removed::default();
    let mut rows: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT f.id,n.id FROM library_files f JOIN library_files n
             ON n.library_path_id=f.library_path_id AND n.path=f.path AND n.status<>'missing'
         WHERE f.library_path_id=ANY($1) AND f.status<>'ok' AND {MISSING}"
    )))
    .bind(&roots)
    .fetch_all(&mut *conn)
    .await?;
    let titles: Vec<Rival> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT f.id,n.id,n.library_path_id,n.path FROM library_files f
             JOIN entity_files m ON m.file_id=f.id
             JOIN entities e ON e.id=m.entity_id AND e.kind IN {PLAYED}
             LEFT JOIN LATERAL (
                 SELECT n.id,n.library_path_id,n.path FROM entity_files o JOIN library_files n ON n.id=o.file_id
                 WHERE o.entity_id=e.id AND n.status='ok' AND n.class='primary'
                   AND o.part_number=m.part_number AND e.kind<>'audiobook'
                 ORDER BY n.id DESC LIMIT 1) n ON true
             WHERE f.library_path_id=ANY($1) AND f.status<>'ok' AND f.class='primary' AND {MISSING}"
        )))
        .bind(&roots)
        .fetch_all(&mut *conn)
        .await?;
    // Another part of a title replaces nothing. The files of an audiobook are
    // parts even without a number. The other file has to be there now, or the
    // last good row would go.
    let mut there = HashMap::<Uuid, bool>::new();
    let mut replaced = HashMap::<Uuid, Option<Uuid>>::new();
    for (file, other, root, path) in titles {
        let mut good = None;
        if let (Some(other), Some(root), Some(path)) = (other, root, path) {
            let seen = match there.get(&other) {
                Some(seen) => *seen,
                None => {
                    let seen = match folders.get(root) {
                        Some(volume) => volume::answered(volume.stat(path.as_ref()))
                            .await
                            .is_ok_and(|stat| stat.is_ok()),
                        None => false,
                    };
                    there.insert(other, seen);
                    seen
                }
            };
            good = seen.then_some(other);
        }
        replaced
            .entry(file)
            .and_modify(|saved| *saved = saved.and(good))
            .or_insert(good);
    }
    let same_path: HashSet<Uuid> = rows.iter().map(|row| row.0).collect();
    rows.extend(
        replaced
            .into_iter()
            .filter(|(file, other)| other.is_some() && !same_path.contains(file)),
    );
    removed.add(&remove(conn, library, &rows).await?);

    // Subtitles, details and pictures stay as long as the video they were for.
    let rows: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT f.id,NULL::uuid FROM library_files f
         CROSS JOIN LATERAL (SELECT CASE WHEN f.path LIKE '%/%'
             THEN regexp_replace(f.path,'/[^/]*$','') ELSE '' END COLLATE \"C\" AS folder) d
         WHERE f.library_path_id=ANY($1) AND f.status<>'ok' AND f.class<>'primary' AND {MISSING}
           AND NOT EXISTS (SELECT FROM library_files v WHERE v.library_path_id=f.library_path_id
               AND v.status<>'ok' AND v.status='missing' AND v.class='primary'
               AND (d.folder='' OR (v.path>=d.folder||'/' AND v.path<d.folder||'0')))"
    )))
    .bind(&roots)
    .fetch_all(&mut *conn)
    .await?;
    removed.add(&remove(conn, library, &rows).await?);
    Ok(removed)
}

/// Remove rows of missing files, each with the file that took its place. Plays,
/// marks and list entries belong to the title and keep it, hidden. The row of a
/// file that a chapter mark points at stays, and so does that of a bookmark
/// that no other file can take.
async fn remove(
    conn: &mut PgConnection,
    library: Uuid,
    rows: &[(Uuid, Option<Uuid>)],
) -> Result<Removed> {
    let mut removed = Removed::default();
    for batch in rows.chunks(BATCH) {
        let (files, others): (Vec<Uuid>, Vec<Option<Uuid>>) = batch.iter().copied().unzip();
        let mut tx = crate::db::begin_found(conn).await?;
        super::lock_live(&mut tx, library).await?;
        // Playback of a song takes another file by itself.
        sqlx::query(
            "UPDATE list_items i SET bookmark_file_id=CASE WHEN e.kind='track' THEN NULL ELSE r.other END
             FROM entities e, unnest($1::uuid[],$2::uuid[]) r(file,other)
             WHERE i.origin='saved' AND e.id=i.entity_id AND i.bookmark_file_id=r.file AND (e.kind='track' OR EXISTS (
                 SELECT FROM entity_files m WHERE m.file_id=r.other AND m.entity_id=e.id))",
        )
        .bind(&files)
        .bind(&others)
        .execute(&mut *tx)
        .await?;
        let titles: Vec<Uuid> =
            sqlx::query_scalar("SELECT DISTINCT entity_id FROM entity_files WHERE file_id=ANY($1)")
                .bind(&files)
                .fetch_all(&mut *tx)
                .await?;
        removed.files += sqlx::query(
            "DELETE FROM library_files f WHERE f.id=ANY($1) AND f.status='missing'
               AND NOT EXISTS (SELECT FROM file_operations t WHERE t.operation='trash' AND t.file_id=f.id)
               AND NOT EXISTS (SELECT FROM list_items i WHERE i.origin='saved' AND i.bookmark_file_id=f.id)
               AND NOT EXISTS (SELECT FROM segments s JOIN list_items i
                               ON i.origin='saved' AND i.bookmark_chapter_id=s.chapter_ref WHERE s.owner='file' AND s.file_id=f.id)",
        )
        .bind(&files)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let (titles, groups) = remove_empty(&mut tx, titles).await?;
        if titles > 0 {
            crate::http::notify_catalog_reset(&mut tx, library).await?;
        }
        removed.titles += titles;
        removed.groups += groups;
        tx.commit().await?;
    }
    Ok(removed)
}

/// Remove those of the titles that have nothing left, then each parent that
/// they leave without children.
async fn remove_empty(conn: &mut PgConnection, titles: Vec<Uuid>) -> Result<(u64, u64)> {
    let mut counts = (0, 0);
    let mut next = titles;
    while !next.is_empty() {
        let gone: Vec<(String, Option<Uuid>)> = sqlx::query_as(
            "DELETE FROM entities e WHERE e.id=ANY($1)
               AND NOT EXISTS (SELECT FROM entities c WHERE c.parent_id=e.id)
               AND NOT EXISTS (SELECT FROM entity_files m WHERE m.entity_id=e.id)
               AND NOT EXISTS (SELECT FROM account_items p WHERE p.position_unit IS NOT NULL AND p.entity_id=e.id)
               AND NOT EXISTS (SELECT FROM list_items i WHERE i.origin='saved' AND i.entity_id=e.id)
               AND NOT EXISTS (SELECT FROM entity_fields o WHERE o.field_type='edit' AND o.entity_id=e.id)
               AND NOT EXISTS (SELECT FROM item_credits m WHERE m.credit_type='artist' AND m.artist_id=e.id)
             RETURNING e.kind,e.parent_id",
        )
        .bind(&next)
        .fetch_all(&mut *conn)
        .await?;
        next = Vec::new();
        for (kind, parent) in gone {
            if matches!(
                kind.as_str(),
                "movie" | "episode" | "music_video" | "track" | "book" | "audiobook"
            ) {
                counts.0 += 1;
            } else {
                counts.1 += 1;
            }
            next.extend(parent);
        }
        next.sort_unstable();
        next.dedup();
    }
    Ok(counts)
}

/// Which rows of missing files go.
#[derive(Clone, Copy, Debug)]
pub enum Rows {
    /// Only those that nobody needs.
    Replaced,
    /// Also those of files that are gone for this many days.
    Older(i32),
    All,
}

/// Remove rows of missing files. `None` while a scan has the library. A folder
/// that does not answer keeps its rows, and the time without it does not count.
pub async fn expire(pool: &PgPool, library: Uuid, rows: Rows) -> Result<Option<Removed>> {
    let Some(mut guard) = super::scan_lock(library)
        .try_acquire(pool.acquire().await?)
        .await?
        .left()
    else {
        return Ok(None);
    };
    let conn: &mut PgConnection = &mut guard;
    let mut removed = settle(pool, conn, library).await?.replaced;
    let days = match rows {
        Rows::Replaced => {
            guard.release_now().await?;
            return Ok(Some(removed));
        }
        Rows::Older(days) => Some(days),
        Rows::All => None,
    };
    let folders = Folders::open(pool, conn, library).await?;
    for (root, volume) in &folders.0 {
        let listed = volume::answered(volume.list("".as_ref())).await;
        if !listed.is_ok_and(|names| names.is_ok_and(|names| !names.is_empty())) {
            continue;
        }
        answered(conn, root.id).await?;
        let rows: Vec<(Uuid, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT f.id,f.path FROM library_files f WHERE f.library_path_id=$1 AND f.status<>'ok' AND {MISSING}
               AND ($2::integer IS NULL OR f.missing_since<now()-make_interval(days=>$2)) ORDER BY f.path"
        )))
        .bind(root.id)
        .bind(days)
        .fetch_all(&mut *conn)
        .await?;
        let (gone, found) = absent(conn, volume, rows, || false)
            .await
            .context("look at missing files")?;
        if !found.is_empty() {
            tracing::info!(%library, files = found.len(), "missing files are there again and wait for a scan");
        }
        same_root(conn, root.id, volume).await?;
        let rows: Vec<_> = gone.into_iter().map(|id| (id, None)).collect();
        removed.add(&remove(conn, library, &rows).await?);
    }
    guard.release_now().await?;
    Ok(Some(removed))
}

/// Note that a folder answered. A long time without an answer is added to the
/// time at which its files went missing.
async fn answered(conn: &mut PgConnection, root: Uuid) -> Result<()> {
    let mut tx = conn.begin().await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE library_files f SET missing_since=CASE
             WHEN f.missing_since IS NULL THEN now()
             ELSE least(now(),f.missing_since+(now()-greatest(p.answered_at,f.missing_since))) END
         FROM library_paths p WHERE p.id=$1 AND f.library_path_id=$1 AND f.status<>'ok' AND f.status='missing'
           AND (f.missing_since IS NULL OR p.answered_at<now()-interval '{PAUSE}')"
    )))
    .bind(root)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE library_paths SET answered_at=now() WHERE id=$1")
        .bind(root)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// The files that are missing, and the titles that have none left.
pub async fn count(pool: &PgPool) -> sqlx::Result<(i64, i64)> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "WITH gone AS MATERIALIZED (SELECT f.id FROM library_paths p
             JOIN libraries l ON l.id=p.library_id AND l.removed_at IS NULL
             JOIN library_files f ON f.library_path_id=p.id WHERE f.status<>'ok' AND {MISSING})
         SELECT (SELECT count(*) FROM gone),
             (SELECT count(DISTINCT m.entity_id) FROM gone JOIN entity_files m ON m.file_id=gone.id
              JOIN entities e ON e.id=m.entity_id AND e.kind IN {PLAYED}
              WHERE NOT EXISTS (SELECT FROM entity_files o JOIN library_files n ON n.id=o.file_id
                  WHERE o.entity_id=e.id AND n.status<>'missing'))"
    )))
    .fetch_one(pool)
    .await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "CleanUpQuestionCode")]
enum Code {
    /// Many titles were not found at once.
    ManyMissing,
    /// A folder in the library is there and shows nothing.
    FolderEmpty,
    /// The folder of the library shows nothing.
    LibraryFolderEmpty,
    /// The folder of the library does not answer. Only looking again helps.
    LibraryFolderUnavailable,
}

/// Files that were not found and may be on a disk that is away.
#[derive(Clone, Debug, Serialize, JsonSchema)]
#[schemars(rename = "CleanUpQuestion")]
pub struct Question {
    id: String,
    code: Code,
    library_id: Uuid,
    library: String,
    /// The folder that all of it lies in. Null when there are several.
    folder: Option<String>,
    titles: i64,
    files: i64,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "CleanUpAnswerChoice")]
pub enum Answer {
    LookAgain,
    Gone,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
#[schemars(rename = "CleanUpAnswered")]
pub struct Answered {
    /// The scan that looks again.
    job_id: Option<i64>,
    hidden_files: i64,
    /// Files that are there after all.
    found_files: i64,
}

#[derive(Debug)]
pub enum Unanswered {
    Unknown,
    /// Not the number of titles that was shown.
    Changed,
    Busy,
    Unreadable,
}

type Asked = (Question, Vec<Uuid>);

/// The name of a question. The same one keeps it while it stands.
fn question_id(of: Uuid, code: Code, folder: &str) -> String {
    let name = format!("{of}:{code:?}:{folder}");
    hex::encode(&crate::account::digest(&name)[..16])
}

async fn asked(pool: &PgPool) -> Result<Vec<Asked>> {
    let mut conn = pool.acquire().await?;
    let libraries: Vec<(Uuid, String, Option<String>)> = sqlx::query_as(
        "SELECT l.id,l.name,(SELECT CASE WHEN t.outcome='failed' THEN t.summary END FROM task_runs t
             WHERE t.record_type='task' AND t.library_id=l.id AND t.task='library_scan' AND t.outcome IN ('completed','failed')
             ORDER BY t.started_at DESC LIMIT 1)
         FROM libraries l WHERE l.removed_at IS NULL ORDER BY l.name,l.id",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut found = Vec::new();
    for (library_id, library, failure) in libraries {
        let code = match failure.as_deref() {
            Some("empty_library") => Some(Code::LibraryFolderEmpty),
            Some("root_offline") => Some(Code::LibraryFolderUnavailable),
            _ => None,
        };
        if let Some(code) = code {
            let (titles, files, folder): (i64, i64, Option<String>) =
                sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "SELECT (SELECT count(*) FROM entities WHERE library_id=$1 AND available AND kind IN {PLAYED}),
                        (SELECT count(*) FROM library_files WHERE library_id=$1 AND status<>'missing'),
                        (SELECT CASE WHEN count(*)=1 THEN min(coalesce(local_path,path)) END
                         FROM library_paths WHERE library_id=$1)"
                )))
                .bind(library_id)
                .fetch_one(&mut *conn)
                .await?;
            let question = Question {
                id: question_id(library_id, code, ""),
                code,
                library_id,
                library,
                folder,
                titles,
                files,
            };
            found.push((question, Vec::new()));
            continue;
        }
        let rows: Vec<(Uuid, Uuid, bool, String)> = sqlx::query_as(
            "SELECT f.id,m.library_path_id,m.reason='folder_empty',
                    CASE WHEN f.path LIKE '%/%' THEN split_part(f.path,'/',1) ELSE '' END
             FROM scan_missing m JOIN library_files f ON f.id=m.file_id
             WHERE f.library_id=$1 AND m.reason IN ('over_limit','folder_empty') AND f.status<>'missing'
             ORDER BY f.path",
        )
        .bind(library_id)
        .fetch_all(&mut *conn)
        .await?;
        if rows.is_empty() {
            continue;
        }
        let ids: Vec<Uuid> = rows.iter().map(|row| row.0).collect();
        let lost = lost(&mut conn, &ids).await?;
        // Each empty folder is a question of its own. The rest is one.
        let mut groups = BTreeMap::<(Uuid, Option<String>), (Vec<Uuid>, HashSet<String>)>::new();
        for (id, root, empty, top) in rows {
            let group = groups
                .entry((root, empty.then(|| top.clone())))
                .or_default();
            group.0.push(id);
            group.1.insert(top);
        }
        for ((root, empty), (files, mut tops)) in groups {
            let own: HashSet<Uuid> = files.iter().copied().collect();
            let titles = distinct(&lost, |file| own.contains(&file)) as i64;
            if titles == 0 {
                continue;
            }
            let code = if empty.is_some() {
                Code::FolderEmpty
            } else {
                Code::ManyMissing
            };
            let one = (tops.len() == 1).then(|| tops.drain().next()).flatten();
            let question = Question {
                id: question_id(root, code, empty.as_deref().unwrap_or_default()),
                code,
                library_id,
                library: library.clone(),
                folder: one.filter(|top| !top.is_empty()),
                titles,
                files: files.len() as i64,
            };
            found.push((question, files));
        }
    }
    Ok(found)
}

pub async fn questions(pool: &PgPool) -> Result<Vec<Question>> {
    Ok(asked(pool)
        .await?
        .into_iter()
        .map(|asked| asked.0)
        .collect())
}

/// Look again with a scan, or hide what a question names after one more look.
pub async fn answer(
    pool: &PgPool,
    by: crate::db::By<'_>,
    id: &str,
    answer: Answer,
    titles: i64,
) -> Result<std::result::Result<Answered, Unanswered>> {
    let Some((question, files)) = asked(pool)
        .await?
        .into_iter()
        .find(|asked| asked.0.id == id)
    else {
        return Ok(Err(Unanswered::Unknown));
    };
    let library = question.library_id;
    if matches!(answer, Answer::LookAgain) {
        let mut tx = riverqueue::database::begin_postgres(pool).await?;
        let scan = super::Scan::asked(library, false, false);
        let job_id = super::actions::request_scan(pool, &mut tx, by, scan).await?;
        tx.commit().await?;
        return Ok(Ok(Answered {
            job_id: Some(job_id),
            ..Answered::default()
        }));
    }
    if question.titles != titles {
        return Ok(Err(Unanswered::Changed));
    }
    let Some(mut guard) = super::scan_lock(library)
        .try_acquire(pool.acquire().await?)
        .await?
        .left()
    else {
        return Ok(Err(Unanswered::Busy));
    };
    let conn: &mut PgConnection = &mut guard;
    let folders = Folders::open(pool, conn, library).await?;
    let mut done = Answered::default();
    let mut unreadable = folders.0.is_empty();
    for (root, volume) in &folders.0 {
        let whole = question.code == Code::LibraryFolderEmpty;
        if whole {
            let listed = volume::answered(volume.list("".as_ref())).await;
            if !listed.is_ok_and(|names| names.is_ok_and(|names| names.is_empty())) {
                unreadable = true;
                continue;
            }
        }
        let rows: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT id,path FROM library_files WHERE library_path_id=$1 AND status<>'missing'
               AND ($2 OR id IN (SELECT unnest($3::uuid[]))) ORDER BY path",
        )
        .bind(root.id)
        .bind(whole)
        .bind(&files)
        .fetch_all(&mut *conn)
        .await?;
        if rows.is_empty() {
            continue;
        }
        let looked = async {
            let (files, found) = absent(&mut *conn, volume, rows, || false).await?;
            anyhow::Ok((files, found, root_identity(volume).await?))
        };
        let (files, found, identity) = match looked.await {
            Ok(looked) => looked,
            Err(error) if error.is::<sqlx::Error>() => return Err(error),
            Err(error) => {
                tracing::warn!(%library, "cannot look at missing files: {error:#}");
                unreadable = true;
                continue;
            }
        };
        done.hidden_files += files.len() as i64;
        done.found_files += found.len() as i64;
        for batch in files.chunks(BATCH) {
            let gone = Gone {
                root: root.id,
                identity: identity.clone(),
                files: batch.to_vec(),
            };
            mark(conn, library, &gone).await?;
        }
        // Answered, so none of these counts towards the next question.
        sqlx::query("DELETE FROM scan_missing WHERE file_id=ANY($1) OR file_id=ANY($2)")
            .bind(&files)
            .bind(&found)
            .execute(&mut *conn)
            .await?;
    }
    if done.hidden_files + done.found_files == 0 && unreadable {
        guard.release_now().await?;
        return Ok(Err(Unanswered::Unreadable));
    }
    remove_replaced(conn, library, &folders).await?;
    crate::db::audit_by(conn, by, "library.missing_confirmed", "library", library).await?;
    guard.release_now().await?;
    Ok(Ok(done))
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use super::*;

    #[test]
    fn a_question_is_asked_when_much_is_gone_at_once() {
        // Most of a small library, but not a few of it.
        assert!(!too_many(4, 5));
        assert!(!too_many(10, 12));
        assert!(too_many(11, 20));
        assert!(!too_many(11, 40));
        // A twentieth of a larger one, and never more than 500.
        assert!(!too_many(50, 400));
        assert!(too_many(51, 400));
        assert!(!too_many(100, 2_000));
        assert!(too_many(101, 2_000));
        assert!(!too_many(500, 300_000));
        assert!(too_many(501, 300_000));
    }

    /// One library in a folder of this computer, without a scan: rows and files
    /// are made as a scan and the reading of files leave them.
    struct Shelf {
        _postgres: crate::test_postgres::Postgres,
        _scratch: tempfile::TempDir,
        pool: PgPool,
        folder: PathBuf,
        library: Uuid,
        root: Uuid,
    }

    impl Shelf {
        async fn new(kind: &str) -> Result<Self> {
            let postgres = crate::test_postgres::Postgres::start().await;
            let (_, pool) = postgres.database("missing_files_test").await;
            crate::db::migrate(&pool).await?;
            let scratch = tempfile::tempdir()?;
            let folder = scratch.path().canonicalize()?.join("Shelf");
            fs::create_dir(&folder)?;
            let (library, root) = (Uuid::now_v7(), Uuid::now_v7());
            sqlx::query("INSERT INTO libraries(id,name,kind) VALUES($1,'Shelf',$2)")
                .bind(library)
                .bind(kind)
                .execute(&pool)
                .await?;
            sqlx::query("INSERT INTO library_paths(id,library_id,path) VALUES($1,$2,$3)")
                .bind(root)
                .bind(library)
                .bind(folder.to_str().unwrap())
                .execute(&pool)
                .await?;
            sqlx::query(
                "INSERT INTO libraries_config(library_id,library_path_id,key,value) VALUES($1,$2,'share_type','local')",
            )
            .bind(library)
            .bind(root)
            .execute(&pool)
            .await?;
            let shelf = Self {
                _postgres: postgres,
                _scratch: scratch,
                pool,
                folder,
                library,
                root,
            };
            let mut conn = shelf.pool.acquire().await?;
            let of = Root::for_library(&mut *conn, library).await?.remove(0);
            let volume = volume::open(&shelf.pool, &of, volume::Purpose::Scan).await?;
            let identity = root_identity(&volume).await?;
            inventory::save_root_identity(&mut conn, library, root, &identity).await?;
            Ok(shelf)
        }

        async fn title(&self, name: &str) -> Result<Uuid> {
            Ok(sqlx::query_scalar(
                "INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title)
                 VALUES($1,$2,'movie',$2,lower($2),$2) RETURNING id",
            )
            .bind(self.library)
            .bind(name)
            .fetch_one(&self.pool)
            .await?)
        }

        /// A file on disk with its row.
        async fn file(&self, path: &str, class: &str, title: Option<Uuid>) -> Result<Uuid> {
            let at = self.folder.join(path);
            fs::create_dir_all(at.parent().unwrap())?;
            fs::write(&at, path)?;
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO library_files(id,library_id,library_path_id,path,size_bytes,modified_at,class,content_stamp)
                 VALUES(uuidv7(),$1,$2,$3,1,now(),$4,uuidv7()::text) RETURNING id",
            )
            .bind(self.library)
            .bind(self.root)
            .bind(path)
            .bind(class)
            .fetch_one(&self.pool)
            .await?;
            if let Some(title) = title {
                sqlx::query(
                    "INSERT INTO entity_files(entity_id,file_id,library_id) VALUES($1,$2,$3)",
                )
                .bind(title)
                .bind(id)
                .bind(self.library)
                .execute(&self.pool)
                .await?;
            }
            Ok(id)
        }

        /// What a scan notes about files that it does not find.
        async fn not_found(&self, files: &[Uuid], reason: &str) -> Result<()> {
            sqlx::query(
                "INSERT INTO scan_missing(file_id,library_path_id,job_id,reason) SELECT unnest($1),$2,1,$3",
            )
            .bind(files)
            .bind(self.root)
            .bind(reason)
            .execute(&self.pool)
            .await?;
            Ok(())
        }

        pub async fn settle(&self) -> Result<Settled> {
            let mut conn = self.pool.acquire().await?;
            settle(&self.pool, &mut conn, self.library).await
        }

        /// Every row with its state, in the order of the paths.
        async fn rows(&self) -> Result<String> {
            Ok(sqlx::query_scalar(
                "SELECT coalesce(string_agg(path||':'||status,',' ORDER BY path,id),'') FROM library_files",
            )
            .fetch_one(&self.pool)
            .await?)
        }

        async fn play(&self, title: Uuid) -> Result<()> {
            sqlx::query(
                "WITH a AS (INSERT INTO accounts(username,password_hash) VALUES($1,'x') RETURNING id)
                 INSERT INTO account_items(account_id,entity_id,position,position_unit) SELECT id,$2,500,'ms' FROM a",
            )
            .bind(title.simple().to_string())
            .bind(title)
            .execute(&self.pool)
            .await?;
            Ok(())
        }
    }

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn replaced_files_leave_no_row_and_gone_ones_are_hidden_first() -> Result<()> {
        let shelf = Shelf::new("movies").await?;
        let (alpha, beta, gamma) = (
            shelf.title("Alpha").await?,
            shelf.title("Beta").await?,
            shelf.title("Gamma").await?,
        );
        let old = shelf
            .file("Alpha/Alpha 720p.mkv", "primary", Some(alpha))
            .await?;
        let words = shelf.file("Alpha/Alpha 720p.srt", "sidecar", None).await?;
        shelf
            .file("Alpha/Alpha 1080p.mkv", "primary", Some(alpha))
            .await?;
        let played = shelf.file("Beta/Beta.mkv", "primary", Some(beta)).await?;
        let notes = shelf.file("Beta/Beta.nfo", "sidecar", None).await?;
        shelf
            .file("Gamma/Gamma.mkv", "primary", Some(gamma))
            .await?;
        sqlx::query("UPDATE library_files SET inspection_pending=false")
            .execute(&shelf.pool)
            .await?;
        // Beta goes before anybody read it, which holds nothing up.
        sqlx::query("UPDATE library_files SET inspection_pending=true WHERE id=$1")
            .bind(played)
            .execute(&shelf.pool)
            .await?;
        shelf.play(beta).await?;
        for path in [
            "Alpha/Alpha 720p.mkv",
            "Alpha/Alpha 720p.srt",
            "Beta/Beta.mkv",
            "Beta/Beta.nfo",
        ] {
            fs::remove_file(shelf.folder.join(path))?;
        }
        shelf
            .not_found(&[old, words, played, notes], "gone")
            .await?;

        let settled = shelf.settle().await?;
        assert_eq!(
            (settled.hidden_files, settled.hidden_titles, settled.asked),
            (4, 1, 0)
        );
        // The better file stays alone. Beta keeps its rows for some days.
        assert_eq!(settled.replaced.files, 2);
        assert_eq!(
            shelf.rows().await?,
            "Alpha/Alpha 1080p.mkv:ok,Beta/Beta.mkv:missing,Beta/Beta.nfo:missing,Gamma/Gamma.mkv:ok"
        );
        // Nothing is left to do, and a day is not thirty.
        assert_eq!(shelf.settle().await?, Settled::default());
        assert_eq!(
            expire(&shelf.pool, shelf.library, Rows::Older(30)).await?,
            Some(Removed::default())
        );

        // Twenty days of the thirty were without an answer of the folder.
        for (since, answered, files) in [(40, 20, 0), (60, 20, 2)] {
            sqlx::query("UPDATE library_files SET missing_since=now()-make_interval(days=>$1) WHERE status='missing'")
                .bind(since)
                .execute(&shelf.pool)
                .await?;
            sqlx::query("UPDATE library_paths SET answered_at=now()-make_interval(days=>$1)")
                .bind(answered)
                .execute(&shelf.pool)
                .await?;
            let removed = expire(&shelf.pool, shelf.library, Rows::Older(30))
                .await?
                .unwrap();
            assert_eq!(removed.files, files, "{since} days");
        }
        // The title was played, so it stays, hidden, and has its file again.
        let position: i64 = sqlx::query_scalar(
            "SELECT position FROM account_items WHERE position_unit IS NOT NULL AND entity_id=$1",
        )
        .bind(beta)
        .fetch_one(&shelf.pool)
        .await?;
        assert_eq!(position, 500);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn a_disk_that_may_be_away_is_a_question() -> Result<()> {
        let shelf = Shelf::new("movies").await?;
        let mut files = Vec::new();
        for number in 0..15 {
            let title = shelf.title(&format!("Film {number}")).await?;
            files.push(
                shelf
                    .file(&format!("Films/{number}.mkv"), "primary", Some(title))
                    .await?,
            );
        }
        sqlx::query("UPDATE library_files SET inspection_pending=false")
            .execute(&shelf.pool)
            .await?;
        sqlx::query("UPDATE entities SET available=true")
            .execute(&shelf.pool)
            .await?;
        // The folder is there and shows nothing: it is not decided here.
        for number in 0..15 {
            fs::remove_file(shelf.folder.join(format!("Films/{number}.mkv")))?;
        }
        shelf.not_found(&files, "folder_empty").await?;
        let settled = shelf.settle().await?;
        assert_eq!((settled.hidden_files, settled.asked), (0, 15));
        // Every title is gone, and that says it all: it stays one question.

        let asked = questions(&shelf.pool).await?;
        assert_eq!(asked.len(), 1);
        assert_eq!((asked[0].code, asked[0].titles), (Code::FolderEmpty, 15));
        assert_eq!(asked[0].folder.as_deref(), Some("Films"));
        // One is back, and the answer has to name what was shown.
        fs::write(shelf.folder.join("Films/14.mkv"), "back")?;
        let id = &asked[0].id;
        let by = || crate::db::By::CommandLine("test");
        let done = answer(&shelf.pool, by(), id, Answer::Gone, 3).await?;
        assert!(matches!(done, Err(Unanswered::Changed)));
        let done = answer(&shelf.pool, by(), id, Answer::Gone, 15)
            .await?
            .unwrap();
        assert_eq!((done.hidden_files, done.found_files), (14, 1));
        assert!(questions(&shelf.pool).await?.is_empty());

        // A folder that is another one now answers nothing about its files.
        sqlx::query("UPDATE library_files SET status='missing',missing_since=now()-interval '1 year' WHERE id=$1")
            .bind(files[0])
            .execute(&shelf.pool)
            .await?;
        let away = shelf.folder.with_file_name("Away");
        fs::rename(&shelf.folder, &away)?;
        assert_eq!(
            expire(&shelf.pool, shelf.library, Rows::All).await?,
            Some(Removed::default())
        );
        fs::create_dir(&shelf.folder)?;
        assert_eq!(
            expire(&shelf.pool, shelf.library, Rows::All).await?,
            Some(Removed::default())
        );
        Ok(())
    }
}
