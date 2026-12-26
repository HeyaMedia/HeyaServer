//! Network storage is scanned one top folder at a time, so a scan keeps its
//! place over restarts. A settled folder is saved and not listed again by the
//! same job. No folder marks a file missing: it records candidates, and the end
//! of the scan decides about them all.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Result, ensure};
use futures_util::{StreamExt, stream};
use serde::Serialize;
use sqlx::{Connection, PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::*;
use crate::library::inventory::{BootstrapRoot, Snapshot};

/// A scan settles folders and adds files but marks nothing missing: nothing is
/// to be marked missing by itself, only by an administrator. What a scan would
/// mark, it writes per top folder to the data directory. The limits and the
/// marking below are kept for the day this changes.
const HOLD_MISSING: bool = true;
/// One scan marks no more than this, nor more than 5 % of the library, without
/// an administrator. A small library may always lose a few.
const MOST_MISSING: i64 = 500;
const FEW_MISSING: i64 = 10;
/// Listings of one folder before it is left as it was.
const TRIES: usize = 4;
const PARALLEL: usize = 4;

struct Folder<'a> {
    library: &'a Library,
    path_id: Uuid,
    /// The job, or 0 for a run by hand, which settles nothing for later.
    job: i64,
    /// The saved file of each identity, when only one has it.
    identities: &'a HashMap<String, Option<Uuid>>,
}

fn identity(object_key: Option<&str>, stamp: &str) -> String {
    object_key.map_or_else(|| format!("s:{stamp}"), |key| format!("o:{key}"))
}

/// The folders of this root that a scan was asked for. `None` for all.
pub(super) fn only(args: &super::super::Scan, root: Uuid) -> Option<Vec<String>> {
    (!args.folders.is_empty()).then(|| {
        args.folders
            .iter()
            .filter(|(of, _)| *of == root)
            .map(|(_, name)| name.clone())
            .collect()
    })
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn scan(
    conn: &mut PgConnection,
    pool: &PgPool,
    library: &Library,
    root: &Root,
    volume: &Volume,
    options: bootstrap::Options,
    args: &super::super::Scan,
    run: &InventoryRun<'_>,
    report: &mut Report,
    prior: &HashMap<String, Previous>,
) -> Result<()> {
    let mut identities = HashMap::<String, Option<Uuid>>::new();
    for row in prior.values() {
        identities
            .entry(identity(row.object_key.as_deref(), &row.stamp))
            .and_modify(|one| *one = None)
            .or_insert(Some(row.id));
    }
    let folder = Folder {
        library,
        path_id: root.id,
        job: run.job.unwrap_or(0),
        identities: &identities,
    };
    let cancelled = run.cancelled;
    let mut view = Arc::new(
        bootstrap::read_view(cancelled, || BootstrapRoot::open(volume, library.kind)).await?,
    );
    let mut saved = bootstrap::begin(conn, root.id, &view.identity, options.restart).await?;
    let mut done: HashSet<String> = match run.job {
        Some(job) => sqlx::query_scalar(
            "SELECT branch_path FROM scan_checkpoints
             WHERE library_path_id=$1 AND relative_path='' AND branch_path<>'' AND settled_job=$2",
        )
        .bind(root.id)
        .bind(job)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect(),
        None => {
            sqlx::query("DELETE FROM scan_missing WHERE library_path_id=$1 AND job_id=0")
                .bind(root.id)
                .execute(&mut *conn)
                .await?;
            HashSet::new()
        }
    };
    // Markings count for the job that made them, over all its claims.
    sqlx::query(
        "DELETE FROM scan_missing WHERE library_path_id=$1 AND reason='marked' AND job_id<>$2",
    )
    .bind(root.id)
    .bind(folder.job)
    .execute(&mut *conn)
    .await?;
    let only: Option<HashSet<String>> =
        only(args, root.id).map(|names| names.into_iter().collect());
    let asked = |name: &str| only.as_ref().is_none_or(|only| only.contains(name));
    // Files of folders settled before a restart still count as found.
    let earlier: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM scan_checkpoints h JOIN scan_checkpoints f
           ON f.library_path_id=h.library_path_id AND f.branch_path=h.branch_path
         WHERE h.library_path_id=$1 AND h.relative_path='' AND h.settled_job=$2
           AND f.size_bytes IS NOT NULL",
    )
    .bind(root.id)
    .bind(folder.job)
    .fetch_one(&mut *conn)
    .await?;
    let mut seen_primary = false;
    // Files at the top of the root. They are cheap, and settle together.
    let mut loose = Snapshot::default();
    let mut left = BTreeMap::<String, String>::new();
    // Files of directories that are there but show nothing, by top folder.
    let mut emptied = HashMap::<String, Vec<Uuid>>::new();
    let loaded: HashSet<&str> = prior
        .values()
        .filter(|file| file.class == "primary")
        .filter_map(|file| Some(file.path.split_once('/')?.0))
        .collect();
    // Folders where the last scan left something out.
    let twins: HashSet<String> = sqlx::query_scalar(
        "SELECT DISTINCT branch_path FROM scan_checkpoints
         WHERE library_path_id=$1 AND skip_reason IN ('case_collision','unopenable','not_in_library')",
    )
    .bind(root.id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    for round in 1..=TRIES {
        let names = view.names()?;
        let mut pending: Vec<(usize, &String)> = names
            .iter()
            .enumerate()
            .filter(|(_, name)| asked(name) && !done.contains(*name))
            .collect();
        if pending.is_empty() {
            break;
        }
        let total = only.as_ref().map_or(names.len(), HashSet::len);
        // Folders that the library has nothing from yet, or not all of, come first.
        pending.sort_by_key(|(_, name)| loaded.contains(name.as_str()) && !twins.contains(*name));
        // Where a slow scan spends its time: reading the storage or saving.
        let mut spent = (Duration::ZERO, Duration::ZERO, 0, report.files);
        for group in pending.chunks(PARALLEL) {
            ensure!(!cancelled.is_cancelled(), "library scan cancelled");
            progress::report(
                &mut *conn,
                Progress::new(Task::LibraryScan, Some(library.id), Phase::Listing)
                    .named(group[0].1, None)
                    .count(done.len(), total, Unit::Folders)
                    .found(earlier as usize + report.files),
            )
            .await;
            let started = Instant::now();
            bootstrap::reconnect(cancelled, || view.clone().confirm()).await?;
            let listings: Vec<_> = group
                .iter()
                .map(|&(at, name)| {
                    let view = view.clone();
                    let expected = saved.get(name).cloned();
                    let name = name.clone();
                    async move {
                        let branch = bootstrap::reconnect(cancelled, || {
                            view.clone().observe_branch(at, expected.clone(), cancelled)
                        })
                        .await;
                        (name, branch)
                    }
                })
                .collect();
            let listings: Vec<_> = stream::iter(listings).buffered(PARALLEL).collect().await;
            // The root must still be the same after the folders were read.
            bootstrap::reconnect(cancelled, || view.clone().confirm()).await?;
            spent.0 += started.elapsed();
            let started = Instant::now();
            for (name, branch) in listings {
                ensure!(!cancelled.is_cancelled(), "library scan cancelled");
                let branch = match branch {
                    Ok(branch) => branch,
                    // Storage that stays away ends this claim, not the scan.
                    Err(error) if volume::unreachable(&error) => return Err(error),
                    Err(error) => {
                        tracing::warn!(library_id=%library.id, folder=%name, error=%format!("{error:#}"), "could not read a folder");
                        left.insert(name, failure_code(&error).to_owned());
                        continue;
                    }
                };
                if saved.get(&name) != Some(&branch.fingerprint) {
                    if bootstrap::hides_saved_paths(conn, root.id, &name, &branch.snapshot).await? {
                        left.insert(name, "names_hidden".into());
                        continue;
                    }
                    bootstrap::save_branch(
                        conn,
                        root.id,
                        &name,
                        &branch.fingerprint,
                        &branch.snapshot,
                    )
                    .await?;
                    saved.insert(name.clone(), branch.fingerprint.clone());
                }
                let mut snapshot = branch.snapshot;
                if snapshot.files.len() == 1 && snapshot.files[0].path == name {
                    seen_primary |= snapshot.files[0].class == "primary";
                    loose.files.append(&mut snapshot.files);
                    done.insert(name);
                    continue;
                }
                seen_primary |= snapshot.files.iter().any(|file| file.class == "primary");
                let previous = rows_under(conn, root.id, &name).await?;
                let empty = publish(
                    conn,
                    pool,
                    &folder,
                    &view,
                    volume,
                    args,
                    run,
                    report,
                    &snapshot,
                    previous,
                    Some(&name),
                    &HashSet::new(),
                )
                .await?;
                if empty.is_empty() {
                    emptied.remove(&name);
                    left.remove(&name);
                    done.insert(name);
                } else {
                    emptied.insert(name.clone(), empty);
                    left.insert(name, "folder_empty".into());
                }
            }
            spent.1 += started.elapsed();
            spent.2 += group.len();
            if spent.2 >= 100 {
                tracing::info!(
                    library_id=%library.id,
                    folders = spent.2,
                    listing_ms = spent.0.as_millis() as u64,
                    saving_ms = spent.1.as_millis() as u64,
                    files = report.files - spent.3,
                    "scan pace"
                );
                spent = (Duration::ZERO, Duration::ZERO, 0, report.files);
            }
        }
        tracing::info!(library_id=%library.id, path_id=%root.id, completed=done.len(), total, round, "settled folders");
        view = Arc::new(bootstrap::read_view(cancelled, || view.refresh()).await?);
    }
    // The end: the names once more.
    view = Arc::new(bootstrap::read_view(cancelled, || view.refresh()).await?);
    let names: HashSet<String> = view.names()?.into_iter().collect();
    for name in &names {
        if asked(name) && !done.contains(name) && !left.contains_key(name) {
            left.insert(name.clone(), "appeared_late".into());
        }
    }
    let existing = prior
        .values()
        .any(|f| f.current() && matches!(f.class.as_str(), "primary" | "extra"));
    let settled_primary: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM scan_checkpoints h JOIN library_files f
             ON f.library_path_id=h.library_path_id AND f.path>=h.branch_path||'/'
             AND f.path<h.branch_path||'0'
           WHERE h.library_path_id=$1 AND h.relative_path='' AND h.settled_job=$2
             AND f.class='primary' AND f.status<>'missing')",
    )
    .bind(root.id)
    .bind(folder.job)
    .fetch_one(&mut *conn)
    .await?;
    // Some folders alone may well have no media left. The root is proven.
    ensure!(
        args.allow_empty || only.is_some() || !existing || seen_primary || settled_primary,
        "no primary media found, previous scan preserved. Check the library root or use --allow-empty"
    );
    // Loose files, and everything under a top name that is gone.
    let gone: HashSet<&str> = prior
        .values()
        .filter(|row| row.current())
        .filter_map(|row| row.path.split_once('/').map(|(top, _)| top))
        .filter(|top| asked(top) && !names.contains(*top))
        .collect();
    let mut previous = loose_rows(conn, root.id).await?;
    previous.retain(|path, _| asked(path));
    for top in gone {
        previous.extend(rows_under(conn, root.id, top).await?);
    }
    // A top name that was left as it was, or appeared late, loses nothing.
    let keep: HashSet<String> = left.keys().cloned().collect();
    publish(
        conn, pool, &folder, &view, volume, args, run, report, &loose, previous, None, &keep,
    )
    .await?;
    // A folder that stayed empty through every try waits for an administrator.
    let emptied: Vec<Uuid> = emptied.into_values().flatten().collect();
    if !emptied.is_empty() {
        sqlx::query(
            "INSERT INTO scan_missing(file_id,library_path_id,job_id,reason)
             SELECT id,$2,$3,'folder_empty' FROM library_files WHERE id=ANY($1) AND status<>'missing'
             ON CONFLICT(file_id) DO UPDATE SET job_id=excluded.job_id,reason=excluded.reason",
        )
        .bind(emptied)
        .bind(root.id)
        .bind(folder.job)
        .execute(&mut *conn)
        .await?;
    }
    for (name, reason) in &left {
        tracing::warn!(library_id=%library.id, path_id=%root.id, folder=%name, %reason, "folder left as it was");
    }
    report.folders_left += left.len();
    // What earlier claims of this scan read counts too.
    report.files += earlier as usize;
    Ok(())
}

/// Name the top folders that show media on the storage and have none of it in
/// the library. Call it while the scan's listing is still saved.
pub(super) async fn note_absent(
    conn: &mut PgConnection,
    path_id: Uuid,
    kind: crate::library::Kind,
    only: Option<&[String]>,
) -> Result<()> {
    let mut tx = conn.begin().await?;
    sqlx::query(
        "DELETE FROM scan_checkpoints WHERE library_path_id=$1 AND skip_reason='not_in_library'
           AND ($2::text[] IS NULL OR branch_path=ANY($2))",
    )
    .bind(path_id)
    .bind(only)
    .execute(&mut *tx)
    .await?;
    // Files at the top of the root are no folders.
    let files: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.branch_path,c.relative_path FROM scan_checkpoints h
         JOIN scan_checkpoints c ON c.library_path_id=h.library_path_id AND c.branch_path=h.branch_path
         WHERE h.library_path_id=$1 AND h.relative_path='' AND h.branch_path<>''
           AND ($2::text[] IS NULL OR h.branch_path=ANY($2))
           AND c.size_bytes IS NOT NULL AND c.relative_path<>c.branch_path
           AND NOT EXISTS (SELECT FROM library_files f WHERE f.library_path_id=$1
               AND f.path>=h.branch_path||'/' AND f.path<h.branch_path||'0'
               AND f.class='primary' AND f.status<>'missing')",
    )
    .bind(path_id)
    .bind(only)
    .fetch_all(&mut *tx)
    .await?;
    let absent: BTreeSet<String> = files
        .into_iter()
        .filter(|(_, path)| {
            inventory::classify(kind, Path::new(path)).is_some_and(|(class, _)| class == "primary")
        })
        .map(|(folder, _)| folder)
        .collect();
    sqlx::query(
        "INSERT INTO scan_checkpoints (library_path_id,branch_path,relative_path,skip_reason)
         SELECT $1,name,name,'not_in_library' FROM unnest($2::text[]) name
         ON CONFLICT DO NOTHING",
    )
    .bind(path_id)
    .bind(absent.into_iter().collect::<Vec<_>>())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// How many folders the last scan found media in and took none of it from.
pub(super) async fn absent_count(
    db: impl sqlx::PgExecutor<'_>,
    library_id: Uuid,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT count(*) FROM scan_checkpoints c JOIN library_paths p ON p.id=c.library_path_id
         WHERE p.library_id=$1 AND c.skip_reason='not_in_library'",
    )
    .bind(library_id)
    .fetch_one(db)
    .await
}

/// Save what one folder shows, and remember what it no longer shows. Returns
/// the files of directories that are there and list nothing; the folder is
/// then not settled.
#[allow(clippy::too_many_arguments)]
async fn publish(
    conn: &mut PgConnection,
    pool: &PgPool,
    folder: &Folder<'_>,
    view: &Arc<BootstrapRoot>,
    volume: &Volume,
    args: &super::super::Scan,
    run: &InventoryRun<'_>,
    report: &mut Report,
    snapshot: &Snapshot,
    mut previous: HashMap<String, Previous>,
    name: Option<&str>,
    keep: &HashSet<String>,
) -> Result<Vec<Uuid>> {
    let own: HashSet<Uuid> = previous.values().map(|row| row.id).collect();
    // A file that left another folder keeps its ID. Proof: the old name is gone.
    for row in moved_in(conn, folder, volume, snapshot, &previous).await? {
        previous.insert(row.path.clone(), row);
    }
    let (added, changed) = (report.added, report.changed());
    let plan = plan(
        folder.library,
        args,
        snapshot,
        &previous,
        &HashSet::new(),
        report,
    );
    let (added, changed) = (report.added - added, report.changed() - changed);
    let listed: HashSet<&str> = snapshot
        .files
        .iter()
        .map(|file| parent(&file.path))
        .collect();
    // Asked after moves: a directory that is gone is an ordinary removal.
    let mut present_directory = HashMap::<&str, bool>::new();
    let (mut candidates, mut empty) = (Vec::new(), Vec::new());
    for row in previous.values() {
        let top = row.path.split('/').next().unwrap_or_default();
        if !own.contains(&row.id) || !plan.missing.contains(&row.id) || keep.contains(top) {
            continue;
        }
        let directory = parent(&row.path);
        let shows_nothing = !directory.is_empty()
            && !listed.contains(directory)
            && match present_directory.get(directory) {
                Some(&there) => there,
                None => {
                    let there = !absent(volume, directory).await?;
                    present_directory.insert(directory, there);
                    there
                }
            };
        if shows_nothing {
            empty.push(row.id);
        } else {
            candidates.push(row.id);
        }
    }
    // Seen again, also under another path: no longer a candidate.
    let present: Vec<Uuid> = own
        .iter()
        .copied()
        .filter(|id| !plan.missing.contains(id))
        .chain(plan.changes.iter().map(|change| change.id))
        .collect();
    let changes = !plan.changes.is_empty() || !plan.retire.is_empty() || !plan.detach.is_empty();
    // After the last look at the storage whose result is written, and before
    // the library is locked.
    volume::answered(view.clone().confirm()).await??;
    let mut tx = conn.begin().await?;
    // A folder where nothing changed takes no lock and queues nothing.
    if changes {
        crate::library::lock_live(&mut tx, folder.library.id).await?;
        apply(&mut tx, pool, folder.library, folder.path_id, &plan, false).await?;
        add_counts(&mut tx, run.id, added, changed, 0).await?;
    }
    sqlx::query("DELETE FROM scan_missing WHERE file_id=ANY($1) AND reason<>'marked'")
        .bind(&present)
        .execute(&mut *tx)
        .await?;
    if !candidates.is_empty() {
        sqlx::query(
            "INSERT INTO scan_missing(file_id,library_path_id,job_id,reason)
             SELECT unnest($1::uuid[]),$2,$3,'gone'
             ON CONFLICT(file_id) DO UPDATE SET job_id=excluded.job_id,reason=excluded.reason",
        )
        .bind(&candidates)
        .bind(folder.path_id)
        .bind(folder.job)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(name) = name.filter(|_| empty.is_empty()) {
        sqlx::query(
            "UPDATE scan_checkpoints SET settled_job=nullif($3,0),settled_at=now()
             WHERE library_path_id=$1 AND branch_path=$2 AND relative_path=''",
        )
        .bind(folder.path_id)
        .bind(name)
        .bind(folder.job)
        .execute(&mut *tx)
        .await?;
    }
    if changes || name.is_none() {
        inventory::save_root_identity(&mut tx, folder.library.id, folder.path_id, &view.identity)
            .await?;
    }
    ensure!(!run.cancelled.is_cancelled(), "library scan cancelled");
    tx.commit().await?;
    super::date_files(conn, &plan.undated, run.cancelled).await?;
    Ok(empty)
}

async fn moved_in(
    conn: &mut PgConnection,
    folder: &Folder<'_>,
    volume: &Volume,
    snapshot: &Snapshot,
    previous: &HashMap<String, Previous>,
) -> Result<Vec<Previous>> {
    let observed: HashSet<&str> = snapshot.files.iter().map(|f| f.path.as_str()).collect();
    let candidates: Vec<Uuid> = snapshot
        .files
        .iter()
        .filter(|file| !previous.contains_key(&file.path))
        .filter_map(|file| {
            *folder
                .identities
                .get(&identity(file.object_key.as_deref(), &file.stamp))?
        })
        .collect();
    let mut moved = Vec::new();
    for row in rows_by_id(conn, folder.path_id, &candidates).await? {
        if previous.contains_key(&row.path) || observed.contains(row.path.as_str()) {
            continue;
        }
        if absent(volume, &row.path).await? {
            moved.push(row);
        }
    }
    Ok(moved)
}

/// Only the storage saying so counts. A late answer is an error.
async fn absent(volume: &Volume, path: &str) -> Result<bool> {
    Ok(look(volume, path).await?.is_none())
}

async fn look(volume: &Volume, path: &str) -> Result<Option<volume::Stat>> {
    let found = match volume.stat(Path::new(path)).await {
        Ok(stat) => Some(stat),
        Err(volume::Error::NotFound(_)) => None,
        Err(error) => return Err(error.into()),
    };
    #[cfg(test)]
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
async fn gone(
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
#[cfg(test)]
thread_local! {
    static AFTER_LOOK: std::cell::Cell<Option<Box<dyn FnOnce()>>> = Default::default();
}

/// Decide about the candidates of this scan of one root.
pub(super) async fn settle_missing(
    conn: &mut PgConnection,
    library: &Library,
    root: &Root,
    volume: &Volume,
    allow_empty: bool,
    run: &InventoryRun<'_>,
    report: &mut Report,
) -> Result<()> {
    let job = run.job.unwrap_or(0);
    let (all, files): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM scan_missing m JOIN library_files f ON f.id=m.file_id
                 WHERE f.library_id=$1 AND m.job_id=$2 AND (f.status<>'missing' OR m.reason='marked')),
                (SELECT count(*) FROM library_files WHERE library_id=$1 AND status<>'missing')",
    )
    .bind(library.id)
    .bind(job)
    .fetch_one(&mut *conn)
    .await?;
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT f.id,f.path FROM scan_missing m JOIN library_files f ON f.id=m.file_id
         WHERE m.library_path_id=$1 AND m.job_id=$2 AND m.reason='gone' AND f.status<>'missing'
         ORDER BY f.path",
    )
    .bind(root.id)
    .bind(job)
    .fetch_all(&mut *conn)
    .await?;
    if HOLD_MISSING {
        write_held(conn, library, job).await?;
        sqlx::query("UPDATE scan_missing SET reason='held' WHERE library_path_id=$1 AND job_id=$2 AND reason='gone'")
            .bind(root.id)
            .bind(job)
            .execute(&mut *conn)
            .await?;
        report.missing_held += rows.len();
        return Ok(());
    }
    if all > MOST_MISSING.min((files / 20).max(FEW_MISSING)) {
        sqlx::query(
            "UPDATE scan_missing m SET reason='over_limit' FROM library_files f
                     WHERE f.id=m.file_id AND f.library_id=$1 AND m.job_id=$2 AND m.reason='gone'",
        )
        .bind(library.id)
        .bind(job)
        .execute(&mut *conn)
        .await?;
        tracing::warn!(library_id=%library.id, files=all, "too many files would be marked missing, none marked");
        report.missing_held += rows.len();
        return Ok(());
    }
    mark_absent(conn, library, root, volume, allow_empty, rows, run, report).await
}

/// Mark those of the candidates that the storage still does not have.
#[allow(clippy::too_many_arguments)]
async fn mark_absent(
    conn: &mut PgConnection,
    library: &Library,
    root: &Root,
    volume: &Volume,
    allow_empty: bool,
    rows: Vec<(Uuid, String)>,
    run: &InventoryRun<'_>,
    report: &mut Report,
) -> Result<()> {
    // An empty mount point in place of the share would answer "not found" to
    // everything, so the root must still be the saved one.
    if !allow_empty {
        same_root(conn, root.id, volume).await?;
    }
    // Ask the storage once more about each.
    let (gone, _) = self::gone(conn, volume, rows, || run.cancelled.is_cancelled()).await?;
    if gone.is_empty() {
        return Ok(());
    }
    // Nothing is marked unless the root answers as the saved one after the
    // looks that did not find the files.
    let identity = match allow_empty {
        true => None,
        false => Some(root_identity(volume).await?),
    };
    let mut tx = conn.begin().await?;
    mark(&mut tx, library.id, root.id, &gone).await?;
    add_counts(&mut tx, run.id, 0, 0, gone.len()).await?;
    if let Some(identity) = identity {
        inventory::check_root_identity(&mut tx, root.id, &identity).await?;
    }
    tx.commit().await?;
    report.missing += gone.len();
    Ok(())
}

/// Asks the storage, so never call it inside a transaction that holds a lock.
async fn root_identity(volume: &Volume) -> Result<String> {
    Ok(volume::answered(volume.identity()).await??.stable)
}

async fn same_root(conn: &mut PgConnection, path_id: Uuid, volume: &Volume) -> Result<()> {
    let identity = root_identity(volume).await?;
    inventory::check_root_identity(conn, path_id, &identity).await
}

/// Mark files missing. Their records, matches, ratings and plays stay.
pub(in crate::library) async fn mark(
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
        "UPDATE library_files a SET primary_file_id=NULL FROM library_files p
         WHERE a.library_path_id=$1 AND a.primary_file_id=p.id
           AND (p.status='missing' OR p.class<>'primary')",
    )
    .bind(path_id)
    .execute(&mut **tx)
    .await?;
    catalog::reconcile_availability(tx, library_id, &items).await?;
    // Kept, so that the limit counts them for the rest of this job.
    sqlx::query("UPDATE scan_missing SET reason='marked' WHERE file_id=ANY($1)")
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
    /// `held` (marking is switched off), `over_limit` or `folder_empty`.
    reason: String,
    found_at: crate::Timestamp,
}

const HELD: &str = "FROM scan_missing m JOIN library_files f ON f.id=m.file_id
    WHERE f.library_id=$1 AND m.reason IN ('held','over_limit','folder_empty') AND f.status<>'missing'";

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

pub(crate) async fn held(pool: &PgPool, library_id: Uuid, limit: i64, offset: i64) -> Result<Held> {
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
    marked: usize,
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

pub(crate) async fn unread(pool: &PgPool, library_id: Uuid) -> Result<Unread> {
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

pub(crate) async fn unread_count(
    db: impl sqlx::PgExecutor<'_>,
    library_id: Uuid,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) {UNREAD}")))
        .bind(library_id)
        .fetch_one(db)
        .await
}

/// An administrator's answer to the held files they were shown: those found up
/// to `as_of`, `total` of them. Asks the storage for each once more and marks
/// those that are not there.
pub(crate) async fn confirm(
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
            let volume = Volume::open(pool, &root, volume::Purpose::Scan).await?;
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
        }
        inventory::check_root_identity(&mut tx, root.id, &identity).await?;
        tx.commit().await?;
        result.marked += gone.len();
        result.found += found.len();
    }
    guard.release_now().await?;
    Ok(Ok(result))
}

/// What would be marked, per top folder, for someone to read.
async fn write_held(conn: &mut PgConnection, library: &Library, job: i64) -> Result<()> {
    let rows: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT split_part(f.path,'/',1),count(*),m.reason
         FROM scan_missing m JOIN library_files f ON f.id=m.file_id
         WHERE f.library_id=$1 AND m.job_id=$2 AND f.status<>'missing'
         GROUP BY 1,3 ORDER BY 2 DESC,1",
    )
    .bind(library.id)
    .bind(job)
    .fetch_all(conn)
    .await?;
    let total: i64 = rows.iter().map(|row| row.1).sum();
    if total == 0 {
        return Ok(());
    }
    let mut text = format!("total\t{total}\nfiles\treason\ttop folder\n");
    for (folder, count, reason) in rows {
        text.push_str(&format!("{count}\t{reason}\t{folder}\n"));
    }
    let directory = crate::storage::dir("scan-reports");
    tokio::fs::create_dir_all(&directory).await?;
    tokio::fs::write(
        directory.join(format!("missing-{}-{job}.tsv", library.id)),
        text,
    )
    .await?;
    Ok(())
}

/// How long a report of held files stays when a newer one of its library exists.
const REPORT_DAYS: u64 = 14;

/// Remove old reports of held files. The newest of each library stays.
pub(crate) async fn sweep_reports() -> Result<usize> {
    sweep(&crate::storage::dir("scan-reports"), SystemTime::now()).await
}

async fn sweep(directory: &Path, now: SystemTime) -> Result<usize> {
    let mut entries = match tokio::fs::read_dir(directory).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    let mut reports = HashMap::<Uuid, Vec<(SystemTime, PathBuf)>>::new();
    while let Some(entry) = entries.next_entry().await? {
        // Only files named as `write_held` names them.
        let name = entry.file_name();
        let Some(library) = name
            .to_str()
            .and_then(|name| name.strip_prefix("missing-")?.strip_suffix(".tsv"))
            .and_then(|name| Uuid::try_parse(name.get(..36)?).ok())
        else {
            continue;
        };
        let written = entry.metadata().await?.modified()?;
        reports
            .entry(library)
            .or_default()
            .push((written, entry.path()));
    }
    let keep = Duration::from_secs(REPORT_DAYS * 24 * 60 * 60);
    let mut removed = 0;
    for mut files in reports.into_values() {
        files.sort();
        files.pop();
        for (written, file) in files {
            if now.duration_since(written).is_ok_and(|age| age > keep) {
                tokio::fs::remove_file(file).await?;
                removed += 1;
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::library::Kind;

    fn episode(root: &Path, show: &str, number: u16) -> String {
        let path = format!("{show}/Season 01/{show}.S01E{number:02}.mkv");
        fs::create_dir_all(root.join(&path).parent().unwrap()).unwrap();
        fs::write(root.join(&path), b"synthetic network media").unwrap();
        path
    }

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
    async fn old_reports_of_held_files_are_removed() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let now = SystemTime::now();
        let day = Duration::from_secs(24 * 60 * 60);
        let report = |library: u128, job: u32, days: u32| {
            let file = folder
                .path()
                .join(format!("missing-{}-{job}.tsv", Uuid::from_u128(library)));
            let handle = fs::File::create(&file).unwrap();
            handle.set_modified(now - day * days).unwrap();
            file
        };
        // The newest of a library stays however old it is.
        let only = report(1, 1, 90);
        let (old, recent, newest) = (report(2, 2, 30), report(2, 3, 5), report(2, 4, 1));
        let other = folder.path().join("notes.tsv");
        fs::write(&other, "kept")?;
        assert_eq!(sweep(folder.path(), now).await?, 1);
        assert!(!old.exists());
        assert!(
            [only, recent, newest, other]
                .iter()
                .all(|file| file.exists())
        );
        assert_eq!(sweep(&folder.path().join("none"), now).await?, 0);
        Ok(())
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

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn scan_keeps_its_place_and_marks_nothing_on_its_own() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("scan_folders_test").await;
        crate::db::migrate(&pool).await?;
        let mut conn = pool.acquire().await?;
        let scratch = tempfile::tempdir()?;
        let root_path = scratch.path().canonicalize()?.join("Shows");
        let removed = episode(&root_path, "Alpha", 1);
        episode(&root_path, "Alpha", 2);
        let emptied = episode(&root_path, "Beta", 1);
        let library = Library {
            id: Uuid::now_v7(),
            name: "Synthetic folders".into(),
            kind: Kind::Tv,
        };
        sqlx::query("INSERT INTO libraries (id,name,kind) VALUES($1,$2,$3)")
            .bind(library.id)
            .bind(&library.name)
            .bind(library.kind)
            .execute(&mut *conn)
            .await?;
        sqlx::query("INSERT INTO library_paths (id,library_id,path) VALUES($1,$2,$3)")
            .bind(Uuid::now_v7())
            .bind(library.id)
            .bind(root_path.to_str().unwrap())
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "INSERT INTO libraries_config (library_id,library_path_id,key,value)
             SELECT library_id,id,'share_type','local' FROM library_paths WHERE library_id=$1",
        )
        .bind(library.id)
        .execute(&mut *conn)
        .await?;
        let root = Root::for_library(&mut *conn, library.id).await?.remove(0);
        let volume = Volume::fixture(&root_path);
        let args = serde_json::from_value(serde_json::json!({
            "id": library.id, "reprobe": false, "allow_empty": false
        }))?;
        let cancelled = tokio_util::sync::CancellationToken::new();
        let claim_of = async |conn: &mut PgConnection, job: i64, args: &_| -> Result<Report> {
            let run = InventoryRun {
                id: sqlx::query_scalar(
                    "INSERT INTO task_runs(library_id,task,queued_at,manual)
                     VALUES($1,'library_scan',now(),true) RETURNING id",
                )
                .bind(library.id)
                .fetch_one(&mut *conn)
                .await?,
                job: Some(job),
                cancelled: &cancelled,
                bootstrap: None,
                local: false,
            };
            let prior = previous(conn, root.id).await?;
            let mut report = Report::default();
            let options = bootstrap::Options {
                batch_size: 64,
                restart: false,
            };
            scan(
                conn,
                &pool,
                &library,
                &root,
                &volume,
                options,
                args,
                &run,
                &mut report,
                &prior,
            )
            .await?;
            settle_missing(conn, &library, &root, &volume, false, &run, &mut report).await?;
            Ok(report)
        };
        let claim = async |conn: &mut PgConnection, job: i64| claim_of(conn, job, &args).await;
        let settled = "SELECT count(*) FROM scan_checkpoints WHERE settled_job=$1";
        let missing = "SELECT count(*) FROM library_files WHERE status='missing'";
        let held = "SELECT coalesce(string_agg(f.path||':'||m.reason,',' ORDER BY f.path),'')
                    FROM scan_missing m JOIN library_files f ON f.id=m.file_id";

        assert_eq!(claim(&mut conn, 1).await?.added, 3);
        let count: i64 = sqlx::query_scalar(settled)
            .bind(1_i64)
            .fetch_one(&mut *conn)
            .await?;
        assert_eq!(count, 2);
        // The same job does not list a settled folder again.
        episode(&root_path, "Alpha", 3);
        assert_eq!(claim(&mut conn, 1).await?.added, 0);

        // The watcher asks for one folder. What changed in another waits, and
        // nothing of it counts as gone.
        let gamma = episode(&root_path, "Gamma", 1);
        let hidden = root_path.with_file_name("Hidden");
        fs::rename(root_path.join("Beta"), &hidden)?;
        let asked = super::super::super::Scan {
            folders: vec![(root.id, "Gamma".into())],
            ..serde_json::from_value(serde_json::to_value(&args)?)?
        };
        let report = claim_of(&mut conn, 7, &asked).await?;
        assert_eq!((report.added, report.folders_left), (1, 0));
        let candidates = "SELECT count(*) FROM scan_missing";
        let count: i64 = sqlx::query_scalar(candidates).fetch_one(&mut *conn).await?;
        assert_eq!(count, 0);
        fs::rename(&hidden, root_path.join("Beta"))?;
        // Its last file goes. The folder is still looked at alone.
        fs::remove_dir_all(root_path.join("Gamma"))?;
        claim_of(&mut conn, 8, &asked).await?;
        let gone: Vec<String> = sqlx::query_scalar(
            "SELECT f.path FROM scan_missing m JOIN library_files f ON f.id=m.file_id",
        )
        .fetch_all(&mut *conn)
        .await?;
        assert_eq!(gone, [gamma]);
        sqlx::query("DELETE FROM library_files WHERE path LIKE 'Gamma/%'")
            .execute(&mut *conn)
            .await?;

        // A removed file, and a directory that is there but shows nothing.
        fs::remove_file(root_path.join(&removed))?;
        fs::remove_file(root_path.join(&emptied))?;
        let report = claim(&mut conn, 2).await?;
        assert_eq!(report.added, 1);
        assert_eq!(report.folders_left, 1);
        let count: i64 = sqlx::query_scalar(missing).fetch_one(&mut *conn).await?;
        assert_eq!(count, 0);
        let kept: String = sqlx::query_scalar(held).fetch_one(&mut *conn).await?;
        assert_eq!(kept, format!("{removed}:held,{emptied}:folder_empty"));

        // A root that is replaced after the looks that did not find a file
        // marks nothing and forgets no candidate.
        let aside = root_path.with_file_name("Aside");
        let replace_after_the_next_look = || {
            let (root, aside) = (root_path.clone(), aside.clone());
            AFTER_LOOK.set(Some(Box::new(move || {
                fs::rename(&root, &aside).unwrap();
                fs::create_dir(&root).unwrap();
            })));
        };
        let put_back = || {
            fs::remove_dir(&root_path).unwrap();
            fs::rename(&aside, &root_path).unwrap();
        };
        // What the end of a scan does with its candidates.
        let rows: Vec<(Uuid, String)> =
            sqlx::query_as("SELECT id,path FROM library_files WHERE path=$1")
                .bind(&removed)
                .fetch_all(&mut *conn)
                .await?;
        let run = InventoryRun {
            id: Uuid::now_v7(),
            job: Some(2),
            cancelled: &cancelled,
            bootstrap: None,
            local: false,
        };
        let mut report = Report::default();
        replace_after_the_next_look();
        let refused = mark_absent(
            &mut conn,
            &library,
            &root,
            &volume,
            false,
            rows,
            &run,
            &mut report,
        )
        .await;
        assert!(refused.is_err());
        put_back();
        let count: i64 = sqlx::query_scalar(missing).fetch_one(&mut *conn).await?;
        assert_eq!(count, 0);
        let after: String = sqlx::query_scalar(held).fetch_one(&mut *conn).await?;
        assert_eq!(after, kept);

        // The button in Administration. It opens the folder as the server does.
        let opened = Volume::open(&mut *conn, &root, volume::Purpose::Scan).await?;
        sqlx::query("DELETE FROM libraries_config WHERE library_id=$1 AND key<>'share_type'")
            .bind(library.id)
            .execute(&mut *conn)
            .await?;
        inventory::save_root_identity(
            &mut conn,
            library.id,
            root.id,
            &opened.identity().await?.stable,
        )
        .await?;
        let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) {HELD}")))
            .bind(library.id)
            .fetch_one(&mut *conn)
            .await?;
        assert_eq!(total, 2);
        replace_after_the_next_look();
        let refused = confirm(&pool, library.id, chrono::Utc::now(), total).await;
        assert!(refused.is_err());
        put_back();
        let count: i64 = sqlx::query_scalar(missing).fetch_one(&mut *conn).await?;
        assert_eq!(count, 0);
        let after: String = sqlx::query_scalar(held).fetch_one(&mut *conn).await?;
        assert_eq!(after, kept);

        // With the root in place the same button marks both.
        let marked = confirm(&pool, library.id, chrono::Utc::now(), total).await?;
        assert!(marked.is_ok_and(|result| result.marked == 2));
        Ok(())
    }

    /// The share itself cannot be reached here, so its proven folder on this
    /// computer has to be enough for all of it.
    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn a_share_is_scanned_again_and_again_in_its_proven_folder() -> Result<()> {
        use std::os::unix::fs::MetadataExt;

        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("scan_proven_test").await;
        crate::db::migrate(&pool).await?;
        let mut conn = pool.acquire().await?;
        let scratch = tempfile::tempdir()?;
        let folder = scratch.path().canonicalize()?.join("Shows");
        let library = Library {
            id: Uuid::now_v7(),
            name: "Synthetic share".into(),
            kind: Kind::Tv,
        };
        sqlx::query("INSERT INTO libraries (id,name,kind) VALUES($1,$2,$3)")
            .bind(library.id)
            .bind(&library.name)
            .bind(library.kind)
            .execute(&mut *conn)
            .await?;
        let path_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO library_paths (id,library_id,path,local_path) VALUES($1,$2,'TV',$3)",
        )
        .bind(path_id)
        .bind(library.id)
        .bind(folder.to_str().unwrap())
        .execute(&mut *conn)
        .await?;
        // What an earlier version saved from the share, also of a scan that was
        // cut off.
        let proof = "ab".repeat(32);
        sqlx::query(
            "INSERT INTO libraries_config (library_id,library_path_id,key,value)
             SELECT $1,$2,key,value FROM (VALUES('share_type','smb'),('smb_host','127.0.0.1'),
                 ('smb_port','1'),('smb_share','media'),('scan_root_identity',$3)) v(key,value)",
        )
        .bind(library.id)
        .bind(path_id)
        .bind(&proof)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO scan_checkpoints(library_path_id,branch_path,relative_path,branch_fingerprint)
             VALUES($1,'','',$2)",
        )
        .bind(path_id)
        .bind(&proof)
        .execute(&mut *conn)
        .await?;
        for number in 1..=4 {
            let path = episode(&folder, "Alpha", number);
            let meta = fs::metadata(folder.join(&path))?;
            let ns = |at: SystemTime| {
                let ns = at.duration_since(SystemTime::UNIX_EPOCH).unwrap();
                ns.as_nanos() as i64 / 100 * 100
            };
            let modified = ns(meta.modified()?);
            let oldest = [meta.accessed()?, meta.created()?]
                .map(ns)
                .into_iter()
                .fold(modified, i64::min);
            let (url, id) = ("smb://127.0.0.1:1/media", (53 << 32) | meta.ino());
            sqlx::query(
                "WITH file AS (INSERT INTO library_files
                     (id,library_id,library_path_id,path,size_bytes,modified_at,probed_at,class,content_stamp)
                     VALUES(uuidv7(),$1,$2,$3,$4,to_timestamp($5::bigint/1e9),now(),'primary',$6) RETURNING id)
                 INSERT INTO library_files_details(file_id,key,value) SELECT id,'object_key',$7 FROM file",
            )
            .bind(library.id)
            .bind(path_id)
            .bind(&path)
            .bind(meta.len() as i64)
            .bind(modified)
            .bind(format!("{url}:smb:{id}:{}:{modified}", meta.len()))
            .bind(format!("{url}:{id}:{oldest}"))
            .execute(&mut *conn)
            .await?;
        }
        let root = Root::for_library(&mut *conn, library.id).await?.remove(0);
        let args = serde_json::from_value(serde_json::json!({
            "id": library.id, "reprobe": false, "allow_empty": false
        }))?;
        let cancelled = tokio_util::sync::CancellationToken::new();
        let mut claim = async |job: i64| -> Result<(usize, usize)> {
            let run = InventoryRun {
                id: sqlx::query_scalar(
                    "INSERT INTO task_runs(library_id,task,queued_at,manual)
                     VALUES($1,'library_scan',now(),true) RETURNING id",
                )
                .bind(library.id)
                .fetch_one(&mut *conn)
                .await?,
                job: Some(job),
                cancelled: &cancelled,
                bootstrap: None,
                local: false,
            };
            let volume = Volume::open_for_scan(&pool, &mut conn, &root).await?;
            let prior = previous(&mut conn, root.id).await?;
            let mut report = Report::default();
            let options = bootstrap::Options {
                batch_size: 64,
                restart: false,
            };
            scan(
                &mut conn,
                &pool,
                &library,
                &root,
                &volume,
                options,
                &args,
                &run,
                &mut report,
                &prior,
            )
            .await?;
            settle_missing(
                &mut conn,
                &library,
                &root,
                &volume,
                false,
                &run,
                &mut report,
            )
            .await?;
            Ok((report.added, report.changed()))
        };
        // Waiting for the share would take an hour.
        let look = Duration::from_secs(60);
        assert_eq!(tokio::time::timeout(look, claim(1)).await??, (0, 0));
        episode(&folder, "Beta", 1);
        assert_eq!(tokio::time::timeout(look, claim(2)).await??, (1, 0));
        // A finished scan leaves no proof behind, and the next one writes it.
        sqlx::query("DELETE FROM scan_checkpoints")
            .execute(&pool)
            .await?;
        episode(&folder, "Beta", 2);
        assert_eq!(tokio::time::timeout(look, claim(3)).await??, (1, 0));
        episode(&folder, "Gamma", 1);
        assert_eq!(tokio::time::timeout(look, claim(4)).await??, (1, 0));
        // Another file under the name of a video is another video. Details that
        // are written anew are the same file as before.
        let nfo = folder.join("Gamma/tvshow.nfo");
        fs::write(&nfo, "<tvshow/>")?;
        // The videos beside it are read anew. The four of Alpha have to stay as
        // they are, because they prove the folder.
        assert_eq!(tokio::time::timeout(look, claim(5)).await??.0, 1);
        let details = "SELECT id FROM library_files WHERE path='Gamma/tvshow.nfo'";
        let before: Uuid = sqlx::query_scalar(details).fetch_one(&pool).await?;
        let fresh = folder.join("Gamma/.heya-1.part");
        fs::write(&fresh, "<tvshow><title>Gamma</title></tvshow>")?;
        fs::rename(&fresh, &nfo)?;
        assert_eq!(tokio::time::timeout(look, claim(6)).await??.0, 0);
        let after: Vec<Uuid> = sqlx::query_scalar(details).fetch_all(&pool).await?;
        assert_eq!(after, [before]);
        let kept: i64 = sqlx::query_scalar(
            "SELECT size_bytes FROM library_files WHERE path='Gamma/tvshow.nfo' AND status='ok'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(kept, 37);

        let saved: Vec<String> = sqlx::query_scalar(
            "SELECT branch_fingerprint FROM scan_checkpoints WHERE branch_path=''",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(saved, [proof]);
        let missing: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM scan_missing)
                 +(SELECT count(*) FROM library_files WHERE status='missing')",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(missing, 0);
        Ok(())
    }
}
