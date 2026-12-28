//! Inspect committed observations and publish file facts with their catalog entries.
use std::{
    collections::HashMap,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use riverqueue::{
    Client, InsertOpts, Job, JobArgs, JobState, UniqueOpts, WorkContext, WorkOutcome, Worker,
    WorkerTimeout,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool, Postgres, Transaction, postgres::PgAdvisoryLock};
use uuid::Uuid;

use super::{
    Kind, Library,
    inventory::{self, facts},
    parse, probe,
    progress::{self, Phase, Progress, Task},
    sidecar,
    volume::{self, Root, Volume},
};
use heya_files::standstill::Watch;

pub(crate) mod identify;

pub(crate) const DEFAULT_LIMIT: u32 = 250;
pub(crate) const MAX_LIMIT: u32 = 1000;
const BATCH: i64 = 64;
const PARALLEL_INSPECTIONS: usize = 6;
/// Sessions of the pool that inspections leave to others.
const SPARE_SESSIONS: u32 = 8;
const ATTEMPTS: i32 = 4;
const BUSY_DELAY: Duration = Duration::from_secs(2);
const PROCESS_WINDOW: Duration = Duration::from_secs(8);
/// One job goes on this long, since a snoozed job waits for the scheduler.
const JOB_WINDOW: Duration = Duration::from_secs(60);
const SHARED_PROBES: usize = 512;

/// Probe results by content stamp and extension. Hard links share one read, also
/// when they fall in different batches.
type Probes = HashMap<(String, String), Value>;

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "library_probe", unique(by_args))]
pub(crate) struct ProbeFiles {
    #[river(unique)]
    library_id: Uuid,
    limit: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "library_process")]
pub(crate) struct Process {
    id: Uuid,
}

pub(crate) struct Processor(pub PgPool);
pub(crate) struct Prober(pub PgPool);

#[derive(Default, Debug, Serialize)]
pub(super) struct Report {
    selected: usize,
    pub(super) inspected: usize,
    pub(super) verified: usize,
    reused: usize,
    invalid_media: usize,
    rescan_required: usize,
    busy: usize,
    failed: usize,
    more_pending: bool,
}

#[derive(Clone, Copy, Default)]
struct Scope<'a> {
    files: Option<&'a [Uuid]>,
    probe_limit: Option<usize>,
    worker_pool: Option<&'a PgPool>,
}

#[derive(sqlx::FromRow)]
struct Pending {
    id: Uuid,
    path: String,
    stamp: String,
    version: String,
    size_bytes: i64,
    class: String,
    probed: bool,
    verify: bool,
    attempts: i32,
}

struct Processed<'a> {
    work: &'a Pending,
    probe: Option<Value>,
    entry: Option<parse::Entry>,
    issue: Option<&'static str>,
    hints: Option<Option<sidecar::Hints>>,
    /// An NFO that only Heya wrote. It says nothing new about its title.
    own: bool,
    failure: Option<&'static str>,
}

impl<'a> Processed<'a> {
    fn new(work: &'a Pending) -> Self {
        Self {
            work,
            probe: None,
            entry: None,
            issue: None,
            hints: None,
            own: false,
            failure: None,
        }
    }
}

pub(super) fn lock(id: Uuid) -> PgAdvisoryLock {
    PgAdvisoryLock::new(format!("heya:library-process:{id}"))
}

fn options() -> InsertOpts {
    InsertOpts::default()
        .with_queue("library_processing")
        .with_max_attempts(5)
        .with_unique(UniqueOpts::new().with_by_args(true).with_by_state([
            JobState::Available,
            JobState::Pending,
            JobState::Scheduled,
            JobState::Retryable,
            JobState::Running,
        ]))
}

pub(crate) async fn enqueue(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    library_id: Uuid,
    limit: u32,
) -> Result<i64> {
    validate_limit(limit)?;
    let client = Client::builder(pool.clone()).build()?;
    Ok(client
        .insert(ProbeFiles { library_id, limit })
        .opts(options())
        .tx(tx)
        .await?
        .id())
}

pub(super) async fn schedule(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<()> {
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM library_files f JOIN library_paths p ON p.id=f.library_path_id
         JOIN libraries l ON l.id=p.library_id WHERE l.id=$1 AND l.removed_at IS NULL
         AND f.status<>'missing' AND NOT f.rescan_needed AND (f.inspection_pending OR f.verification_needed))",
    ).bind(id).fetch_one(&mut **tx).await?;
    if pending {
        Client::builder(pool.clone())
            .build()?
            .insert(Process { id })
            .opts(options())
            .tx(tx)
            .await?;
    }
    Ok(())
}

// Recover a committed batch if a worker exits or finishes while a scan queues more.
pub(crate) async fn maintain(pool: &PgPool) -> Result<()> {
    let mut timer = tokio::time::interval(Duration::from_secs(15));
    loop {
        timer.tick().await;
        if let Err(error) = recover(pool).await {
            tracing::warn!(%error,"could not dispatch deferred sources");
        }
        if let Err(error) = identify::dispatch(pool).await {
            tracing::warn!(%error,"could not dispatch video identification");
        }
    }
}

async fn recover(pool: &PgPool) -> Result<()> {
    let mut tx = pool.begin().await?;
    // Files set aside after a single failed read still have attempts left.
    sqlx::query(
        "UPDATE library_files SET rescan_needed=false,inspection_pending=true
         WHERE rescan_needed AND last_error='source_changed' AND retry_count<$1
           AND status<>'missing'",
    )
    .bind(ATTEMPTS)
    .execute(&mut *tx)
    .await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT l.id FROM libraries l WHERE l.removed_at IS NULL
         AND EXISTS (SELECT FROM library_paths p JOIN library_files f ON f.library_path_id=p.id
             WHERE p.library_id=l.id AND f.status<>'missing' AND NOT f.rescan_needed
               AND (f.inspection_pending OR f.verification_needed))
         AND NOT EXISTS (SELECT FROM river_job j WHERE j.kind='library_process' AND j.args->>'id'=l.id::text
             AND j.state IN ('available','scheduled','running','retryable','pending'))
         ORDER BY l.id LIMIT 16 FOR UPDATE SKIP LOCKED",
    ).fetch_all(&mut *tx).await?;
    for id in ids {
        schedule(pool, &mut tx, id).await?;
    }
    tx.commit().await?;
    Ok(())
}

pub(super) async fn library(conn: &mut PgConnection, id: Uuid) -> Result<Option<Library>> {
    Ok(
        sqlx::query_as("SELECT id,name,kind FROM libraries WHERE id=$1 AND removed_at IS NULL")
            .bind(id)
            .fetch_optional(conn)
            .await?,
    )
}

async fn candidates(
    conn: &mut PgConnection,
    root: &Root,
    scope: Scope<'_>,
) -> Result<Vec<Pending>> {
    let mut files: Vec<Pending> = sqlx::query_as(
        "SELECT id,path,content_stamp stamp,xmin::text version,size_bytes,class,
                probed_at IS NOT NULL probed,verification_needed verify,retry_count attempts
         FROM library_files WHERE library_path_id=$1 AND status<>'missing' AND NOT rescan_needed
           AND (inspection_pending OR verification_needed)
           AND ($2::uuid[] IS NULL OR id=ANY($2) OR class='sidecar')
         ORDER BY (class='sidecar') DESC,retry_count,path LIMIT $3",
    )
    .bind(root.id)
    .bind(scope.files)
    .bind(BATCH)
    .fetch_all(conn)
    .await?;
    // Publish a sidecar's typed hints before identifying any file that may use it.
    if files.first().is_some_and(|file| file.class == "sidecar") {
        files.retain(|file| file.class == "sidecar");
    }
    Ok(files)
}

async fn hints(conn: &mut PgConnection, files: &[Pending]) -> Result<parse::Sidecars> {
    let primary_ids: Vec<_> = files
        .iter()
        .filter(|file| file.class == "primary")
        .map(|file| file.id)
        .collect();
    sidecars(conn, &primary_ids).await
}

/// The sidecar hints beside these primary files. Paths are relative, so pass
/// files from one library path at a time.
pub(super) async fn sidecars(
    conn: &mut PgConnection,
    primary_ids: &[Uuid],
) -> Result<parse::Sidecars> {
    let ignored: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM library_files f JOIN libraries_config c ON c.library_id=f.library_id
         AND c.library_path_id IS NULL AND c.key='use_local_data' AND c.value='false'
         WHERE f.id=$1)",
    )
    .bind(primary_ids.first())
    .fetch_one(&mut *conn)
    .await?;
    if ignored {
        return Ok(Default::default());
    }
    let assets: HashMap<_, _> = facts::associations(conn, primary_ids)
        .await?
        .into_iter()
        .filter(|asset| asset.hint_ready)
        .map(|asset| (asset.asset_id, parse::fold_name(&asset.path)))
        .collect();
    let asset_ids: Vec<_> = assets.keys().copied().collect();
    Ok(facts::load(conn, &asset_ids)
        .await?
        .into_iter()
        .filter_map(|(id, facts)| Some((assets.get(&id)?.clone(), facts.hints?)))
        .collect())
}

async fn process_file<'a>(
    conn: &mut PgConnection,
    volume: &Volume,
    kind: Kind,
    work: &'a Pending,
    hints: &parse::Sidecars,
    cached: Option<&Value>,
    cache: &mut HashMap<(String, String), Value>,
    scope: Scope<'_>,
    stats: &mut Report,
) -> Result<Option<Processed<'a>>> {
    let mut result = Processed::new(work);
    let path = Path::new(&work.path);
    if work.class == "sidecar" {
        let file = volume.checked(path, &work.stamp).await?;
        let target = file.target().to_owned();
        let (mut hints, hash) = sidecar::read(
            file,
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case(".plexmatch")),
        )
        .await?;
        ensure!(
            volume.checked(path, &work.stamp).await?.target() == target,
            "source_changed"
        );
        // What Heya wrote itself must not confirm its own match. Of a file
        // that it added to, what the other program wrote counts.
        let path_id = sqlx::query_scalar("SELECT library_path_id FROM library_files WHERE id=$1")
            .bind(work.id)
            .fetch_one(&mut *conn)
            .await?;
        match sidecar::written(&mut *conn, path_id, &work.path, &hash).await? {
            Some(None) => {
                result.own = true;
                return Ok(Some(result));
            }
            Some(Some(original)) => {
                let copy = crate::storage::dir("replaced").join(hex::encode(original));
                hints = match tokio::fs::read_to_string(copy).await {
                    Ok(text) => sidecar::parse(&text, false),
                    Err(error) => {
                        tracing::warn!(file_id = %work.id, %error, "the original of an NFO is gone");
                        result.own = true;
                        return Ok(Some(result));
                    }
                };
            }
            None => {}
        }
        result.issue = hints.is_none().then_some("invalid_sidecar");
        result.hints = Some(hints);
        return Ok(Some(result));
    }
    // A stored failure is never reused: asking for another inspection of a
    // failed file must read it again.
    let mut probe = cached
        .filter(|value| work.probed && value["inspector"] == 2 && value.get("error").is_none());
    let budget = scope
        .probe_limit
        .is_none_or(|limit| stats.inspected < limit);
    if (budget && probe.is_none()) || work.verify {
        let file_lock = PgAdvisoryLock::new(format!("heya:probe:{}", work.id));
        let Some(_file_guard) = file_lock.try_acquire(conn).await?.left() else {
            return Ok(None);
        };
        let file = volume.checked(path, &work.stamp).await?;
        let extension = file
            .target()
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let key = (work.stamp.clone(), extension);
        let (mut value, inspected) = if let Some(value) = probe.or_else(|| cache.get(&key)) {
            (value.clone(), false)
        } else {
            let value = if kind == Kind::Books {
                super::books::read(&file, work.size_bytes).await
            } else {
                probe::read(&file).await
            }
            .with_context(|| format!("probe {}", work.path))?;
            (value, true)
        };
        let verify = work.verify
            && kind != Kind::Books
            && value.get("error").is_none()
            && value.get("sample_decoded").is_none();
        if verify {
            let ok = probe::verify(&file.input().await?).await?;
            value["sample_decoded"] = json!(ok);
            if !ok {
                value["error"] = json!("sample_decode_failed");
            }
        }
        ensure!(
            volume.checked(path, &work.stamp).await?.target() == file.target(),
            "source_changed"
        );
        value["inspector"] = json!(2);
        stats.inspected += usize::from(inspected);
        stats.reused += usize::from(!inspected);
        stats.verified += usize::from(verify);
        stats.invalid_media += usize::from(value.get("error").is_some());
        if value.get("error").is_none() {
            cache.insert(key, value.clone());
        }
        result.probe = Some(value);
        probe = result.probe.as_ref();
    }
    if work.class == "primary" {
        (result.entry, result.issue) = parse::identify(kind, &work.path, hints, probe);
    }
    Ok(Some(result))
}

/// Save what was read from each file, before the library is locked. This is most
/// of the writing, and everything that publishes metadata waits for that lock.
/// The files stay pending until their entries are applied. Returns the new
/// version of each saved file. One that something else holds is left out, so
/// this never waits and cannot deadlock with work that holds the library.
async fn save_facts(
    conn: &mut PgConnection,
    kind: Kind,
    results: &[Processed<'_>],
) -> Result<HashMap<Uuid, String>> {
    let new: HashMap<Uuid, &Processed<'_>> = results
        .iter()
        .filter(|r| r.failure.is_none() && (r.probe.is_some() || r.hints.is_some() || r.own))
        .map(|r| (r.work.id, r))
        .collect();
    if new.is_empty() {
        return Ok(HashMap::new());
    }
    let mut tx = crate::db::begin_found(conn).await?;
    let free: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id,xmin::text FROM library_files WHERE id=ANY($1) AND status<>'missing'
         FOR UPDATE SKIP LOCKED",
    )
    .bind(new.keys().copied().collect::<Vec<_>>())
    .fetch_all(&mut *tx)
    .await?;
    let mut saved = Vec::new();
    for (id, version) in free {
        let result = new[&id];
        if version == result.work.version {
            save_facts_of(&mut tx, kind, result).await?;
            saved.push(id);
        }
    }
    let versions = sqlx::query_as("SELECT id,xmin::text FROM library_files WHERE id=ANY($1)")
        .bind(saved)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
    tx.commit().await?;
    Ok(versions)
}

async fn save_facts_of(conn: &mut PgConnection, kind: Kind, result: &Processed<'_>) -> Result<()> {
    let id = result.work.id;
    if let Some(probe) = &result.probe {
        facts::save_probe(conn, id, kind, probe).await?;
    }
    let own = result.own.then_some(&None);
    if let Some(hints) = result.hints.as_ref().or(own) {
        facts::save_hints(conn, id, hints.as_ref()).await?;
        sqlx::query("UPDATE library_files SET probed_at=clock_timestamp(),status=$2 WHERE id=$1")
            .bind(id)
            .bind(if hints.is_some() || result.own {
                "ok"
            } else {
                "error"
            })
            .execute(conn)
            .await?;
    }
    Ok(())
}

async fn apply(
    conn: &mut PgConnection,
    library: &Library,
    results: Vec<Processed<'_>>,
) -> Result<()> {
    if results.is_empty() {
        return Ok(());
    }
    let saved = save_facts(conn, library.kind, &results).await?;
    let mut tx = crate::db::begin_found(conn).await?;
    super::lock_live(&mut tx, library.id).await?;
    let ids: Vec<_> = results.iter().map(|result| result.work.id).collect();
    let current: HashMap<_, _> = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT id,xmin::text FROM library_files WHERE id=ANY($1) AND status<>'missing' FOR UPDATE",
    )
    .bind(ids)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    let mut entries = Vec::new();
    for result in results {
        let work = result.work;
        let version = saved.get(&work.id).unwrap_or(&work.version);
        if current.get(&work.id) != Some(version) {
            continue;
        }
        if let Some(error) = result.failure {
            // A read can fail on storage that only seemed to change, so both
            // failures are retried. A real change then waits for a scan.
            let retry = work.attempts + 1 < ATTEMPTS;
            let rescan = !retry && error == "source_changed";
            sqlx::query("UPDATE library_files SET inspection_pending=$2,
                verification_needed=verification_needed AND $2,rescan_needed=$3,
                retry_count=retry_count+1,last_error=$4,
                status=CASE WHEN NOT $2 AND probed_at IS NULL THEN 'error' ELSE status END WHERE id=$1")
                .bind(work.id).bind(retry).bind(rescan).bind(error).execute(&mut *tx).await?;
            continue;
        }
        if !saved.contains_key(&work.id) {
            save_facts_of(&mut tx, library.kind, &result).await?;
        }
        sqlx::query("UPDATE library_files SET inspection_pending=false,verification_needed=false,
            rescan_needed=false,retry_count=0,last_error=CASE WHEN status='error' THEN coalesce(last_error,$2) ELSE $2 END WHERE id=$1")
            .bind(work.id).bind(result.issue).execute(&mut *tx).await?;
        if work.class == "primary" {
            entries.push((work.id, result.entry));
        }
    }
    if !entries.is_empty() {
        super::numbering::follow(&mut tx, library.id, library.kind, entries).await?;
    }
    tx.commit().await?;
    Ok(())
}

// Per-file probe locks are session scoped and shared with playback. Never
// wait for another connection while holding the library guard. Duplicate
// stamps use a single probe cache and CLI runs keep their exact budget.
async fn spare_sessions(
    pool: Option<&PgPool>,
    work: &[Pending],
) -> Vec<sqlx::pool::PoolConnection<Postgres>> {
    let mut spare = Vec::new();
    let Some(pool) = pool else { return spare };
    let mut stamps = std::collections::HashSet::new();
    if work.iter().any(|file| !stamps.insert(&file.stamp)) {
        return spare;
    }
    for _ in 1..work.len().min(PARALLEL_INSPECTIONS) {
        if pool.num_idle() <= 2
            && pool.size() + SPARE_SESSIONS >= pool.options().get_max_connections()
        {
            break;
        }
        // Bounded, so that a full pool only narrows the work.
        let wait = tokio::time::timeout(Duration::from_millis(200), pool.acquire());
        let Ok(Ok(session)) = wait.await else {
            break;
        };
        spare.push(session);
    }
    spare
}

struct Step {
    processed: bool,
    delay: Option<Duration>,
}

async fn step(
    conn: &mut PgConnection,
    library: &Library,
    root: &Root,
    scope: Scope<'_>,
    stats: &mut Report,
    strict: bool,
    seen: &mut Probes,
) -> Result<Step> {
    let work = candidates(conn, root, scope).await?;
    if work.is_empty() {
        return Ok(Step {
            processed: false,
            delay: None,
        });
    }
    let volume = match scope.worker_pool {
        Some(pool) => volume::open(pool, root, volume::Purpose::Scan).await?,
        None => volume::open(&mut *conn, root, volume::Purpose::Scan).await?,
    };
    let identity = volume
        .identity()
        .await
        .context("library root unavailable")?
        .stable;
    inventory::check_root_identity(conn, root.id, &identity).await?;
    let hints = hints(conn, &work).await?;
    let ids: Vec<_> = work
        .iter()
        .filter(|f| f.probed && f.class != "sidecar")
        .map(|work| work.id)
        .collect();
    let cached = facts::load(conn, &ids).await?;
    let mut spare = spare_sessions(scope.worker_pool, &work).await;
    let width = spare.len() + 1;
    let mut caches = vec![Probes::new(); width];
    std::mem::swap(&mut caches[0], seen);
    let mut results = Vec::with_capacity(work.len());
    let started = Instant::now();
    let mut delay = None;
    // Each session takes the next file as soon as it is free.
    let next = AtomicUsize::new(0);
    let bytes = AtomicUsize::new(0);
    let mut extra: [Report; PARALLEL_INSPECTIONS - 1] = Default::default();
    let sessions = std::iter::once(&mut *conn).chain(spare.iter_mut().map(|s| &mut **s));
    let reports = std::iter::once(&mut *stats).chain(extra.iter_mut());
    let lanes = sessions
        .zip(reports)
        .zip(&mut caches)
        .map(|((session, report), cache)| {
            let (next, bytes, work, volume) = (&next, &bytes, &work, &volume);
            let (hints, cached) = (&hints, &cached);
            async move {
                let mut done = Vec::new();
                loop {
                    let full = bytes.load(Ordering::Relaxed) >= 8 * 1024 * 1024
                        || (!strict && started.elapsed() >= PROCESS_WINDOW);
                    if full && next.load(Ordering::Relaxed) > 0 {
                        break;
                    }
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(candidate) = work.get(index) else {
                        break;
                    };
                    let phase = if candidate.class == "sidecar" {
                        Phase::Reading
                    } else {
                        Phase::Inspecting
                    };
                    let update = Progress::new(Task::LibraryProcess, Some(library.id), phase)
                        .at(&candidate.path);
                    progress::report(&mut *session, update).await;
                    let watch = Watch::new();
                    let volume = &volume.watched(&watch);
                    let outcome = watch
                        .run(process_file(
                            &mut *session,
                            volume,
                            library.kind,
                            candidate,
                            hints,
                            cached.get(&candidate.id).map(|facts| &facts.probe),
                            cache,
                            scope,
                            report,
                        ))
                        .await;
                    if let Some(Ok(Some(result))) = &outcome {
                        let size = result
                            .probe
                            .as_ref()
                            .map_or(0, |value| value.to_string().len());
                        bytes.fetch_add(size, Ordering::Relaxed);
                    }
                    done.push((index, outcome));
                }
                done
            }
        });
    let mut outcomes: Vec<_> = futures_util::future::join_all(lanes)
        .await
        .into_iter()
        .flatten()
        .collect();
    outcomes.sort_by_key(|(index, _)| *index);
    // A share that answers nothing at all is not the file's fault: the job
    // waits, and no file spends a try.
    if outcomes.iter().any(|(_, outcome)| outcome.is_none()) {
        volume::answered(volume.identity()).await??;
    }
    for report in extra {
        stats.inspected += report.inspected;
        stats.reused += report.reused;
        stats.verified += report.verified;
        stats.invalid_media += report.invalid_media;
    }
    {
        for (index, outcome) in outcomes {
            let candidate = &work[index];
            let stalled = outcome.is_none();
            let result = match outcome.unwrap_or_else(|| Err(anyhow::anyhow!("read_stalled"))) {
                Ok(Some(mut result)) => {
                    // A dropped SMB read looks like a corrupt container to
                    // ffprobe. A system-mounted share also looks local. Give
                    // music there one fresh read before hiding a playable song.
                    let retry_read = root.storage == volume::Storage::Smb
                        || (matches!(library.kind, Kind::Music) && candidate.attempts == 0);
                    if !strict
                        && retry_read
                        && candidate.size_bytes >= 16
                        && !candidate.probed
                        && candidate.attempts + 1 < ATTEMPTS
                        && result.probe.as_ref().is_some_and(|p| {
                            matches!(
                                p["error"].as_str(),
                                Some("invalid_media" | "no_media_stream")
                            )
                        })
                    {
                        result.failure = Some("inspection_failed");
                        let wait = Duration::from_secs(5 * 4_u64.pow(candidate.attempts as u32));
                        delay = Some(delay.map_or(wait, |old: Duration| old.max(wait)));
                    }
                    result
                }
                Ok(None) => {
                    stats.busy += 1;
                    if strict {
                        anyhow::bail!("file already processing");
                    }
                    delay = Some(BUSY_DELAY);
                    continue;
                }
                Err(error) => {
                    if volume::unreachable(&error) || error.is::<sqlx::Error>() {
                        return Err(error);
                    }
                    let mut result = Processed::new(candidate);
                    if volume::changed(&error)
                        || error.to_string() == "source_changed"
                        || error
                            .downcast_ref::<volume::Error>()
                            .is_some_and(|e| matches!(e, volume::Error::Outside))
                    {
                        result.failure = Some("source_changed");
                        stats.rescan_required += usize::from(candidate.attempts + 1 >= ATTEMPTS);
                        if !strict && candidate.attempts + 1 < ATTEMPTS {
                            let wait =
                                Duration::from_secs(5 * 4_u64.pow(candidate.attempts as u32));
                            delay = Some(delay.map_or(wait, |old: Duration| old.max(wait)));
                        }
                    } else if strict && !stalled {
                        return Err(error);
                    } else {
                        result.failure = Some(if stalled {
                            "read_stalled"
                        } else {
                            "inspection_failed"
                        });
                        let attempts = candidate.attempts + 1;
                        if attempts < ATTEMPTS {
                            let wait = Duration::from_secs(5 * 4_u64.pow(attempts as u32 - 1));
                            delay = Some(delay.map_or(wait, |old: Duration| old.max(wait)));
                        } else {
                            stats.failed += 1;
                        }
                        tracing::debug!(library_id=%library.id,file_id=%candidate.id,"file processing failed");
                    }
                    result
                }
            };
            // A file that is tried again is still one file.
            stats.selected += usize::from(candidate.attempts == 0);
            results.push(result);
        }
    }
    drop(spare);
    std::mem::swap(&mut caches[0], seen);
    if seen.len() > SHARED_PROBES {
        seen.clear();
    }
    // Outages and root substitutions never spend individual retry budgets.
    ensure!(
        volume.identity().await?.stable == identity,
        "library root changed during processing"
    );
    let inspected = started.elapsed();
    let files = results.len();
    let applying = Instant::now();
    apply(conn, library, results).await?;
    tracing::info!(
        library_id=%library.id,
        files,
        width,
        inspect_ms = inspected.as_millis() as u64,
        apply_ms = applying.elapsed().as_millis() as u64,
        "inspected files"
    );
    Ok(Step {
        processed: true,
        delay,
    })
}

pub(super) async fn drain(
    conn: &mut PgConnection,
    library: &Library,
    probe_limit: Option<usize>,
) -> Result<Report> {
    let roots = Root::for_library(&mut *conn, library.id).await?;
    let mut stats = Report::default();
    let scope = Scope {
        probe_limit,
        ..Scope::default()
    };
    let mut seen = Probes::new();
    for root in &roots {
        while step(conn, library, root, scope, &mut stats, true, &mut seen)
            .await?
            .processed
        {}
    }
    Ok(stats)
}

impl Worker<Process> for Processor {
    type Error = anyhow::Error;

    fn timeout(&self, _: &Job<Process>) -> WorkerTimeout {
        crate::jobs::settings::timeout("library_process")
    }

    async fn work(&self, ctx: WorkContext, job: Job<Process>) -> Result<WorkOutcome> {
        let id = job.args.id;
        let Some(mut conn) = lock(id).try_acquire(self.0.acquire().await?).await?.left() else {
            return Ok(WorkOutcome::Snooze(BUSY_DELAY));
        };
        let Some(library) = library(&mut conn, id).await? else {
            return Ok(WorkOutcome::Cancel);
        };
        let token = ctx.cancellation_token();
        let result = async {
            let roots = Root::for_library(&mut *conn, id).await?;
            let mut stats = Report::default();
            let started = Instant::now();
            // Hard links share one read for as long as the job goes on.
            let mut seen = Probes::new();
            let mut pause;
            loop {
                pause = Pause::default();
                for root in &roots {
                    match step(
                        &mut conn,
                        &library,
                        root,
                        Scope {
                            worker_pool: Some(&self.0),
                            ..Scope::default()
                        },
                        &mut stats,
                        false,
                        &mut seen,
                    )
                    .await
                    {
                        Ok(step) if step.processed => pause.worked(step.delay),
                        Ok(_) => (),
                        Err(error) if volume::unreachable(&error) => {
                            pause.worked(Some(Duration::from_secs(15)));
                        }
                        Err(error) => return Err(error),
                    }
                    if started.elapsed() >= JOB_WINDOW {
                        pause.worked(None);
                        break;
                    }
                }
                // A file that has to be tried later ends the job, so that it waits.
                if !pause.more || pause.asked.is_some() || started.elapsed() >= JOB_WINDOW {
                    break;
                }
            }
            // Only now is it known which of the new files replace a missing one.
            // A scan that runs does this at its own end. Files that are tried
            // again later do not hold it up.
            let read = !pause.more || pause.asked.is_some();
            if read
                && let Some(mut guard) = super::scan_lock(id)
                    .try_acquire(self.0.acquire().await?)
                    .await?
                    .left()
            {
                super::missing::settle(&self.0, &mut guard, id).await?;
                guard.release_now().await?;
            }
            if let Some(delay) = pause.delay() {
                return Ok(WorkOutcome::Snooze(delay));
            }
            ctx.record_output(&stats)?;
            Ok(WorkOutcome::Complete)
        };
        tokio::select! {
            result = crate::background::job(volume::pulse::guarded(result)) => match result {
                Err(error) if volume::unreachable(&error) => {
                    Ok(WorkOutcome::Snooze(Duration::from_secs(60)))
                }
                result => result,
            },
            _ = token.cancelled() => Err(super::interrupted()),
        }
    }
}

/// How long a job that did not finish waits.
#[derive(Default)]
struct Pause {
    /// The shortest wait that a file or a share asked for.
    asked: Option<Duration>,
    /// Some path may have more to do.
    more: bool,
}

impl Pause {
    fn worked(&mut self, asked: Option<Duration>) {
        self.more = true;
        if let Some(asked) = asked {
            self.asked = Some(self.asked.map_or(asked, |old| old.min(asked)));
        }
    }

    /// A wait that was asked for is kept: that another path has more to do must
    /// not bring the failed file back at once.
    fn delay(&self) -> Option<Duration> {
        self.asked
            .or(self.more.then_some(Duration::from_millis(10)))
    }
}

fn validate_limit(limit: u32) -> Result<()> {
    ensure!(
        (1..=MAX_LIMIT).contains(&limit),
        "probe limit must be between 1 and {MAX_LIMIT}"
    );
    Ok(())
}

pub(super) async fn run(pool: &PgPool, library_id: Uuid, limit: u32) -> Result<Report> {
    validate_limit(limit)?;
    let mut conn = lock(library_id)
        .try_acquire(pool.acquire().await?)
        .await?
        .left()
        .context("library already processing")?;
    let library = library(&mut conn, library_id)
        .await?
        .context("unknown library")?;
    ensure!(
        library.kind != Kind::Books,
        "deferred media probes require an audio or video library"
    );
    let roots = Root::for_library(&mut *conn, library_id).await?;
    let mut tx = conn.begin().await?;
    super::lock_live(&mut tx, library_id).await?;
    // Limit each root's ordered index scan before combining roots in path order.
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "WITH picked AS (
            SELECT f.id FROM library_paths p CROSS JOIN LATERAL (
                SELECT id,path FROM library_files WHERE library_path_id=p.id
                  AND class='primary' AND status<>'missing' AND probed_at IS NULL AND NOT rescan_needed
                ORDER BY path LIMIT $2
            ) f WHERE p.library_id=$1 ORDER BY p.id,f.path LIMIT $2
         ) UPDATE library_files f SET inspection_pending=true,retry_count=0,last_error=NULL
         FROM picked WHERE f.id=picked.id RETURNING f.id",
    ).bind(library_id).bind(i64::from(limit)).fetch_all(&mut *tx).await?;
    if !ids.is_empty() {
        schedule(pool, &mut tx, library_id).await?;
    }
    tx.commit().await?;
    let mut stats = Report::default();
    let scope = Scope {
        files: Some(&ids),
        ..Scope::default()
    };
    let mut seen = Probes::new();
    for root in &roots {
        while step(
            &mut conn, &library, root, scope, &mut stats, true, &mut seen,
        )
        .await?
        .processed
        {}
    }
    stats.more_pending = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM library_files f
         JOIN library_paths p ON p.id=f.library_path_id WHERE p.library_id=$1 AND f.class='primary'
           AND f.status<>'missing' AND f.probed_at IS NULL AND NOT f.rescan_needed)",
    )
    .bind(library_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(stats)
}

impl Worker<ProbeFiles> for Prober {
    type Error = anyhow::Error;

    fn timeout(&self, _: &Job<ProbeFiles>) -> WorkerTimeout {
        crate::jobs::settings::timeout("library_probe")
    }

    async fn work(&self, ctx: WorkContext, job: Job<ProbeFiles>) -> Result<WorkOutcome> {
        let report = tokio::select! {
            report = crate::background::job(crate::library::volume::pulse::guarded(run(&self.0, job.args.library_id, job.args.limit))) => match report {
                Err(error) if volume::unreachable(&error) => {
                    return Ok(WorkOutcome::Snooze(Duration::from_secs(60)));
                }
                report => report?,
            },
            _ = ctx.cancellation_token().cancelled() => return Err(super::interrupted()),
        };
        ctx.record_output(&report)?;
        Ok(WorkOutcome::Complete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_with_more_to_do_does_not_cut_a_retry_wait_short() {
        let wait = Duration::from_secs(20);
        let mut pause = Pause::default();
        assert_eq!(pause.delay(), None);
        pause.worked(None);
        assert_eq!(pause.delay(), Some(Duration::from_millis(10)));
        for asked in [Some(wait), None] {
            pause.worked(asked);
        }
        assert_eq!(pause.delay(), Some(wait));
        pause.worked(Some(Duration::from_secs(15)));
        assert_eq!(pause.delay(), Some(Duration::from_secs(15)));
    }
}
