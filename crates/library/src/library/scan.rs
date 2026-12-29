use ::server::library::scan::retire;
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, PgPool, Postgres, QueryBuilder, Transaction};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    Library, bootstrap, catalog, deferred, inventory,
    progress::{self, Phase, Progress, Task, Unit},
    scan_summary::ScanCounts,
    volume::{self, Root, Volume},
};
use heya_media::companions;

mod folders;

#[derive(Debug, Default, Serialize, schemars::JsonSchema)]
#[schemars(rename = "ScanReport")]
pub struct Report {
    pub(super) library: String,
    /// Top folders that could not be settled and stayed as they were.
    folders_left: usize,
    /// Files that were not seen and were not marked missing.
    pub(super) missing_held: usize,
    pub(super) files: usize,
    classes: BTreeMap<&'static str, usize>,
    identified: usize,
    needs_review: usize,
    invalid_media: usize,
    invalid_sidecars: usize,
    probes: usize,
    pending_probes: usize,
    skipped_names: usize,
    ambiguous_names: usize,
    /// Names that a network mount lists but cannot open.
    unopenable_names: usize,
    decode_checks: usize,
    pub(super) added: usize,
    pub(super) updated: usize,
    unchanged: usize,
    restored: usize,
    pub(super) moved: usize,
    pub(super) replaced: usize,
    missing: usize,
    pub(super) processing_pending: usize,
    pub(super) processing_failed: usize,
    inventory_ms: u64,
    processing_ms: Option<u64>,
}

#[derive(Debug)]
pub(super) struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("library already scanning")
    }
}

impl std::error::Error for Busy {}

struct InventoryRun<'a> {
    id: Uuid,
    job: Option<i64>,
    cancelled: &'a CancellationToken,
    bootstrap: Option<bootstrap::Options>,
    local: bool,
}

pub async fn run(
    pool: &PgPool,
    args: &super::Scan,
    job: Option<(i64, &CancellationToken)>,
    bootstrap: Option<bootstrap::Options>,
) -> Result<Option<Report>> {
    let started = Instant::now();
    let drain_after_inventory = job.is_none() || args.probe_limit.is_some();
    let mut processor = if drain_after_inventory {
        let guard = deferred::lock(args.id)
            .try_acquire(pool.acquire().await?)
            .await?
            .left();
        Some(guard.ok_or(Busy)?)
    } else {
        None
    };
    let mut conn = super::scan_lock(args.id)
        .try_acquire(pool.acquire().await?)
        .await?
        .left()
        .ok_or(Busy)?;
    let Some(library) = deferred::library(&mut conn, args.id).await? else {
        return Ok(None);
    };
    let job_key = job.map(|(key, _)| key);
    // River reuses the same job ID after an interruption or a retry. Preserve
    // earlier attempts but never let redelivery repeat a completed scan.
    if let Some(key) = job_key {
        sqlx::query(
            "UPDATE task_runs SET job_key=NULL
             WHERE record_type='task' AND library_id=$1 AND job_key=$2 AND task='library_scan'
               AND outcome IN ('failed','interrupted')",
        )
        .bind(library.id)
        .bind(key)
        .execute(&mut *conn)
        .await?;
    }
    let run_id: Option<Uuid> = sqlx::query_scalar(
        "WITH previous AS (
            UPDATE task_runs SET outcome='interrupted',finished_at=clock_timestamp()
            WHERE record_type='task' AND library_id=$1 AND task='library_scan' AND started_at IS NOT NULL AND finished_at IS NULL
              AND ($2 IS NULL OR job_key IS DISTINCT FROM $2)
        ) INSERT INTO task_runs(record_type,id,added_count,changed_count,missing_count,failed_count,
          processed_count,reused_count,detected_count,online_count,started_at,library_id,task,job_key,queued_at,manual)
          VALUES ('task',uuidv7(),0,0,0,0,0,0,0,0,now(),$1,'library_scan',$2,coalesce((SELECT created_at FROM river_job WHERE id=$2),now()),$2 IS NULL)
          ON CONFLICT (job_key) DO UPDATE SET started_at=coalesce(task_runs.started_at,excluded.started_at)
          WHERE task_runs.record_type='task' AND task_runs.finished_at IS NULL AND task_runs.task=excluded.task
            AND task_runs.library_id=excluded.library_id
          RETURNING id",
    )
    .bind(library.id)
    .bind(job_key)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(run_id) = run_id else {
        return Ok(None);
    };
    let walking = job
        .map(|(_, token)| token.child_token())
        .unwrap_or_default();
    let _stop_walking = walking.clone().drop_guard();
    let run = InventoryRun {
        id: run_id,
        job: job_key,
        cancelled: &walking,
        bootstrap,
        local: drain_after_inventory,
    };
    let mut report = Report {
        library: library.name.clone(),
        ..Default::default()
    };
    let result: Result<()> = tokio::select! {
        biased;
        _ = walking.cancelled() => {
            finish_task(&mut conn, run_id, "cancelled", None).await?;
            return Ok(None);
        }
        result = async {
            inventory(pool, &mut conn, &library, args, run, &mut report).await?;
            report.inventory_ms = started.elapsed().as_millis() as u64;
            if let Some(processor) = processor.as_mut() {
                let start = Instant::now();
                let stats = deferred::drain(processor, &library, args.probe_limit).await?;
                report.probes = stats.inspected;
                report.decode_checks = stats.verified;
                report.processing_ms = Some(start.elapsed().as_millis() as u64);
            }
            let settled = super::missing::settle(pool, &mut conn, library.id).await?;
            add_counts(&mut conn, run_id, 0, 0, settled.hidden_files).await?;
            report.missing += settled.hidden_files;
            report.missing_held = folders::waiting(&mut *conn, library.id).await? as usize;
            // A queued scan keeps only what it has yet to process. The other
            // counts read every file, and only the command line shows them.
            if job_key.is_some() {
                report.count_processing(&mut conn, library.id).await?;
            } else {
                report.refresh(&mut conn, library.id).await?;
            }
            Ok(())
        } => result,
    };
    if let Err(error) = &result {
        if walking.is_cancelled() {
            finish_task(&mut conn, run_id, "cancelled", None).await?;
            return Ok(None);
        }
        finish_task(&mut conn, run_id, "failed", Some(failure_code(error))).await?;
    } else {
        let summary = ScanCounts {
            files: report.files as i64,
            awaiting: report.processing_pending as i64,
            folders_left: report.folders_left as i64,
            missing_held: report.missing_held as i64,
            // Counted from what is saved, so a scan that restarted tells the same.
            unread: folders::unread_count(&mut *conn, library.id).await?,
            absent_folders: folders::absent_count(&mut *conn, library.id).await?,
        }
        .to_string();
        sqlx::query("UPDATE task_runs SET failed_count=$2 WHERE record_type='task' AND id=$1")
            .bind(run_id)
            .bind(report.processing_failed as i64)
            .execute(&mut *conn)
            .await?;
        finish_task(&mut conn, run_id, "completed", Some(&summary)).await?;
    }
    result?;
    Ok(Some(report))
}

fn failure_code(err: &anyhow::Error) -> &'static str {
    let msg = err.to_string();
    if msg.starts_with("no primary") {
        "empty_library"
    } else if msg.starts_with("library changed") {
        "changed_during_scan"
    } else if msg.starts_with("library root") || volume::unreachable(err) {
        "root_offline"
    } else if msg.starts_with("probe ") {
        "inspection_failed"
    } else if err.is::<sqlx::Error>() {
        "database_error"
    } else if err.is::<std::io::Error>() || err.is::<walkdir::Error>() || err.is::<volume::Error>()
    {
        "io_error"
    } else {
        "scan_failed"
    }
}

async fn finish_task(
    conn: &mut PgConnection,
    id: Uuid,
    outcome: &str,
    summary: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "UPDATE task_runs t SET finished_at=clock_timestamp(),summary=$3,
            outcome=CASE WHEN $2='cancelled' AND t.job_key IS NOT NULL AND NOT EXISTS (
                SELECT FROM river_job j WHERE j.id=t.job_key AND j.metadata ? 'cancel_attempted_at'
            ) THEN 'interrupted' ELSE $2 END
         WHERE t.record_type='task' AND t.id=$1 AND t.finished_at IS NULL",
    )
    .bind(id)
    .bind(outcome)
    .bind(summary)
    .execute(conn)
    .await?;
    Ok(())
}

async fn add_counts(
    conn: &mut PgConnection,
    id: Uuid,
    added: usize,
    changed: usize,
    missing: usize,
) -> Result<()> {
    sqlx::query(
        "UPDATE task_runs SET added_count=added_count+$2,
                 changed_count=changed_count+$3,missing_count=missing_count+$4 WHERE record_type='task' AND id=$1",
    )
    .bind(id)
    .bind(added as i64)
    .bind(changed as i64)
    .bind(missing as i64)
    .execute(conn)
    .await?;
    Ok(())
}

async fn inventory(
    pool: &PgPool,
    conn: &mut PgConnection,
    library: &Library,
    args: &super::Scan,
    run: InventoryRun<'_>,
    report: &mut Report,
) -> Result<()> {
    let roots = Root::for_library(&mut *conn, library.id).await?;
    ensure!(!roots.is_empty(), "library has no configured paths");
    if run.bootstrap.is_some()
        && roots
            .iter()
            .all(|root| root.storage == volume::Storage::Local)
    {
        let first = volume::open(&mut *conn, &roots[0], volume::Purpose::Scan).await?;
        ensure!(
            first.native().is_none(),
            "batched inventory requires network storage"
        );
    }
    let mut failed = None;
    let asked: HashSet<Uuid> = args.folders.iter().map(|(root, _)| *root).collect();
    let roots: Vec<&Root> = roots
        .iter()
        .filter(|root| asked.is_empty() || asked.contains(&root.id))
        .collect();
    for root in roots.iter().copied() {
        ensure!(!run.cancelled.is_cancelled(), "library scan cancelled");
        let result = async {
            let volume = volume::open_for_scan(pool, &mut *conn, root).await?;
            let options = volume.native().is_none().then(|| {
                run.bootstrap.as_ref().map_or(
                    bootstrap::Options {
                        batch_size: 64,
                        restart: false,
                    },
                    |options| bootstrap::Options {
                        batch_size: options.batch_size,
                        restart: options.restart,
                    },
                )
            });
            scan_path(
                pool, conn, library, root, &volume, options, args, &run, report,
            )
            .await
        }
        .await;
        if let Err(error) = result {
            if error.is::<sqlx::Error>() {
                return Err(error);
            }
            tracing::warn!(target: "heya::library::scan", library_id=%library.id,path_id=%root.id,reason=failure_code(&error),"library path scan failed");
            failed.get_or_insert(error);
        }
    }
    if failed.is_none() {
        for root in roots {
            let only = folders::only(args, root.id);
            folders::note_absent(conn, root.id, library.kind, only.as_deref()).await?;
            clear_checkpoints(conn, root.id, only.as_deref()).await?;
        }
    }
    failed.map_or(Ok(()), Err)
}

/// What did not open stays listed until a scan reads it, or no longer has its
/// top folder. A scan of some folders leaves the rest as it is.
async fn clear_checkpoints(
    conn: &mut PgConnection,
    path_id: Uuid,
    only: Option<&[String]>,
) -> Result<()> {
    sqlx::query(
        "DELETE FROM scan_checkpoints c WHERE library_path_id=$1
           AND ($2::text[] IS NULL OR branch_path='' OR branch_path=ANY($2))
           AND (coalesce(skip_reason,'') NOT IN ('unopenable','case_collision','not_in_library') OR NOT EXISTS (
                SELECT FROM scan_checkpoints h WHERE h.library_path_id=c.library_path_id
                  AND h.branch_path=c.branch_path AND h.relative_path=''))",
    )
    .bind(path_id)
    .bind(only)
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Previous {
    id: Uuid,
    path: String,
    class: String,
    stamp: String,
    object_key: Option<String>,
    status: String,
    size_bytes: i64,
    modified_at: DateTime<Utc>,
    rescan_needed: bool,
    inspection_pending: bool,
    probed: bool,
    dated: bool,
    retry_count: i32,
}

impl Previous {
    fn current(&self) -> bool {
        self.status != "missing"
    }
}

async fn previous(conn: &mut PgConnection, path_id: Uuid) -> Result<HashMap<String, Previous>> {
    // A single snapshot keeps moves and replacements consistent across batches.
    // Let other Tokio tasks run between batches even on a saturated connection.
    let mut tx = conn.begin().await?;
    sqlx::query("SET LOCAL cursor_tuple_fraction = 1")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "DECLARE heya_inventory NO SCROLL CURSOR FOR
         SELECT f.id,f.path,f.class,f.content_stamp stamp,d.value object_key,
                f.status,f.size_bytes,f.modified_at,f.rescan_needed,f.inspection_pending,
                f.probed_at IS NOT NULL probed,f.arrived_at IS NOT NULL dated,f.retry_count
         FROM library_files f LEFT JOIN library_files_details d
           ON d.file_id=f.id AND d.key='object_key' AND d.ordinal=0
         WHERE f.library_path_id=$1",
    )
    .bind(path_id)
    .execute(&mut *tx)
    .await?;

    let mut previous = HashMap::<String, Previous>::new();
    loop {
        let batch = sqlx::query_as::<_, Previous>("FETCH FORWARD 4096 FROM heya_inventory")
            .fetch_all(&mut *tx)
            .await?;
        if batch.is_empty() {
            break;
        }
        previous.reserve(batch.len());
        for row in batch {
            use std::collections::hash_map::Entry;
            match previous.entry(row.path.clone()) {
                Entry::Vacant(slot) => {
                    slot.insert(row);
                }
                Entry::Occupied(mut slot) => {
                    let saved = slot.get();
                    if (row.current(), row.modified_at, row.id)
                        > (saved.current(), saved.modified_at, saved.id)
                    {
                        slot.insert(row);
                    }
                }
            }
        }
        tokio::task::yield_now().await;
    }
    tx.commit().await?;
    Ok(previous)
}

fn recorded(prior: &HashMap<String, Previous>) -> inventory::Recorded {
    let mut recorded = inventory::Recorded::default();
    // Current rows last, so that they win over a missing row of the same file.
    let mut rows: Vec<_> = prior.values().collect();
    rows.sort_unstable_by_key(|row| (row.current(), &row.path));
    for row in rows {
        recorded.insert(
            &row.path,
            inventory::Saved {
                stamp: row.stamp.clone(),
                object_key: row.object_key.clone(),
                size_bytes: row.size_bytes,
                modified_ns: row.modified_at.timestamp_nanos_opt().unwrap_or_default(),
                current: row.current(),
            },
        );
    }
    recorded
}

/// Publish fully observed new paths while the rest of the walk is outstanding.
/// Moves, replacements and absences are resolved only from a complete snapshot.
pub(super) struct Progressive<'a> {
    pool: &'a PgPool,
    cancelled: &'a CancellationToken,
    path_id: Uuid,
    run_id: Uuid,
    prior: &'a HashMap<String, Previous>,
    ready: HashMap<String, String>,
    stamps: HashSet<Cow<'a, str>>,
    objects: HashSet<Cow<'a, str>>,
    published: HashSet<Uuid>,
    local_root: Option<(Volume, String)>,
}

impl Progressive<'_> {
    pub(super) async fn write(
        &mut self,
        conn: &mut PgConnection,
        library: &Library,
        files: &[inventory::File],
        companions: &companions::Index<'_>,
        root: Option<&Arc<inventory::BootstrapRoot>>,
    ) -> Result<()> {
        let mut ordered: Vec<_> = files
            .iter()
            .filter(|file| {
                !self.prior.contains_key(&file.path)
                    && !self.ready.contains_key(&file.path)
                    && !self.stamps.contains(file.stamp.as_str())
                    && file
                        .object_key
                        .as_ref()
                        .is_none_or(|key| !self.objects.contains(key.as_str()))
            })
            .collect();
        ordered.sort_by_key(|file| matches!(file.class, "primary" | "extra"));
        for chunk in ordered.chunks(512) {
            let mut changes = Vec::new();
            let mut ready = HashMap::new();
            for file in chunk {
                if matches!(file.class, "primary" | "extra")
                    && companions
                        .for_media(library.kind.into(), &file.path, &mut Sha256::new())
                        .iter()
                        .any(|asset| {
                            ready
                                .get(asset.path)
                                .copied()
                                .or_else(|| self.ready.get(asset.path).map(String::as_str))
                                .or_else(|| {
                                    self.prior
                                        .get(asset.path)
                                        .filter(|row| row.current())
                                        .map(|row| row.stamp.as_str())
                                })
                                != Some(asset.stamp)
                        })
                {
                    continue;
                }
                ready.insert(file.path.as_str(), file.stamp.as_str());
                changes.push(Change {
                    id: Uuid::new_v4(),
                    file,
                    reset: false,
                    reprobe: false,
                    verify: false,
                });
            }
            if changes.is_empty() {
                continue;
            }
            // The matcher can meet this write. A collision undoes all of it.
            let mut tries = 1;
            let mut waits = bootstrap::reconnect_delays();
            while let Err(error) = self
                .write_chunk(conn, library, &changes, companions, root)
                .await
            {
                // The storage did not answer. Nothing was written, so wait for it.
                if volume::unreachable(&error)
                    && let Some(seconds) = waits.next()
                {
                    tracing::info!(target: "heya::library::scan", %error, seconds, "scan write waits for the library storage");
                    tokio::select! {
                        _ = self.cancelled.cancelled() => anyhow::bail!("library scan cancelled"),
                        _ = tokio::time::sleep(Duration::from_secs(seconds)) => {}
                    }
                    continue;
                }
                if tries == WRITE_TRIES || !collided(&error) {
                    return Err(error);
                }
                tracing::info!(target: "heya::library::scan", %error, tries, "scan write will be repeated");
                tokio::time::sleep(Duration::from_millis(200 * tries)).await;
                tries += 1;
            }
            for change in changes {
                self.ready
                    .insert(change.file.path.clone(), change.file.stamp.clone());
                self.stamps.insert(Cow::Owned(change.file.stamp.clone()));
                self.objects
                    .extend(change.file.object_key.clone().map(Cow::Owned));
                self.published.insert(change.id);
            }
        }
        Ok(())
    }

    async fn write_chunk(
        &self,
        conn: &mut PgConnection,
        library: &Library,
        changes: &[Change<'_>],
        companions: &companions::Index<'_>,
        root: Option<&Arc<inventory::BootstrapRoot>>,
    ) -> Result<()> {
        // The storage is asked after the last look at it whose result is written
        // here, and before the library is locked.
        let confirmed = if let Some(root) = root {
            volume::answered(root.clone().confirm()).await??;
            Some(&root.identity)
        } else if let Some((volume, identity)) = &self.local_root {
            confirm_local(volume, identity).await?;
            Some(identity)
        } else {
            None
        };
        let mut tx = crate::db::begin_found(conn).await?;
        super::lock_live(&mut tx, library.id).await?;
        write_changes(&mut tx, library.id, self.path_id, changes).await?;
        write_companions(&mut tx, library, self.path_id, changes, companions).await?;
        add_counts(&mut tx, self.run_id, changes.len(), 0, 0).await?;
        deferred::schedule(self.pool, &mut tx, library.id).await?;
        if let Some(identity) = confirmed {
            inventory::save_root_identity(&mut tx, library.id, self.path_id, identity).await?;
        }
        ensure!(!self.cancelled.is_cancelled(), "library scan cancelled");
        tx.commit().await?;
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn scan_path(
    pool: &PgPool,
    conn: &mut PgConnection,
    library: &Library,
    root: &Root,
    volume: &Volume,
    options: Option<bootstrap::Options>,
    args: &super::Scan,
    run: &InventoryRun<'_>,
    report: &mut Report,
) -> Result<()> {
    let identity = if volume.native().is_some() {
        let identity = volume
            .identity()
            .await
            .context("library root unavailable")?
            .stable;
        // A replaced folder is refused below, unless it is empty and the operator allows that.
        if !args.allow_empty {
            inventory::check_root_identity(conn, root.id, &identity).await?;
        }
        Some(identity)
    } else {
        None
    };
    let prior = previous(conn, root.id).await?;
    let volume = &volume.recording(|| recorded(&prior));
    let existing = prior
        .values()
        .any(|f| f.current() && matches!(f.class.as_str(), "primary" | "extra"));
    // Network storage goes folder by folder, so a restart keeps its place.
    if let Some(options) = options {
        folders::scan(
            conn, pool, library, root, volume, options, args, run, report, &prior,
        )
        .await?;
        return Ok(());
    }
    let mut progressive =
        (!run.local && !args.reprobe && !args.verify && args.probe_limit.is_none()).then(|| {
            Progressive {
                pool,
                cancelled: run.cancelled,
                path_id: root.id,
                run_id: run.id,
                prior: &prior,
                ready: HashMap::new(),
                stamps: prior
                    .values()
                    .map(|file| Cow::Borrowed(file.stamp.as_str()))
                    .collect(),
                objects: prior
                    .values()
                    .filter_map(|file| file.object_key.as_deref().map(Cow::Borrowed))
                    .collect(),
                published: HashSet::new(),
                local_root: identity
                    .as_ref()
                    .map(|identity| (volume.clone(), identity.clone())),
            }
        });
    let snapshot = inventory::read(
        volume,
        library.kind,
        run.cancelled,
        Arc::new(AtomicUsize::new(0)),
    )
    .await?;
    let mut unopenable = 0;
    for (path, _) in snapshot
        .skipped
        .iter()
        .filter(|&(_, &reason)| reason == inventory::SkipReason::Unopenable)
    {
        unopenable += 1;
        tracing::warn!(target: "heya::library::scan", library_id=%library.id,path_id=%root.id,root=%root.root_path,%path,"the mount lists this name but cannot open it, skipped");
    }
    // Every saved primary file can sit under a name that no longer opens.
    let hidden = unopenable > 0
        && prior
            .values()
            .filter(|f| f.current() && f.class == "primary")
            .all(|f| inventory::under_skipped(&f.path, &snapshot.skipped));
    ensure!(
        args.allow_empty
            || !existing
            || hidden
            || snapshot.files.iter().any(|f| f.class == "primary"),
        "no primary media found, previous scan preserved. Check the library root or use --allow-empty"
    );
    let snapshot = Arc::new(snapshot);
    let mut index = companions::Index::default();
    for file in &snapshot.files {
        index.insert(&file.path, &file.stamp, file.class, file.asset);
    }
    let seen: HashSet<_> = snapshot.files.iter().map(|file| &file.path).collect();
    let mut old: Vec<_> = prior.values().filter(|row| row.current()).collect();
    old.sort_unstable_by_key(|row| &row.path);
    for row in old {
        if let Some((class, asset)) = inventory::classify(library.kind, Path::new(&row.path)) {
            // A second spelling is not observed. Its saved row stays in use.
            if inventory::under_skipped(&row.path, &snapshot.skipped)
                || inventory::under_skipped(&row.path, &snapshot.unstable)
                    && !seen.contains(&row.path)
            {
                index.insert(&row.path, &row.stamp, class, asset);
            }
        }
    }
    {
        let processed = Arc::new(AtomicUsize::new(0));
        let verify = inventory::verify(
            volume,
            library.kind,
            snapshot.clone(),
            run.cancelled,
            processed.clone(),
        );
        tokio::pin!(verify);
        let mut staged = 0;
        loop {
            tokio::select! {
                result = &mut verify => break result?,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {
                    let count = processed.load(Ordering::Relaxed);
                    if let Some(progressive) = &mut progressive && count > staged {
                        progressive.write(conn, library, &snapshot.files[staged..count], &index, None).await?;
                        staged = count;
                    }
                    let current = count.checked_sub(1).and_then(|at| snapshot.files.get(at));
                    let mut update = Progress::new(Task::LibraryScan, Some(library.id), Phase::Verifying)
                        .count(count, snapshot.files.len(), Unit::Files);
                    if let Some(file) = current {
                        update = update.at(&file.path);
                    }
                    progress::report(&mut *conn, update).await;
                }
            }
        }
    }
    let staged = if progressive
        .as_ref()
        .is_some_and(|p| !p.published.is_empty())
    {
        Some(previous(conn, root.id).await?)
    } else {
        None
    };
    let previous = staged.as_ref().unwrap_or(&prior);
    let staged_count = progressive.as_ref().map_or(0, |p| p.published.len());
    report.added += staged_count;
    let added_before = report.added;
    let changed_before = report.changed();
    let published = progressive
        .as_ref()
        .map(|p| p.published.clone())
        .unwrap_or_default();
    report.unopenable_names += unopenable;
    let plan = plan(library, args, &snapshot, previous, &published, report);
    // After the listing that is written, and before the library is locked.
    if let Some(identity) = &identity {
        confirm_local(volume, identity).await?;
    }
    let mut tx = crate::db::begin_found(conn).await?;
    super::lock_live(&mut tx, library.id).await?;
    apply(&mut tx, pool, library, root.id, &plan, run.local).await?;
    // Missing files are decided on after the commit, like on network storage.
    // A file that stays missing keeps the time at which it was first found so.
    let missing = plan.missing.iter().copied().collect::<Vec<_>>();
    sqlx::query(
        "DELETE FROM scan_missing
         WHERE library_path_id=$1 AND file_id NOT IN (SELECT unnest($2::uuid[]))
           AND NOT (reason='marked' AND found_at>now()-interval '1 day')",
    )
    .bind(root.id)
    .bind(&missing)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO scan_missing(file_id,library_path_id,job_id,reason)
         SELECT unnest($1::uuid[]),$2,$3,'gone'
         ON CONFLICT(file_id) DO UPDATE
         SET library_path_id=excluded.library_path_id,job_id=excluded.job_id,reason=excluded.reason",
    )
    .bind(&missing)
    .bind(root.id)
    .bind(run.job.unwrap_or(0))
    .execute(&mut *tx)
    .await?;
    add_counts(
        &mut tx,
        run.id,
        report.added - added_before,
        report.changed() - changed_before,
        0,
    )
    .await?;
    // An allowed empty folder keeps the saved identity, so the real one can return.
    if let Some(identity) = &identity
        && (!args.allow_empty || !snapshot.files.is_empty())
    {
        inventory::save_root_identity(&mut tx, library.id, root.id, identity).await?;
    }
    ensure!(!run.cancelled.is_cancelled(), "library scan cancelled");
    tx.commit().await?;
    date_files(conn, &plan.undated, run.cancelled).await?;
    Ok(())
}

async fn confirm_local(volume: &Volume, expected: &str) -> Result<()> {
    let current = volume::answered(volume.identity()).await??;
    ensure!(
        current.stable == expected,
        "library changed during scan. Root identity changed"
    );
    Ok(())
}

const WRITE_TRIES: u64 = 10;

/// Whether the database stopped a transaction because it met another one.
fn collided(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<sqlx::Error>()
        .and_then(|error| error.as_database_error())
        .and_then(|error| error.code())
        .is_some_and(|code| matches!(code.as_ref(), "40001" | "40P01"))
}

fn revision(
    library: &Library,
    file: &inventory::File,
    index: &companions::Index<'_>,
) -> sha2::digest::Output<Sha256> {
    let mut revision = Sha256::new();
    index.for_media(library.kind.into(), &file.path, &mut revision);
    revision.finalize()
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum MoveIdentity<'a> {
    Object(&'a str),
    Stamp(&'a str),
}

fn media_class(class: &str) -> bool {
    matches!(class, "primary" | "extra")
}

/// What one listing changes, compared with the saved rows.
struct Plan<'a> {
    changes: Vec<Change<'a>>,
    /// Rows that another row takes over: a move or a replaced file.
    retire: HashSet<Uuid>,
    detach: Vec<(Uuid, Option<super::parse::Entry>)>,
    /// Saved rows the listing did not show. Not marked here.
    missing: HashSet<Uuid>,
    index: companions::Index<'a>,
    /// Files that stay as they are, from before their arrival was saved.
    undated: Vec<(Uuid, DateTime<Utc>)>,
}

fn plan<'a>(
    library: &Library,
    args: &super::Scan,
    snapshot: &'a inventory::Snapshot,
    previous: &'a HashMap<String, Previous>,
    published: &HashSet<Uuid>,
    report: &mut Report,
) -> Plan<'a> {
    let mut index = companions::Index::default();
    for file in &snapshot.files {
        index.insert(&file.path, &file.stamp, file.class, file.asset);
    }
    let seen: HashSet<_> = snapshot.files.iter().map(|file| &file.path).collect();
    let mut old_assets = companions::Index::default();
    let mut old: Vec<_> = previous.values().filter(|row| row.current()).collect();
    old.sort_unstable_by_key(|row| &row.path);
    for row in old {
        if let Some((class, asset)) = inventory::classify(library.kind, Path::new(&row.path)) {
            old_assets.insert(&row.path, &row.stamp, class, asset);
            // A second spelling is not observed. Its saved row stays in use.
            if inventory::under_skipped(&row.path, &snapshot.skipped)
                || inventory::under_skipped(&row.path, &snapshot.unstable)
                    && !seen.contains(&row.path)
            {
                index.insert(&row.path, &row.stamp, class, asset);
            }
        }
    }
    let moves = find_moves(snapshot, previous);
    let moved_ids: HashSet<_> = moves.values().map(|(_, id)| *id).collect();
    let mut retire = moved_ids.clone();
    let mut changes = Vec::new();
    let mut detach = Vec::new();
    let mut undated = Vec::new();
    let mut observed = HashSet::new();
    report.files += snapshot.files.len();
    report.skipped_names += snapshot.skipped.len();
    report.ambiguous_names += snapshot.unstable.len();
    report.ambiguous_names += snapshot
        .skipped
        .values()
        .filter(|&&reason| reason == inventory::SkipReason::CaseCollision)
        .count();
    for file in &snapshot.files {
        *report.classes.entry(file.class).or_default() += 1;
        let media = matches!(file.class, "primary" | "extra");
        observed.insert(file.path.as_str());
        let old = previous.get(&file.path);
        let (id, reset, reprobe, verify) = if let Some((from, id)) = moves.get(&file.path) {
            if let Some(row) = old {
                retire.insert(row.id);
            }
            report.moved += 1;
            // A film moved into an extras folder stops being that film's source.
            if previous.get(from).is_some_and(|row| row.class == "primary")
                && file.class != "primary"
            {
                detach.push((*id, None));
            }
            let needs_probe =
                args.reprobe || previous.get(from).is_some_and(|row| row.status != "ok");
            (*id, false, needs_probe && media, args.verify && media)
        } else if let Some(row) = old.filter(|row| {
            // Details and pictures are written anew all the time, as another
            // file under the same name. Nothing hangs on the old one.
            moved_ids.contains(&row.id)
                || media
                    && row
                        .object_key
                        .as_ref()
                        .zip(file.object_key.as_ref())
                        .is_some_and(|(before, after)| before != after)
        }) {
            if row.current() {
                retire.insert(row.id);
            }
            report.replaced += 1;
            (Uuid::new_v4(), false, false, args.verify && media)
        } else if let Some(row) = old {
            let already = published.contains(&row.id);
            let reset = row.stamp != file.stamp || row.class != storage_class(file.class);
            let identity_changed = row.object_key != file.object_key;
            let reprobe = media && (args.reprobe || row.rescan_needed || !row.current());
            let verify = media && args.verify && row.status != "error";
            // A requested reprobe also reads the NFO and match files again.
            let reread = args.reprobe && matches!(file.class, "nfo" | "plexmatch");
            let assets_changed =
                media && revision(library, file, &index) != revision(library, file, &old_assets);
            if row.class == "primary" && file.class != "primary" {
                detach.push((row.id, None));
            }
            // An unchanged queued observation already has an owner. Rewriting
            // it would invalidate the inspector's xmin and reset its retries.
            let resume_probe =
                media && !row.probed && !row.inspection_pending && args.probe_limit != Some(0);
            if row.current()
                && !reset
                && !reprobe
                && !reread
                && !verify
                && !assets_changed
                && !identity_changed
                && !resume_probe
                && (row.inspection_pending || row.retry_count == 0)
            {
                report.unchanged += usize::from(!already);
                // A queued row is left alone, because its inspector watches it.
                if !row.dated
                    && !row.inspection_pending
                    && let Some(ns) = file.arrived_ns
                {
                    undated.push((row.id, inventory::modified_at(ns)));
                }
                continue;
            }
            if !row.current() {
                report.restored += 1;
            } else {
                report.updated += usize::from(!already);
            }
            (row.id, reset, reprobe, verify)
        } else {
            report.added += 1;
            (Uuid::new_v4(), false, false, args.verify && media)
        };
        changes.push(Change {
            id,
            file,
            reset,
            reprobe,
            verify,
        });
    }
    let missing: Vec<_> = previous
        .values()
        .filter(|row| {
            row.current()
                && !observed.contains(row.path.as_str())
                && !moved_ids.contains(&row.id)
                && !inventory::under_skipped(&row.path, &snapshot.skipped)
                && !inventory::under_skipped(&row.path, &snapshot.unstable)
        })
        .map(|row| row.id)
        .collect();
    Plan {
        changes,
        retire,
        detach,
        missing: missing.into_iter().collect(),
        index,
        undated,
    }
}

/// Save the arrival of files that were read before Heya kept it. In short
/// steps, because the first scan has every file here.
async fn date_files(
    conn: &mut PgConnection,
    files: &[(Uuid, DateTime<Utc>)],
    cancelled: &CancellationToken,
) -> Result<()> {
    for files in files.chunks(1_000) {
        ensure!(!cancelled.is_cancelled(), "library scan cancelled");
        let (ids, times): (Vec<Uuid>, Vec<DateTime<Utc>>) = files.iter().copied().unzip();
        let mut tx = crate::db::begin_found(conn).await?;
        sqlx::query(
            "UPDATE library_files f SET arrived_at=v.at
             FROM unnest($1::uuid[],$2::timestamptz[]) v(id,at)
             WHERE f.id=v.id AND f.arrived_at IS NULL",
        )
        .bind(&ids)
        .bind(&times)
        .execute(&mut *tx)
        .await?;
        catalog::date_titles(&mut tx, &ids, true).await?;
        tx.commit().await?;
    }
    Ok(())
}

/// Write one plan inside the caller's transaction. Missing files are not marked.
async fn apply(
    tx: &mut Transaction<'_, Postgres>,
    pool: &PgPool,
    library: &Library,
    path_id: Uuid,
    plan: &Plan<'_>,
    local: bool,
) -> Result<()> {
    let retired: Vec<_> = plan.retire.iter().copied().collect();
    // Asked before any link changes: the items that the retired files played,
    // and those of the files that this write brings back.
    let items = if retired.is_empty() {
        Vec::new()
    } else {
        let mut files = retired.clone();
        files.extend(plan.changes.iter().map(|change| change.id));
        catalog::items_of(tx, library.id, &files).await?
    };
    retire(tx, &retired).await?;
    for batch in plan.changes.chunks(512) {
        write_changes(tx, library.id, path_id, batch).await?;
    }
    for batch in plan.changes.chunks(512) {
        write_companions(tx, library, path_id, batch, &plan.index).await?;
    }
    for batch in plan.detach.chunks(512) {
        catalog::apply_entries(tx, library.id, batch).await?;
    }
    if !retired.is_empty() || !plan.detach.is_empty() {
        // Only what this write takes away or gives another class can leave its
        // companions alone. Asked for by these, not by all files of the share.
        let gone: Vec<Uuid> = retired
            .iter()
            .copied()
            .chain(plan.detach.iter().map(|(id, _)| *id))
            .chain(
                plan.changes
                    .iter()
                    .filter(|c| c.file.class != "primary")
                    .map(|c| c.id),
            )
            .collect();
        sqlx::query(
            "UPDATE library_files a SET primary_file_id=NULL FROM library_files p
             WHERE p.id=ANY($2) AND (p.status='missing' OR p.class<>'primary')
               AND a.primary_file_id=p.id AND a.library_path_id=$1",
        )
        .bind(path_id)
        .bind(gone)
        .execute(&mut **tx)
        .await?;
    }
    catalog::reconcile_availability(tx, library.id, &items).await?;
    if !local {
        deferred::schedule(pool, tx, library.id).await?;
    }
    Ok(())
}

const ROWS: &str = "SELECT f.id,f.path,f.class,f.content_stamp stamp,d.value object_key,
        f.status,f.size_bytes,f.modified_at,f.rescan_needed,f.inspection_pending,
        f.probed_at IS NOT NULL probed,f.arrived_at IS NOT NULL dated,f.retry_count
    FROM library_files f LEFT JOIN library_files_details d
      ON d.file_id=f.id AND d.key='object_key' AND d.ordinal=0
    WHERE f.library_path_id=$1";

/// The best row of each path, as `previous` picks it.
fn by_path(rows: Vec<Previous>) -> HashMap<String, Previous> {
    let mut found = HashMap::<String, Previous>::new();
    for row in rows {
        match found.get(&row.path) {
            Some(saved)
                if (saved.current(), saved.modified_at, saved.id)
                    >= (row.current(), row.modified_at, row.id) => {}
            _ => {
                found.insert(row.path.clone(), row);
            }
        }
    }
    found
}

async fn rows_under(
    conn: &mut PgConnection,
    path_id: Uuid,
    top: &str,
) -> Result<HashMap<String, Previous>> {
    // `0` follows `/` in the "C" collation of the path.
    Ok(by_path(
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{ROWS} AND f.path>=$2||'/' AND f.path<$2||'0'"
        )))
        .bind(path_id)
        .bind(top)
        .fetch_all(conn)
        .await?,
    ))
}

async fn loose_rows(conn: &mut PgConnection, path_id: Uuid) -> Result<HashMap<String, Previous>> {
    Ok(by_path(
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{ROWS} AND strpos(f.path,'/')=0"
        )))
        .bind(path_id)
        .fetch_all(conn)
        .await?,
    ))
}

async fn rows_by_id(conn: &mut PgConnection, path_id: Uuid, ids: &[Uuid]) -> Result<Vec<Previous>> {
    Ok(
        sqlx::query_as(sqlx::AssertSqlSafe(format!("{ROWS} AND f.id=ANY($2)")))
            .bind(path_id)
            .bind(ids)
            .fetch_all(conn)
            .await?,
    )
}

fn find_moves(
    snapshot: &inventory::Snapshot,
    previous: &HashMap<String, Previous>,
) -> HashMap<String, (String, Uuid)> {
    let mut old = HashMap::new();
    for row in previous.values() {
        let identity = row
            .object_key
            .as_deref()
            .map_or(MoveIdentity::Stamp(&row.stamp), MoveIdentity::Object);
        old.entry(identity)
            .and_modify(|candidate| *candidate = None)
            .or_insert(Some(row));
    }
    let mut counts = HashMap::new();
    for file in &snapshot.files {
        let identity = file
            .object_key
            .as_deref()
            .map_or(MoveIdentity::Stamp(&file.stamp), MoveIdentity::Object);
        *counts.entry(identity).or_insert(0_u32) += 1;
    }
    snapshot
        .files
        .iter()
        .filter_map(|file| {
            let identity = file
                .object_key
                .as_deref()
                .map_or(MoveIdentity::Stamp(&file.stamp), MoveIdentity::Object);
            let before = old.get(&identity).copied().flatten()?;
            // An ambiguous hard link or incomplete branch is not evidence of a move.
            if counts[&identity] != 1
                || before.path == file.path
                // A video can move between the main folder and an extras folder.
                || (before.class != storage_class(file.class)
                    && !(media_class(&before.class) && media_class(storage_class(file.class))))
                || before.size_bytes != file.size_bytes
                || before.modified_at != inventory::modified_at(file.modified_ns)
                || inventory::under_skipped(&before.path, &snapshot.skipped)
                || inventory::under_skipped(&before.path, &snapshot.unstable)
            {
                return None;
            }
            Some((file.path.clone(), (before.path.clone(), before.id)))
        })
        .collect()
}

struct Change<'a> {
    id: Uuid,
    file: &'a inventory::File,
    reset: bool,
    reprobe: bool,
    verify: bool,
}

fn storage_class(class: &str) -> &'static str {
    match class {
        "primary" => "primary",
        "extra" => "extra",
        "artwork" => "artwork",
        _ => "sidecar",
    }
}

async fn write_changes(
    conn: &mut PgConnection,
    library_id: Uuid,
    path_id: Uuid,
    changes: &[Change<'_>],
) -> Result<()> {
    // A row changing away from primary stops being a valid companion FK target.
    let nonprimary: Vec<_> = changes
        .iter()
        .filter(|change| change.file.class != "primary")
        .map(|change| change.id)
        .collect();
    if !nonprimary.is_empty() {
        sqlx::query("UPDATE library_files SET primary_file_id=NULL WHERE primary_file_id=ANY($1)")
            .bind(nonprimary)
            .execute(&mut *conn)
            .await?;
    }
    let reset: Vec<_> = changes
        .iter()
        .filter(|change| change.reset)
        .map(|change| change.id)
        .collect();
    let reprobe: Vec<_> = changes
        .iter()
        .filter(|change| change.reprobe)
        .map(|change| change.id)
        .collect();
    let mut query = QueryBuilder::<Postgres>::new("INSERT INTO library_files AS old
        (id,library_id,library_path_id,path,size_bytes,modified_at,arrived_at,class,content_stamp,inspection_pending,verification_needed) ");
    query.push_values(changes, |mut row, change| {
        let f = change.file;
        row.push_bind(change.id)
            .push_bind(library_id)
            .push_bind(path_id)
            .push_bind(&f.path)
            .push_bind(f.size_bytes)
            .push_bind(inventory::modified_at(f.modified_ns))
            .push_bind(f.arrived_ns.map(inventory::modified_at))
            .push_bind(storage_class(f.class))
            .push_bind(&f.stamp)
            .push_bind(matches!(f.class, "primary" | "extra" | "nfo" | "plexmatch"))
            .push_bind(change.verify);
    });
    query.push(" ON CONFLICT(id) DO UPDATE SET path=excluded.path,size_bytes=excluded.size_bytes,
        modified_at=excluded.modified_at,arrived_at=coalesce(excluded.arrived_at,old.arrived_at),class=excluded.class,content_stamp=excluded.content_stamp,
        status=CASE WHEN old.status='missing' OR old.content_stamp<>excluded.content_stamp THEN 'ok' ELSE old.status END,
        inspection_pending=excluded.inspection_pending,
        verification_needed=excluded.verification_needed OR (excluded.class IN ('primary','extra') AND old.verification_needed),
        retry_count=0,rescan_needed=false,last_error=NULL,
        primary_file_id=CASE WHEN excluded.class='primary' THEN NULL ELSE old.primary_file_id END");
    query.build().execute(&mut *conn).await?;
    if !reset.is_empty() {
        sqlx::query("UPDATE library_files SET probed_at=NULL,container=NULL,duration_ms=NULL,status='ok' WHERE id=ANY($1)")
            .bind(&reset).execute(&mut *conn).await?;
        // A replacement can keep the file ID. Invalidate its analysis while the
        // upsert still holds the same row lock as the Sonic result writer.
        sqlx::query("DELETE FROM sonic_analysis WHERE file_id=ANY($1)")
            .bind(&reset)
            .execute(&mut *conn)
            .await?;
        for query in [
            "DELETE FROM song_edges WHERE file_id=ANY($1)",
            "DELETE FROM song_beats WHERE file_id=ANY($1)",
            "DELETE FROM file_steps WHERE file_id=ANY($1)",
        ] {
            sqlx::query(query).bind(&reset).execute(&mut *conn).await?;
        }
        // A choice made by hand stays with the file.
        sqlx::query("DELETE FROM library_files_details WHERE file_id=ANY($1) AND key<>'assigned'")
            .bind(&reset)
            .execute(&mut *conn)
            .await?;
        // A downloaded subtitle stays until someone deletes it.
        sqlx::query("DELETE FROM file_streams WHERE file_id=ANY($1) AND source<>'download'")
            .bind(&reset)
            .execute(&mut *conn)
            .await?;
        sqlx::query("DELETE FROM segments WHERE owner='file' AND file_id=ANY($1)")
            .bind(&reset)
            .execute(&mut *conn)
            .await?;
    }
    if !reprobe.is_empty() {
        sqlx::query("UPDATE library_files SET probed_at=NULL WHERE id=ANY($1)")
            .bind(reprobe)
            .execute(&mut *conn)
            .await?;
    }
    write_object_keys(conn, changes).await
}

async fn write_object_keys(conn: &mut PgConnection, changes: &[Change<'_>]) -> Result<()> {
    use crate::keys::{Key, Scope};

    let key = Key::lookup(Scope::File, "object_key")?;
    let mut files = Vec::new();
    let mut identities = Vec::new();
    let mut clear = Vec::new();
    for change in changes {
        if let Some(identity) = &change.file.object_key {
            key.parse(identity)?;
            files.push(change.id);
            identities.push(identity.as_str());
        } else {
            clear.push(change.id);
        }
    }
    if !clear.is_empty() {
        sqlx::query("DELETE FROM library_files_details WHERE file_id=ANY($1) AND key=$2")
            .bind(clear)
            .bind(key.name())
            .execute(&mut *conn)
            .await?;
    }
    if !files.is_empty() {
        sqlx::query(
            "INSERT INTO library_files_details (file_id,key,value)
            SELECT id,$3,value FROM unnest($1::uuid[],$2::text[]) AS data(id,value)
            ON CONFLICT (file_id,key,ordinal) DO UPDATE SET value=excluded.value",
        )
        .bind(files)
        .bind(identities)
        .bind(key.name())
        .execute(conn)
        .await?;
    }
    Ok(())
}

async fn write_companions(
    conn: &mut PgConnection,
    library: &Library,
    path_id: Uuid,
    changes: &[Change<'_>],
    index: &companions::Index<'_>,
) -> Result<()> {
    use crate::keys::{Key, Scope};

    let mut parents = Vec::new();
    let mut paths = Vec::new();
    let mut stamps = Vec::new();
    let mut ordinals = Vec::new();
    let mut languages = Vec::new();
    let mut forced = Vec::new();
    let mut defaults = Vec::new();
    let mut codecs = Vec::new();
    let mut subtitles = Vec::new();
    let mut media = Vec::new();
    for change in changes
        .iter()
        .filter(|c| matches!(c.file.class, "primary" | "extra"))
    {
        media.push(change.id);
        for (ordinal, asset) in index
            .for_media(library.kind.into(), &change.file.path, &mut Sha256::new())
            .into_iter()
            .enumerate()
        {
            let Some((class, _)) = inventory::classify(library.kind, Path::new(asset.path)) else {
                continue;
            };
            parents.push(change.id);
            paths.push(asset.path);
            stamps.push(asset.stamp);
            ordinals.push(ordinal as i32);
            languages.push(asset.language());
            forced.push(asset.forced());
            defaults.push(asset.is_default());
            subtitles.push(class == "subtitle");
            codecs.push(
                (class == "subtitle")
                    .then(|| subtitle_codec(asset.path))
                    .flatten(),
            );
        }
    }
    if media.is_empty() {
        return Ok(());
    }
    let path_key = Key::lookup(Scope::File, "companion_path")?;
    let stamp_key = Key::lookup(Scope::File, "companion_stamp")?;
    for (path, stamp) in paths.iter().zip(&stamps) {
        path_key.parse(path)?;
        stamp_key.parse(stamp)?;
    }
    sqlx::query("DELETE FROM library_files_details WHERE file_id=ANY($1) AND key IN ($2,$3)")
        .bind(&media)
        .bind(path_key.name())
        .bind(stamp_key.name())
        .execute(&mut *conn)
        .await?;
    if !parents.is_empty() {
        sqlx::query(
            "INSERT INTO library_files_details (file_id,key,ordinal,value)
             SELECT a.id,detail.key,a.ordinal,detail.value
             FROM unnest($2::uuid[],$3::text[],$4::text[],$5::integer[]) AS a(id,path,stamp,ordinal)
             JOIN library_files f ON f.library_path_id=$1 AND f.path=a.path AND f.content_stamp=a.stamp
                AND f.class IN ('sidecar','artwork') AND f.status<>'missing'
             CROSS JOIN LATERAL (VALUES ($6::text,a.path),($7::text,a.stamp)) AS detail(key,value)",
        )
        .bind(path_id)
        .bind(&parents)
        .bind(&paths)
        .bind(&stamps)
        .bind(&ordinals)
        .bind(path_key.name())
        .bind(stamp_key.name())
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query(
        "UPDATE library_files f SET primary_file_id=NULL
         WHERE f.library_path_id=$1 AND f.primary_file_id=ANY($2)
           AND NOT EXISTS (SELECT FROM library_files_details d
                           WHERE d.file_id=f.primary_file_id AND d.key='companion_path' AND d.value=f.path)",
    )
    .bind(path_id)
    .bind(&media)
    .execute(&mut *conn)
    .await?;
    sqlx::query("WITH selected AS (
        SELECT DISTINCT ON (d.value) d.value path,d.file_id FROM library_files_details d
        JOIN library_files p ON p.id=d.file_id AND p.class='primary' AND p.status<>'missing'
        WHERE d.file_id=ANY($2) AND d.key='companion_path' ORDER BY d.value,d.file_id
        ) UPDATE library_files f SET primary_file_id=selected.file_id FROM selected
        WHERE f.library_path_id=$1 AND f.path=selected.path AND f.status<>'missing'
          AND f.class IN ('sidecar','artwork') AND (f.primary_file_id IS NULL OR f.primary_file_id=ANY($2)
             OR EXISTS(SELECT FROM library_files p WHERE p.id=f.primary_file_id AND p.status='missing'))")
        .bind(path_id).bind(&media).execute(&mut *conn).await?;
    sqlx::query("WITH assets AS (SELECT * FROM unnest($2::uuid[],$3::text[],$4::bool[]) AS a(id,path,subtitle))
        DELETE FROM file_streams s WHERE s.file_id=ANY($1) AND s.source='sidecar'
           AND NOT EXISTS (SELECT FROM assets a JOIN library_files_details d
               ON d.file_id=a.id AND d.key='companion_path' AND d.value=a.path
               WHERE a.id=s.file_id AND a.path=s.external_path AND a.subtitle)")
        .bind(&media).bind(&parents).bind(&paths).bind(&subtitles).execute(&mut *conn).await?;
    sqlx::query("INSERT INTO file_streams (file_id,kind,source,external_path,language,is_forced,is_default,codec)
        SELECT DISTINCT a.id,'subtitle','sidecar',a.path,a.language,a.forced,a.is_default,a.codec
        FROM unnest($2::uuid[],$3::text[],$4::text[],$5::bool[],$6::bool[],$7::bool[],$8::text[],$9::text[])
            AS a(id,path,language,forced,subtitle,is_default,codec,stamp)
        JOIN library_files f ON f.library_path_id=$1 AND f.path=a.path AND f.content_stamp=a.stamp
            AND f.status<>'missing' AND f.class='sidecar'
        WHERE a.subtitle ON CONFLICT (file_id,source,stream_index,external_path) DO UPDATE SET
            language=excluded.language,is_forced=excluded.is_forced,is_default=excluded.is_default,codec=excluded.codec")
        .bind(path_id).bind(parents).bind(paths).bind(languages).bind(forced).bind(subtitles)
        .bind(defaults).bind(codecs).bind(stamps).execute(conn).await?;
    Ok(())
}

fn subtitle_codec(path: &str) -> Option<&'static str> {
    match Path::new(path)
        .extension()?
        .to_str()?
        .to_ascii_lowercase()
        .as_str()
    {
        "srt" => Some("subrip"),
        "vtt" => Some("webvtt"),
        "ass" | "ssa" => Some("ass"),
        "idx" => Some("dvd_subtitle"),
        "sup" => Some("hdmv_pgs_subtitle"),
        "smi" => Some("sami"),
        "ttml" => Some("ttml"),
        _ => None,
    }
}

impl Report {
    fn changed(&self) -> usize {
        self.updated + self.restored + self.moved + self.replaced
    }

    /// The files that wait for processing and those that failed. Indexes of
    /// files with a problem or a wait answer this.
    async fn count_processing(&mut self, conn: &mut PgConnection, id: Uuid) -> Result<()> {
        let (failed, queued): (i64, i64) = sqlx::query_as(
            "SELECT
              (SELECT count(*) FROM library_paths p JOIN library_files f ON f.library_path_id=p.id
                WHERE p.library_id=$1 AND f.status<>'missing'
                  AND (f.rescan_needed OR (f.status='error' AND NOT f.inspection_pending))),
              (SELECT count(*) FROM library_paths p JOIN library_files f ON f.library_path_id=p.id
                WHERE p.library_id=$1 AND f.status<>'missing'
                  AND (f.inspection_pending OR f.verification_needed))",
        )
        .bind(id)
        .fetch_one(conn)
        .await?;
        self.processing_failed = failed as usize;
        self.processing_pending = queued as usize;
        Ok(())
    }

    async fn refresh(&mut self, conn: &mut PgConnection, id: Uuid) -> Result<()> {
        let (identified,needs_review,invalid_media,invalid_sidecars,pending,failed,queued): (i64,i64,i64,i64,i64,i64,i64) = sqlx::query_as(
            "SELECT count(*) FILTER(WHERE f.class='primary' AND EXISTS(SELECT FROM entity_files e WHERE e.file_id=f.id)),
                count(*) FILTER(WHERE f.class='primary' AND f.last_error IS NOT NULL AND NOT EXISTS(SELECT FROM entity_files e WHERE e.file_id=f.id)),
                count(*) FILTER(WHERE f.class IN ('primary','extra') AND f.status='error' AND f.probed_at IS NOT NULL),
                count(*) FILTER(WHERE f.last_error='invalid_sidecar'),
                count(*) FILTER(WHERE f.class IN ('primary','extra') AND f.probed_at IS NULL AND NOT f.rescan_needed),
                count(*) FILTER(WHERE f.rescan_needed OR (f.status='error' AND NOT f.inspection_pending)),
                count(*) FILTER(WHERE f.inspection_pending OR f.verification_needed)
            FROM library_files f JOIN library_paths p ON p.id=f.library_path_id WHERE p.library_id=$1 AND f.status<>'missing'",
        ).bind(id).fetch_one(conn).await?;
        self.identified = identified as usize;
        self.needs_review = needs_review as usize;
        self.invalid_media = invalid_media as usize;
        self.invalid_sidecars = invalid_sidecars as usize;
        self.pending_probes = pending as usize;
        self.processing_failed = failed as usize;
        self.processing_pending = queued as usize;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn a_queued_scan_counts_only_what_is_left_to_process() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("scan_counts_test").await;
        crate::db::migrate(&pool).await?;
        let mut conn = pool.acquire().await?;
        let (library, path) = (Uuid::now_v7(), Uuid::now_v7());
        sqlx::query("INSERT INTO libraries (id,name,kind) VALUES($1,'Counts','movies')")
            .bind(library)
            .execute(&mut *conn)
            .await?;
        sqlx::query("INSERT INTO library_paths (id,library_id,path) VALUES($1,$2,'/films')")
            .bind(path)
            .bind(library)
            .execute(&mut *conn)
            .await?;
        // Status, waits for inspection, needs a rescan, waits for verification.
        for (at, (status, pending, rescan, verify)) in [
            ("ok", false, false, false),
            ("ok", true, false, false),
            ("ok", false, false, true),
            ("error", false, false, false),
            ("error", true, false, false),
            ("ok", false, true, false),
            ("missing", false, false, false),
        ]
        .into_iter()
        .enumerate()
        {
            sqlx::query(
                "INSERT INTO library_files (id,library_id,library_path_id,path,size_bytes,
                     modified_at,class,content_stamp,status,inspection_pending,rescan_needed,
                     verification_needed,last_error)
                 VALUES($1,$2,$3,$4,1,now(),'primary','stamp',$5,$6,$7,$8,'invalid_sidecar')",
            )
            .bind(Uuid::now_v7())
            .bind(library)
            .bind(path)
            .bind(format!("{at}.mkv"))
            .bind(status)
            .bind(pending)
            .bind(rescan)
            .bind(verify)
            .execute(&mut *conn)
            .await?;
        }
        let (mut queued, mut full) = (Report::default(), Report::default());
        queued.count_processing(&mut conn, library).await?;
        full.refresh(&mut conn, library).await?;
        assert_eq!(queued.processing_pending, full.processing_pending);
        assert_eq!(queued.processing_failed, full.processing_failed);
        assert_eq!(
            (queued.processing_pending, queued.processing_failed),
            (3, 2)
        );
        assert_eq!((queued.invalid_sidecars, full.invalid_sidecars), (0, 6));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn a_root_replaced_after_the_listing_writes_nothing() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("scan_root_test").await;
        crate::db::migrate(&pool).await?;
        let mut conn = pool.acquire().await?;
        let scratch = tempfile::tempdir()?;
        let base = scratch.path().canonicalize()?;
        let (root_path, aside) = (base.join("Films"), base.join("Aside"));
        fs::create_dir(&root_path)?;
        let library = Library {
            id: Uuid::now_v7(),
            name: "Synthetic root".into(),
            kind: crate::library::Kind::Movies,
        };
        let path_id = Uuid::now_v7();
        sqlx::query("INSERT INTO libraries (id,name,kind) VALUES($1,$2,$3)")
            .bind(library.id)
            .bind(&library.name)
            .bind(library.kind)
            .execute(&mut *conn)
            .await?;
        sqlx::query("INSERT INTO library_paths (id,library_id,path) VALUES($1,$2,$3)")
            .bind(path_id)
            .bind(library.id)
            .bind(root_path.to_str().unwrap())
            .execute(&mut *conn)
            .await?;
        let run_id: Uuid = sqlx::query_scalar(
            "INSERT INTO task_runs(record_type,id,added_count,changed_count,missing_count,failed_count,
             processed_count,reused_count,detected_count,online_count,started_at,library_id,task,queued_at,manual)
             VALUES ('task',uuidv7(),0,0,0,0,0,0,0,0,now(),$1,'library_scan',now(),true) RETURNING id",
        )
        .bind(library.id)
        .fetch_one(&mut *conn)
        .await?;
        let volume = Volume::fixture(&root_path);
        let identity = volume.identity().await?.stable;
        inventory::save_root_identity(&mut conn, library.id, path_id, &identity).await?;

        // What a listing of the root showed, before the root was replaced.
        let files = [inventory::File {
            path: "Film (2000).mkv".into(),
            class: "primary",
            asset: None,
            size_bytes: 1,
            modified_ns: 1,
            arrived_ns: None,
            stamp: "stamp".into(),
            object_key: None,
        }];
        let companions = companions::Index::default();
        let cancelled = CancellationToken::new();
        let prior = HashMap::new();
        let mut progressive = Progressive {
            pool: &pool,
            cancelled: &cancelled,
            path_id,
            run_id,
            prior: &prior,
            ready: HashMap::new(),
            stamps: HashSet::new(),
            objects: HashSet::new(),
            published: HashSet::new(),
            local_root: Some((volume, identity)),
        };
        let written = "SELECT count(*) FROM library_files";
        fs::rename(&root_path, &aside)?;
        fs::create_dir(&root_path)?;
        let refused = progressive
            .write(&mut conn, &library, &files, &companions, None)
            .await;
        assert!(refused.is_err());
        let count: i64 = sqlx::query_scalar(written).fetch_one(&mut *conn).await?;
        assert_eq!(count, 0);

        // The same write goes through once the listed root is back.
        fs::remove_dir(&root_path)?;
        fs::rename(&aside, &root_path)?;
        progressive
            .write(&mut conn, &library, &files, &companions, None)
            .await?;
        let count: i64 = sqlx::query_scalar(written).fetch_one(&mut *conn).await?;
        assert_eq!(count, 1);
        Ok(())
    }
}
