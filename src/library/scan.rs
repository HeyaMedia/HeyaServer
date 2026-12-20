use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use futures_util::TryStreamExt;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, PgPool, types::Json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{Library, bootstrap, companions, deferred, inventory};

#[derive(Debug, Default, Serialize, schemars::JsonSchema)]
#[schemars(rename = "ScanReport")]
pub struct Report {
    library: String,
    files: usize,
    classes: BTreeMap<&'static str, usize>,
    identified: usize,
    needs_review: usize,
    invalid_media: usize,
    invalid_sidecars: usize,
    probes: usize,
    pending_probes: usize,
    skipped_names: usize,
    ambiguous_names: usize,
    decode_checks: usize,
    added: usize,
    updated: usize,
    unchanged: usize,
    restored: usize,
    moved: usize,
    replaced: usize,
    missing: usize,
    processing_pending: usize,
    processing_failed: usize,
    inventory_ms: u64,
    processing_ms: Option<u64>,
}

#[derive(sqlx::FromRow)]
struct PreviousPath {
    path: String,
    media: bool,
    class: Option<String>,
    asset: Option<String>,
    stamp: Option<String>,
    #[sqlx(flatten)]
    file: Previous,
}

#[derive(sqlx::FromRow)]
struct Previous {
    id: Uuid,
    revision: Vec<u8>,
    needs_verify: bool,
    rescan_required: bool,
    missing: bool,
    object_key: Option<String>,
    size_bytes: i64,
    modified_ns: i64,
}

#[derive(Serialize)]
struct Change<'a> {
    id: Uuid,
    path: &'a str,
    class: &'static str,
    asset: Option<&'static str>,
    size_bytes: i64,
    modified_ns: i64,
    stamp: &'a str,
    object_key: Option<&'a str>,
    revision: String,
    companions: Vec<&'a companions::Companion<'a>>,
    force_probe: bool,
    verify: bool,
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
    id: i64,
    cancelled: &'a CancellationToken,
    bootstrap: Option<bootstrap::Options>,
    started: Instant,
    local: bool,
}

pub async fn run(
    pool: &PgPool,
    args: &super::Scan,
    job: Option<(i64, &tokio_util::sync::CancellationToken)>,
    bootstrap: Option<bootstrap::Options>,
) -> Result<Option<Report>> {
    let started = Instant::now();
    // The local caller drains this library while retaining the scan lock.
    // The processor can otherwise run concurrently with a later inventory.
    let processor = deferred::lock(args.id);
    let mut local = if job.is_none() {
        Some(
            processor
                .try_acquire(pool.acquire().await?)
                .await?
                .left()
                .context("library already scanning or processing")?,
        )
    } else {
        None
    };
    let lock = super::scan_lock(args.id);
    let mut conn = lock
        .try_acquire(pool.acquire().await?)
        .await?
        .left()
        .ok_or(Busy)?;
    // Read the current root only after taking the lock shared with relocation and deletion.
    let Some(library) = sqlx::query_as::<_, Library>(
        "SELECT id,name,kind,root_path,link_root,smb_url FROM library WHERE id=$1",
    )
    .bind(args.id)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(None);
    };
    // Holding the same session lock proves that any previous owner has gone.
    sqlx::query(
        "UPDATE scan_run SET stage='interrupted',finished_at=now()
        WHERE library_id=$1 AND finished_at IS NULL",
    )
    .bind(library.id)
    .execute(&mut *conn)
    .await?;
    let run_id: i64 =
        sqlx::query_scalar("INSERT INTO scan_run(library_id,job_id) VALUES($1,$2) RETURNING id")
            .bind(library.id)
            .bind(job.map(|j| j.0))
            .fetch_one(&mut *conn)
            .await?;
    let cancelled = async {
        match job {
            Some((_, token)) => token.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let walking = CancellationToken::new();
    let _stop_walking = walking.clone().drop_guard();
    let run = InventoryRun {
        id: run_id,
        cancelled: &walking,
        bootstrap,
        started,
        local: job.is_none(),
    };
    let result = tokio::select! {
        result=inventory(pool,&mut conn,&library,args,run)=>result.map(Some),
        _=cancelled=>Ok(None),
    };
    if !matches!(result, Ok(Some(_))) {
        let code = result.as_ref().err().map(failure_code);
        sqlx::query("UPDATE scan_run SET stage=$2,finished_at=now(),error_code=$3 WHERE id=$1 AND finished_at IS NULL")
            .bind(run_id).bind(if code.is_some() {"failed"}else{"cancelled"}).bind(code).execute(&mut *conn).await?;
    }
    let Some(mut report) = result? else {
        return Ok(None);
    };
    if let Some(ref mut processor) = local {
        let start = Instant::now();
        let stats = deferred::drain(processor, &library, args.probe_limit.map(|_| run_id)).await?;
        report.probes = stats.inspected;
        report.decode_checks = stats.verified;
        report.processing_ms = Some(start.elapsed().as_millis() as u64);
        report.refresh(processor, library.id).await?;
        let mut tx = conn.begin().await?;
        save_report(&mut tx, library.id, run_id, &report).await?;
        tx.commit().await?;
    }
    Ok(Some(report))
}

// Keep raw I/O errors, file paths and database messages out of API responses.
fn failure_code(err: &anyhow::Error) -> &'static str {
    let msg = err.to_string();
    if msg.starts_with("no primary") {
        "empty_library"
    } else if msg.starts_with("library changed") {
        "changed_during_scan"
    } else if msg.starts_with("library root") {
        "root_offline"
    } else if msg.starts_with("probe ") {
        "inspection_failed"
    } else if err.is::<sqlx::Error>() {
        "database_error"
    } else if err.is::<std::io::Error>() || err.is::<walkdir::Error>() {
        "io_error"
    } else {
        "scan_failed"
    }
}

async fn initial_walk(
    conn: &mut PgConnection,
    library: &Library,
    run_id: i64,
    cancelled: &CancellationToken,
) -> Result<inventory::Snapshot> {
    let visited = Arc::new(AtomicUsize::new(0));
    let walking = inventory::read(library, cancelled, Arc::clone(&visited));
    tokio::pin!(walking);
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    let mut last_visited = 0;
    let mut last_log = Instant::now();
    loop {
        tokio::select! {
            snapshot = &mut walking => return snapshot,
            _ = tick.tick() => {
                let count = visited.load(Ordering::Relaxed);
                if count != last_visited {
                    sqlx::query("UPDATE scan_run SET processed=$2 WHERE id=$1")
                        .bind(run_id).bind(count as i64).execute(&mut *conn).await?;
                    last_visited = count;
                }
                if library.smb_url.is_some() && last_log.elapsed() >= Duration::from_secs(15) {
                    tracing::info!(library_id=%library.id, entries=count, "walking SMB library");
                    last_log = Instant::now();
                }
            }
        }
    }
}

fn find_moves(
    files: &[inventory::File],
    previous: &mut HashMap<String, Previous>,
    skipped: &HashMap<String, inventory::SkipReason>,
) -> HashMap<String, Uuid> {
    // Most scans have no new location for an observed object. Only keep
    // reverse identities for possible moves and reject ambiguous hard links.
    let mut candidates: HashMap<&str, Option<&str>> = files
        .iter()
        .filter_map(|file| {
            let key = file.object_key.as_deref()?;
            let same = previous
                .get(&file.path)
                .and_then(|row| row.object_key.as_deref())
                == Some(key);
            (!same).then_some((key, None))
        })
        .collect();
    if candidates.is_empty() {
        return HashMap::new();
    }
    let mut counts = HashMap::new();
    for file in files {
        if let Some(key) = file.object_key.as_deref()
            && candidates.contains_key(key)
        {
            *counts.entry(key).or_insert(0_u32) += 1;
        }
    }
    for (path, row) in previous.iter() {
        if let Some(key) = row.object_key.as_deref()
            && counts.get(key) == Some(&1)
            && let Some(candidate) = candidates.get_mut(key)
        {
            if candidate.is_some() {
                counts.remove(key);
            } else {
                *candidate = Some(path);
            }
        }
    }
    let mut moves = HashMap::new();
    let mut moved_from = Vec::new();
    for file in files {
        let Some(key) = file.object_key.as_deref() else {
            continue;
        };
        let Some(Some(from)) = candidates.get(key) else {
            continue;
        };
        if *from == file.path
            || counts.get(key) != Some(&1)
            || inventory::under_skipped(from, skipped)
        {
            continue;
        }
        let row = &previous[*from];
        if row.size_bytes == file.size_bytes && row.modified_ns == file.modified_ns {
            moves.insert(file.path.clone(), row.id);
            moved_from.push((*from).to_owned());
        }
    }
    for from in moved_from {
        previous.remove(&from);
    }
    moves
}

/// Stage only observations which do not need a full inventory to resolve identity.
pub(super) struct Progressive<'a> {
    pool: &'a PgPool,
    run: i64,
    cancelled: &'a CancellationToken,
    known_objects: std::collections::HashSet<String>,
    published: HashMap<Uuid, bool>,
}

impl Progressive<'_> {
    pub(super) async fn write(
        &mut self,
        conn: &mut PgConnection,
        library: &Library,
        files: &[inventory::File],
        companions: &companions::Index<'_>,
        smb_root: Option<&Arc<inventory::BootstrapRoot>>,
    ) -> Result<()> {
        let mut ordered: Vec<_> = files.iter().collect();
        ordered.sort_by_key(|file| matches!(file.class, "primary" | "extra"));
        let mut hints = std::collections::HashSet::new();
        for files in ordered.chunks(512) {
            ensure!(!self.cancelled.is_cancelled(), "library scan cancelled");
            let paths: Vec<_> = files.iter().map(|file| file.path.as_str()).collect();
            let mut tx = conn.begin().await?;
            sqlx::query("SELECT id FROM library WHERE id=$1 FOR UPDATE")
                .bind(library.id)
                .fetch_one(&mut *tx)
                .await?;
            let existing = sqlx::query_as::<_, (String, Uuid, String, String, Option<String>, bool)>(
                "SELECT path,id,class,stamp,object_key,missing_since IS NOT NULL
                 FROM library_file WHERE library_id=$1 AND path=ANY($2) AND NOT retired",
            )
            .bind(library.id)
            .bind(&paths)
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .map(|(path, id, class, stamp, key, missing)| (path, (id, class, stamp, key, missing)))
            .collect::<HashMap<_, _>>();
            let mut changes = Vec::new();
            let mut staged = Vec::new();
            for &file in files {
                let hint = matches!(file.class, "nfo" | "plexmatch");
                let (id, added) = match existing.get(&file.path) {
                    Some((_, class, stamp, _, false)) if hint && class == file.class && stamp == &file.stamp => {
                        hints.insert((file.path.as_str(), file.stamp.as_str()));
                        continue;
                    }
                    Some((id, class, stamp, key, false))
                        if class == file.class && key.is_some() && key == &file.object_key
                            && stamp != &file.stamp => (*id, false),
                    // Replacements, moves and restorations use the complete snapshot.
                    Some(_) => continue,
                    None if file.object_key.as_ref().is_some_and(|key| self.known_objects.contains(key)) => continue,
                    None => (Uuid::new_v4(), true),
                };
                let (revision, assets) = observation(library.kind, file, companions);
                // The worker must see matching identity hints before parsing a title.
                // A local verification batch can split a file from its hint.
                if assets.iter().any(|asset| {
                    let path = asset.path.to_ascii_lowercase();
                    (path.ends_with(".nfo") || path.ends_with(".plexmatch"))
                        && !hints.contains(&(asset.path, asset.stamp))
                }) {
                    continue;
                }
                if hint {
                    hints.insert((file.path.as_str(), file.stamp.as_str()));
                }
                changes.push(Change {
                    id,
                    path: &file.path,
                    class: file.class,
                    asset: file.asset,
                    size_bytes: file.size_bytes,
                    modified_ns: file.modified_ns,
                    stamp: &file.stamp,
                    object_key: file.object_key.as_deref(),
                    revision: hex::encode(revision),
                    companions: assets,
                    force_probe: false,
                    verify: false,
                });
                staged.push((id, added));
            }
            if changes.is_empty() {
                continue;
            }
            write_changes(&mut tx, library.id, self.run, &changes, true).await?;
            deferred::schedule(self.pool, &mut tx, library.id).await?;
            if let Some(root) = smb_root {
                tokio::time::timeout(Duration::from_secs(3), root.clone().check_mount())
                    .await.map_err(|_| anyhow::anyhow!("library root unavailable"))??;
            }
            ensure!(!self.cancelled.is_cancelled(), "library scan cancelled");
            tx.commit().await?;
            self.known_objects.extend(changes.iter().filter_map(|file| file.object_key.map(str::to_owned)));
            for (id, added) in staged {
                self.published.entry(id).or_insert(added);
            }
        }
        Ok(())
    }
}

fn observation<'a>(
    kind: super::Kind,
    file: &inventory::File,
    companions: &'a companions::Index<'a>,
) -> (impl AsRef<[u8]>, Vec<&'a companions::Companion<'a>>) {
    let mut digest = Sha256::new();
    for field in [file.class, file.asset.unwrap_or(""), &file.stamp] {
        digest.update(field);
        digest.update([0]);
    }
    let assets = if matches!(file.class, "primary" | "extra") {
        companions.for_media(kind, file, &mut digest)
    } else {
        Vec::new()
    };
    (digest.finalize(), assets)
}

async fn inventory(
    pool: &PgPool,
    conn: &mut PgConnection,
    library: &Library,
    args: &super::Scan,
    run: InventoryRun<'_>,
) -> Result<Report> {
    let InventoryRun {
        id: run_id,
        cancelled,
        bootstrap,
        started,
        local,
    } = run;
    // A resumed branch is evidence for its own files only. Before inferring a
    // removal from an indexed root, require an independent full observation.
    let incremental: bool = if library.smb_url.is_some() {
        sqlx::query_scalar("SELECT scanned_at IS NOT NULL OR EXISTS (SELECT FROM library_file WHERE library_id=$1) FROM library WHERE id=$1")
            .bind(library.id).fetch_one(&mut *conn).await?
    } else {
        false
    };
    let bootstrap = bootstrap.or_else(|| library.smb_url.as_ref().map(|_| bootstrap::Options {
        batch_size: 64,
        restart: false,
    }));
    let mut progressive = if !local && args.probe_limit.is_none() && !args.reprobe && !args.verify {
        let objects = sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT object_key FROM library_file WHERE library_id=$1 AND NOT retired AND object_key IS NOT NULL",
        )
        .bind(library.id)
        .fetch_all(&mut *conn)
        .await?;
        Some(Progressive {
            pool,
            run: run_id,
            cancelled,
            known_objects: objects.into_iter().collect(),
            published: HashMap::new(),
        })
    } else {
        None
    };
    let (bootstrap_root, snapshot) = if let Some(options) = bootstrap {
        let (root, snapshot) = bootstrap::stage(conn, library, run_id, options, cancelled, progressive.as_mut()).await?;
        (Some(root), snapshot)
    } else {
        (None, initial_walk(conn, library, run_id, cancelled).await?)
    };
    let bootstrapping = bootstrap_root.is_some() && !incremental;
    let snapshot = Arc::new(snapshot);
    let mut companions = companions::Index::default();
    for file in &snapshot.files {
        companions.insert(&file.path, &file.stamp, file.class, file.asset);
    }
    if !bootstrapping {
        sqlx::query("UPDATE scan_run SET stage='inspecting',total=$2,processed=0 WHERE id=$1")
            .bind(run_id).bind(snapshot.files.len() as i64).execute(&mut *conn).await?;
        let processed = Arc::new(AtomicUsize::new(0));
        let verify = inventory::verify(library, snapshot.clone(), cancelled, processed.clone());
        tokio::pin!(verify);
        let mut staged = 0;
        loop {
            tokio::select! {
                result = &mut verify => break result?,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {
                    let count = processed.load(Ordering::Relaxed);
                    sqlx::query("UPDATE scan_run SET processed=$2 WHERE id=$1 AND processed<>$2")
                        .bind(run_id).bind(count as i64).execute(&mut *conn).await?;
                    if bootstrap_root.is_none()
                        && let Some(progressive) = &mut progressive
                        && count > staged
                    {
                        progressive.write(conn, library, &snapshot.files[staged..count], &companions, None).await?;
                        staged = count;
                    }
                }
            }
        }
    }
    let early = progressive.as_ref().map(|progress| &progress.published);
    let mut previous = HashMap::new();
    let mut previous_has_media = false;
    let mut skipped_sidecars = Vec::new();
    {
        let mut rows = sqlx::query_as::<_, PreviousPath>(
            "SELECT id,path,revision,class IN ('primary','extra') media,
                    CASE WHEN $2 AND class NOT IN ('primary','extra') THEN class END class,
                    CASE WHEN $2 AND class NOT IN ('primary','extra') THEN asset END asset,
                    CASE WHEN $2 AND class NOT IN ('primary','extra') THEN stamp END stamp,
                    probe->'sample_decoded' IS NULL AND NOT coalesce(probe ? 'error',false) needs_verify,
                    (coalesce(probe @> '{\"rescan_required\":true}',false) OR EXISTS (
                        SELECT FROM library_file_work w WHERE w.file_id=library_file.id
                        AND w.due IS NULL AND w.error_code IS NOT NULL)) rescan_required,
                    missing_since IS NOT NULL missing,object_key,size_bytes,modified_ns
             FROM library_file WHERE library_id=$1 AND NOT retired",
        )
        .bind(library.id)
        .bind(!snapshot.skipped.is_empty())
        .fetch(&mut *conn);
        while let Some(row) = rows.try_next().await? {
            previous_has_media |= row.media && !row.file.missing;
            // Keep the last confirmed sidecars under unobservable names.
            if let (Some(stamp), Some(class)) = (row.stamp, row.class)
                && !row.file.missing
                && inventory::under_skipped(&row.path, &snapshot.skipped)
            {
                skipped_sidecars.push((row.path.clone(), stamp, class, row.asset));
            }
            previous.insert(row.path, row.file);
        }
    }
    ensure!(
        args.allow_empty
            || snapshot.files.iter().any(|f| f.class == "primary")
            || !previous_has_media,
        "no primary media found, previous scan preserved. Check the mount or use --allow-empty"
    );
    let mut moves = if previous.is_empty() {
        HashMap::new()
    } else {
        find_moves(&snapshot.files, &mut previous, &snapshot.skipped)
    };
    skipped_sidecars.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    for (path, stamp, class, asset) in &skipped_sidecars {
        companions.insert(path, stamp, class, asset.as_deref());
    }

    if let Some(publication) = &bootstrap_root {
        publication.finish(cancelled).await?;
    }
    sqlx::query("UPDATE scan_run SET stage='publishing',total=$2,processed=$2 WHERE id=$1")
        .bind(run_id)
        .bind(snapshot.files.len() as i64)
        .execute(&mut *conn)
        .await?;
    let mut tx = conn.begin().await?;
    sqlx::query("SELECT id FROM library WHERE id=$1 FOR UPDATE")
        .bind(library.id)
        .fetch_one(&mut *tx)
        .await?;
    if bootstrapping && early.is_none_or(HashMap::is_empty) {
        bootstrap::require_empty(&mut tx, library.id).await?;
    }

    let mut retire: Vec<_> = moves.values().copied().collect();
    retire.extend(snapshot.files.iter().filter_map(|file| {
        let old = previous.get(&file.path)?;
        (moves.contains_key(&file.path)
            || (old.object_key.is_some() && old.object_key != file.object_key))
            .then_some(old.id)
    }));
    for retire in retire.chunks(512) {
        // Vacate both names of a swap before updating either one.
        sqlx::query("UPDATE library_file SET retired=true,missing_since=now() WHERE id=ANY($1)")
            .bind(retire)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM library_file_work WHERE file_id=ANY($1)")
            .bind(retire)
            .execute(&mut *tx)
            .await?;
    }

    let mut report = Report {
        library: library.name.clone(),
        files: snapshot.files.len(),
        skipped_names: snapshot.skipped.len(),
        ambiguous_names: snapshot
            .skipped
            .values()
            .filter(|&&reason| reason == inventory::SkipReason::CaseCollision)
            .count(),
        ..Default::default()
    };
    if let Some(early) = early {
        report.added = early.values().filter(|&&added| added).count();
        report.updated = early.len() - report.added;
    }
    let mut changes = Vec::new();
    for file in &snapshot.files {
        *report.classes.entry(file.class).or_default() += 1;
        let media = matches!(file.class, "primary" | "extra");
        let (revision, assets) = observation(library.kind, file, &companions);
        let old = previous.remove(&file.path);
        let force_probe = media && args.reprobe;
        let verify = media && args.verify;
        let id = if let Some(id) = moves.remove(&file.path) {
            report.moved += 1;
            id
        } else {
            match old {
                Some(row) if row.missing && (row.object_key.is_none() || row.object_key == file.object_key) => {
                    report.restored += 1;
                    row.id
                }
                Some(row) if row.object_key.is_some() && row.object_key != file.object_key => {
                    report.replaced += 1;
                    Uuid::new_v4()
                }
                Some(row)
                    if !row.rescan_required
                        && !force_probe
                        && !(verify && row.needs_verify)
                        && row.revision.as_slice() == revision.as_ref() =>
                {
                    report.unchanged += usize::from(!early.is_some_and(|ids| ids.contains_key(&row.id)));
                    continue;
                }
                Some(row) => {
                    report.updated += usize::from(!early.is_some_and(|ids| ids.contains_key(&row.id)));
                    row.id
                }
                None => {
                    report.added += 1;
                    Uuid::new_v4()
                }
            }
        };
        changes.push(Change {
            id,
            path: &file.path,
            class: file.class,
            asset: file.asset,
            size_bytes: file.size_bytes,
            modified_ns: file.modified_ns,
            stamp: &file.stamp,
            object_key: file.object_key.as_deref(),
            revision: hex::encode(revision),
            companions: assets,
            force_probe,
            verify,
        });
        if changes.len() == 512 {
            write_changes(
                &mut tx,
                library.id,
                run_id,
                &changes,
                args.probe_limit.is_none(),
            )
            .await?;
            changes.clear();
        }
    }
    if !changes.is_empty() {
        write_changes(
            &mut tx,
            library.id,
            run_id,
            &changes,
            args.probe_limit.is_none(),
        )
        .await?;
    }
    let missing: Vec<_> = previous
        .into_iter()
        .filter(|(path, r)| !r.missing && !inventory::under_skipped(path, &snapshot.skipped))
        .map(|(_, r)| r.id)
        .collect();
    report.missing = missing.len();
    for missing in missing.chunks(512) {
        sqlx::query("UPDATE library_file SET missing_since=now() WHERE id=ANY($1)")
            .bind(missing)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM library_file_work WHERE file_id=ANY($1)")
            .bind(missing)
            .execute(&mut *tx)
            .await?;
    }
    if !retire.is_empty() || !missing.is_empty() || report.restored != 0 {
        sqlx::query("UPDATE library SET scan_catalog_dirty=true WHERE id=$1")
            .bind(library.id)
            .execute(&mut *tx)
            .await?;
    }
    // Persist the need to publish even for an empty initial inventory, so
    // dispatch recovery can distinguish a lost delivery from a settings edit.
    sqlx::query("UPDATE library SET scan_catalog_dirty=true WHERE id=$1 AND NOT indexed AND NOT scan_catalog_dirty")
        .bind(library.id).execute(&mut *tx).await?;
    let woke =
        deferred::release_probes(&mut tx, library.id, args.probe_limit, run_id, local).await?;
    report.updated += woke;
    report.unchanged = report.unchanged.saturating_sub(woke);
    deferred::schedule(pool, &mut tx, library.id).await?;
    sqlx::query("DELETE FROM library_bootstrap WHERE library_id=$1")
        .bind(library.id)
        .execute(&mut *tx)
        .await?;
    report.refresh(&mut tx, library.id).await?;
    report.inventory_ms = started.elapsed().as_millis() as u64;
    save_report(&mut tx, library.id, run_id, &report).await?;
    if let Some(publication) = &bootstrap_root {
        publication.save_identity(&mut tx, library.id).await?;
        publication.commit_guard().await?;
    }
    ensure!(!cancelled.is_cancelled(), "library scan cancelled");
    tx.commit().await?;
    Ok(report)
}

async fn write_changes(
    conn: &mut PgConnection,
    id: Uuid,
    generation: i64,
    changes: &[Change<'_>],
    probe_all: bool,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO library_file AS old (id,library_id,path,class,asset,size_bytes,modified_ns,
                stamp,revision,probe,object_key,companions)
         SELECT id,$1,path,class,asset,size_bytes,modified_ns,stamp,decode(revision,'hex'),
                CASE WHEN class IN ('primary','extra') THEN '{\"pending\":true}'::jsonb END,
                object_key,companions
         FROM jsonb_to_recordset($2) AS x(id uuid,path text,class text,asset text,size_bytes bigint,
            modified_ns bigint,stamp text,revision text,object_key text,companions jsonb)
         ON CONFLICT(id) DO UPDATE SET path=excluded.path,class=excluded.class,asset=excluded.asset,
            size_bytes=excluded.size_bytes,modified_ns=excluded.modified_ns,stamp=excluded.stamp,
            revision=excluded.revision,object_key=excluded.object_key,companions=excluded.companions,
            probe=CASE WHEN old.stamp=excluded.stamp AND excluded.probe IS NOT NULL
                           AND NOT coalesce(old.probe ? 'rescan_required',false)
                       THEN coalesce(old.probe,excluded.probe) ELSE excluded.probe END,
            sidecar=CASE WHEN old.stamp=excluded.stamp AND old.class=excluded.class THEN old.sidecar END,
            issue=CASE WHEN old.class=excluded.class THEN old.issue END,
            retired=false,missing_since=NULL"
    ).bind(id).bind(Json(changes)).execute(&mut *conn).await?;
    sqlx::query(
        "WITH candidates AS (
             SELECT f.id,f.path,f.class,x.force_probe,
                 x.verify AND f.probe->'sample_decoded' IS NULL AND NOT coalesce(f.probe ? 'error',false) verify,
                 coalesce(f.probe @> '{\"inspector\":2}',false) has_probe
             FROM jsonb_to_recordset($3) AS x(id uuid,force_probe bool,verify bool)
             JOIN library_file f ON f.id=x.id
             WHERE f.class IN ('primary','extra','nfo','plexmatch')
         ), work AS (
             SELECT *, class IN ('primary','extra') AND (force_probe OR verify OR NOT has_probe) needs_probe
             FROM candidates
         )
         INSERT INTO library_file_work AS old (file_id,library_id,generation,path,sidecar,parse_entry,
                probe_required,probe,force_probe,verify,due)
         SELECT id,$1,$2,path,class IN ('nfo','plexmatch'),class='primary',
                needs_probe,needs_probe AND $4,force_probe,verify,
                CASE WHEN class <> 'extra' OR (needs_probe AND $4) THEN now() END
         FROM work
         ON CONFLICT(file_id) DO UPDATE SET generation=excluded.generation,path=excluded.path,
            sidecar=excluded.sidecar,parse_entry=excluded.parse_entry,
            probe_required=excluded.probe_required OR old.probe_required,
            probe=excluded.probe OR (old.probe AND old.due IS NOT NULL),
            force_probe=excluded.force_probe OR old.force_probe,verify=excluded.verify OR old.verify,
            due=coalesce(excluded.due,CASE WHEN old.probe THEN old.due END),attempts=0,error_code=NULL"
    ).bind(id).bind(generation).bind(Json(changes)).bind(probe_all).execute(&mut *conn).await?;
    if changes.iter().any(|file| file.class != "primary") {
        let removed = sqlx::query(
            "DELETE FROM library_entry e USING jsonb_to_recordset($1) AS x(id uuid,class text)
             WHERE e.file_id=x.id AND x.class<>'primary'",
        )
        .bind(Json(changes))
        .execute(&mut *conn)
        .await?;
        if removed.rows_affected() != 0 {
            sqlx::query("UPDATE library SET scan_catalog_dirty=true WHERE id=$1")
                .bind(id)
                .execute(conn)
                .await?;
        }
    }
    Ok(())
}

impl Report {
    async fn refresh(&mut self, conn: &mut PgConnection, id: Uuid) -> Result<()> {
        (
            self.identified, self.needs_review, self.invalid_media, self.invalid_sidecars, self.pending_probes,
        ) = sqlx::query_as::<_, (i64,i64,i64,i64,i64)>(
            "SELECT count(e.file_id), count(*) FILTER(WHERE f.class='primary' AND e.file_id IS NULL AND f.issue IS NOT NULL),
                    count(*) FILTER(WHERE f.probe ? 'error'),
                    count(*) FILTER(WHERE f.issue='invalid_sidecar'),
                    count(*) FILTER(WHERE f.probe @> '{\"pending\":true}')
             FROM library_file f LEFT JOIN library_entry e ON e.file_id=f.id
             WHERE f.library_id=$1 AND NOT f.retired AND f.missing_since IS NULL"
        ).bind(id).fetch_one(&mut *conn).await.map(|(a,b,c,d,e)| (a as usize,b as usize,c as usize,d as usize,e as usize))?;
        let (pending, failed): (i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER(WHERE due IS NOT NULL),
                    count(*) FILTER(WHERE due IS NULL AND error_code IS NOT NULL)
             FROM library_file_work WHERE library_id=$1",
        )
        .bind(id)
        .fetch_one(conn)
        .await?;
        self.processing_pending = pending as usize;
        self.processing_failed = failed as usize;
        Ok(())
    }
}

async fn save_report(
    conn: &mut PgConnection,
    id: Uuid,
    run_id: i64,
    report: &Report,
) -> Result<()> {
    sqlx::query("UPDATE scan_run SET stage='completed',finished_at=coalesce(finished_at,clock_timestamp()),report=$2 WHERE id=$1")
        .bind(run_id).bind(Json(report)).execute(&mut *conn).await?;
    sqlx::query("UPDATE library SET scanned_at=(SELECT finished_at FROM scan_run WHERE id=$3),last_report=$2 WHERE id=$1")
        .bind(id).bind(Json(report)).bind(run_id).execute(conn).await?;
    Ok(())
}
