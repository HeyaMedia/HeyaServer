//! Network storage is scanned one top folder at a time, so a scan keeps its
//! place over restarts. A settled folder is saved and not listed again by the
//! same job. No folder marks a file missing: it records candidates, and the end
//! of the scan decides about them all.
pub(super) use ::server::library::scan::folders::{absent_count, look, unread_count, waiting};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use futures_util::{StreamExt, stream};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::*;
use crate::library::inventory::{BootstrapRoot, Snapshot};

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
    // What was hidden counts for a day with what this scan does not find.
    sqlx::query(
        "DELETE FROM scan_missing WHERE library_path_id=$1 AND reason='marked'
           AND found_at<now()-interval '1 day'",
    )
    .bind(root.id)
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
                        tracing::warn!(target: "heya::library::scan::folders", library_id=%library.id, folder=%name, error=%format!("{error:#}"), "could not read a folder");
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
                tracing::info!(target: "heya::library::scan::folders",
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
        tracing::info!(target: "heya::library::scan::folders", library_id=%library.id, path_id=%root.id, completed=done.len(), total, round, "settled folders");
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
        tracing::warn!(target: "heya::library::scan::folders", library_id=%library.id, path_id=%root.id, folder=%name, %reason, "folder left as it was");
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
    let mut tx = crate::db::begin_found(conn).await?;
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
    let mut tx = crate::db::begin_found(conn).await?;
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

#[cfg(test)]
mod tests {
    use ::server::library::scan::folders::{AFTER_LOOK, HELD, Refused};
    use std::{fs, time::SystemTime};

    use super::*;
    use crate::library::{Kind, confirm_held as confirm};

    fn episode(root: &Path, show: &str, number: u16) -> String {
        let path = format!("{show}/Season 01/{show}.S01E{number:02}.mkv");
        fs::create_dir_all(root.join(&path).parent().unwrap()).unwrap();
        fs::write(root.join(&path), b"synthetic network media").unwrap();
        path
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
                    "INSERT INTO task_runs(record_type,id,added_count,changed_count,missing_count,failed_count,
                     processed_count,reused_count,detected_count,online_count,started_at,library_id,task,queued_at,manual)
                     VALUES ('task',uuidv7(),0,0,0,0,0,0,0,0,now(),$1,'library_scan',now(),true) RETURNING id",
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
        assert_eq!(kept, format!("{removed}:gone,{emptied}:folder_empty"));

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
        // What follows a scan opens the folder as the server does.
        let opened = volume::open(&mut *conn, &root, volume::Purpose::Scan).await?;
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
        // Nothing is decided until the new files beside them were read.
        sqlx::query(
            "INSERT INTO library_files(id,library_id,library_path_id,path,size_bytes,modified_at,class,content_stamp,inspection_pending)
             VALUES(uuidv7(),$1,$2,'Beta/new.mkv',1,now(),'primary',uuidv7()::text,true)",
        )
        .bind(library.id)
        .bind(root.id)
        .execute(&mut *conn)
        .await?;
        let settled = crate::library::missing::settle(&pool, &mut conn, library.id).await?;
        assert_eq!(settled, Default::default());
        sqlx::query("DELETE FROM library_files WHERE path='Beta/new.mkv'")
            .execute(&mut *conn)
            .await?;
        sqlx::query("UPDATE library_files SET inspection_pending=false")
            .execute(&mut *conn)
            .await?;
        replace_after_the_next_look();
        let refused = crate::library::missing::settle(&pool, &mut conn, library.id).await;
        assert!(refused.is_err());
        put_back();
        let count: i64 = sqlx::query_scalar(missing).fetch_one(&mut *conn).await?;
        assert_eq!(count, 0);
        let after: String = sqlx::query_scalar(held).fetch_one(&mut *conn).await?;
        assert_eq!(after, kept);

        // The button in Administration.
        sqlx::query("UPDATE scan_missing SET reason='held' WHERE reason='gone'")
            .execute(&mut *conn)
            .await?;
        let kept: String = sqlx::query_scalar(held).fetch_one(&mut *conn).await?;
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
        // The refused try gives its lock back only once its connection is closed.
        let marked = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let answer = confirm(&pool, library.id, chrono::Utc::now(), total).await?;
                if !matches!(answer, Err(Refused::Busy)) {
                    return anyhow::Ok(answer);
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await??;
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
                 INSERT INTO file_details(file_id,key,value) SELECT id,'object_key',$7 FROM file",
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
                    "INSERT INTO task_runs(record_type,id,added_count,changed_count,missing_count,failed_count,
                     processed_count,reused_count,detected_count,online_count,started_at,library_id,task,queued_at,manual)
                     VALUES ('task',uuidv7(),0,0,0,0,0,0,0,0,now(),$1,'library_scan',now(),true) RETURNING id",
                )
                .bind(library.id)
                .fetch_one(&mut *conn)
                .await?,
                job: Some(job),
                cancelled: &cancelled,
                bootstrap: None,
                local: false,
            };
            let volume = volume::open_for_scan(&pool, &mut conn, &root).await?;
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
