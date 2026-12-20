//! Durable processing of committed file observations.
use std::{
    collections::HashMap,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use riverqueue::{
    Client, InsertOpts, Job, JobArgs, JobState, UniqueOpts, WorkContext, WorkOutcome, Worker,
    WorkerTimeout,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{
    Connection, PgConnection, PgPool, Postgres, Transaction, postgres::PgAdvisoryLock, types::Json,
};
use uuid::Uuid;

use super::{Kind, Library, inventory::Source, parse, probe, sidecar, smb};

pub(crate) const DEFAULT_LIMIT: u32 = 250;
pub(crate) const MAX_LIMIT: u32 = 1000;
const BATCH: i64 = 64;
const ATTEMPTS: i16 = 4;
const BUSY_DELAY: Duration = Duration::from_secs(2);
const PROCESS_WINDOW: Duration = Duration::from_secs(8);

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

// A limited local scan can parse names without consuming probes that an
// earlier asynchronous scan had already scheduled.
#[derive(Clone, Copy, Default)]
struct Scope<'a> {
    probe_generation: Option<i64>,
    files: Option<&'a [Uuid]>,
}

#[derive(sqlx::FromRow)]
struct Pending {
    id: Uuid,
    generation: i64,
    size_bytes: i64,
    sidecar: bool,
    plex: bool,
    parse_entry: bool,
    probe: bool,
    suspended_probe: bool,
    probe_required: bool,
    force_probe: bool,
    verify: bool,
    attempts: i16,
    cached: Option<Value>,
    #[sqlx(flatten)]
    source: Source,
}

#[derive(Serialize)]
struct Processed<'a> {
    id: Uuid,
    generation: i64,
    stamp: &'a str,
    probe: Option<Value>,
    entry: Option<parse::Entry>,
    issue: Option<&'static str>,
    hints: Option<sidecar::Hints>,
    sidecar: bool,
    parsed: bool,
    parked: bool,
    suspended_probe: bool,
    error: Option<&'static str>,
    delay: Option<i32>,
    attempts: i16,
}

impl<'a> Processed<'a> {
    fn new(work: &'a Pending) -> Self {
        Self {
            id: work.id,
            generation: work.generation,
            stamp: &work.source.stamp,
            probe: None,
            entry: None,
            issue: None,
            hints: None,
            sidecar: work.sidecar,
            parsed: work.parse_entry,
            parked: work.probe_required && !work.probe,
            suspended_probe: work.suspended_probe,
            error: None,
            delay: None,
            attempts: work.attempts,
        }
    }

    fn fail(&mut self, work: &Pending, error: &'static str) {
        self.error = Some(error);
        match error {
            "source_changed" => self.delay = None,
            "probe_busy" => self.delay = Some(BUSY_DELAY.as_secs() as i32),
            _ => {
                self.attempts = work.attempts + 1;
                self.delay =
                    (self.attempts < ATTEMPTS).then(|| 5 * 4_i32.pow(self.attempts as u32 - 1));
            }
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

pub(super) async fn release_probes(
    conn: &mut PgConnection,
    library: Uuid,
    limit: Option<usize>,
    generation: i64,
    take_existing: bool,
) -> Result<usize> {
    if limit == Some(0) {
        return Ok(0);
    }
    let mut remaining = limit.unwrap_or(usize::MAX);
    let mut previous = 0;
    let mut after: Option<String> = None;
    while remaining > 0 {
        let size = remaining.min(512) as i64;
        let (processed, resumed, last): (i64, i64, Option<String>) = sqlx::query_as(
            "WITH candidates AS (
                 SELECT w.file_id,w.generation,w.path,f.class FROM library_file_work w
                 JOIN library_file f ON f.id=w.file_id
                 WHERE w.library_id=$1 AND w.probe_required AND (NOT w.probe OR $4) AND w.error_code IS NULL
                   AND w.path>coalesce($5,'') ORDER BY w.path LIMIT $2
             ), touched AS (
                 UPDATE library_file_work w SET probe=true,parse_entry=c.class='primary',due=now(),generation=$3
                 FROM candidates c WHERE w.file_id=c.file_id RETURNING c.generation,c.path
             )
             SELECT count(*),count(*) FILTER(WHERE generation<>$3),max(path) FROM touched",
        ).bind(library).bind(size).bind(generation).bind(take_existing && limit.is_some())
            .bind(&after).fetch_one(&mut *conn).await?;
        previous += resumed as usize;
        if processed < size {
            break;
        }
        remaining -= processed as usize;
        after = last;
    }
    Ok(previous)
}

pub(super) async fn schedule(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<()> {
    let work: bool = sqlx::query_scalar(
        "SELECT NOT indexed OR scan_catalog_dirty OR EXISTS(
             SELECT FROM library_file_work WHERE library_id=$1 AND due IS NOT NULL)
         FROM library WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await?;
    if work {
        Client::builder(pool.clone())
            .build()?
            .insert(Process { id })
            .opts(options())
            .tx(tx)
            .await?;
    }
    Ok(())
}

// Recover cancelled jobs, jobs lost during process exit, and a scan commit
// that lands after a running job's last empty query but before it completes.
pub(crate) async fn maintain(pool: &PgPool) -> Result<()> {
    let mut timer = tokio::time::interval(Duration::from_secs(15));
    loop {
        timer.tick().await;
        if let Err(error) = recover(pool).await {
            tracing::warn!(%error, "could not dispatch deferred sources");
        }
    }
}

async fn recover(pool: &PgPool) -> Result<()> {
    let mut tx = pool.begin().await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT l.id FROM library l
         WHERE (l.scan_catalog_dirty OR EXISTS(SELECT FROM library_file_work w
               WHERE w.library_id=l.id AND w.due IS NOT NULL))
           AND NOT EXISTS(SELECT FROM river_job j WHERE j.kind='library_process' AND j.args->>'id'=l.id::text
               AND j.state IN ('available','scheduled','running','retryable','pending'))
         ORDER BY l.id LIMIT 16 FOR UPDATE SKIP LOCKED",
    ).fetch_all(&mut *tx).await?;
    for id in ids {
        schedule(pool, &mut tx, id).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn library(conn: &mut PgConnection, id: Uuid) -> Result<Option<Library>> {
    Ok(
        sqlx::query_as("SELECT id,name,kind,root_path,link_root,smb_url FROM library WHERE id=$1")
            .bind(id)
            .fetch_optional(conn)
            .await?,
    )
}

async fn candidates(
    conn: &mut PgConnection,
    library: &Library,
    phase: bool,
    scope: Scope<'_>,
) -> Result<Vec<Pending>> {
    Ok(sqlx::query_as(
        "SELECT f.id,w.generation,f.size_bytes,w.sidecar,f.class='plexmatch' AS plex,
                w.parse_entry,(w.probe AND ($5::bigint IS NULL OR w.generation=$5)) probe,
                (w.probe AND $5 IS NOT NULL AND w.generation<>$5) suspended_probe,
                w.probe_required,w.force_probe,w.verify,w.attempts,
                CASE WHEN f.probe @> '{\"inspector\":2}' THEN f.probe END cached,
                l.root_path,l.link_root,f.path,f.stamp
         FROM library_file_work w JOIN library_file f ON f.id=w.file_id JOIN library l ON l.id=w.library_id
         WHERE w.library_id=$1 AND w.due<=clock_timestamp() AND w.sidecar=$2
           AND ($3::uuid[] IS NULL OR w.file_id=ANY($3)) AND NOT f.retired AND f.missing_since IS NULL
           AND ($5 IS NULL OR w.sidecar OR w.parse_entry OR w.generation=$5)
         ORDER BY w.due,w.path LIMIT $4",
    ).bind(library.id).bind(phase).bind(scope.files).bind(BATCH).bind(scope.probe_generation).fetch_all(conn).await?)
}

async fn hints(conn: &mut PgConnection, files: &[Pending], id: Uuid) -> Result<parse::Sidecars> {
    let ids = files
        .iter()
        .filter(|w| w.parse_entry)
        .map(|w| w.id)
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    Ok(sqlx::query_as::<_, (String, Json<sidecar::Hints>)>(
        "WITH names AS (
             SELECT DISTINCT c->>'path' AS path FROM library_file m,
                 LATERAL jsonb_array_elements(m.companions) c
             WHERE m.id=ANY($1) AND (lower(c->>'path') LIKE '%.nfo' OR lower(c->>'path') LIKE '%.plexmatch')
         )
         SELECT lower(n.path),f.sidecar FROM names n JOIN library_file f ON f.path=n.path
         WHERE f.library_id=$2 AND f.class IN ('nfo','plexmatch') AND NOT f.retired
                 AND f.missing_since IS NULL AND f.sidecar IS NOT NULL
         ORDER BY n.path, f.path"
    ).bind(ids).bind(id).fetch_all(conn).await?
        .into_iter().map(|(path, Json(hints))| (path, hints)).collect())
}

async fn process_file(
    conn: &mut PgConnection,
    work: &Pending,
    kind: Kind,
    hints: &parse::Sidecars,
    cache: &mut HashMap<String, Value>,
    result: &mut Processed<'_>,
    stats: &mut Report,
) -> Result<()> {
    if work.sidecar {
        let Some(path) = work.source.checked_probe().await? else {
            result.fail(work, "source_changed");
            return Ok(());
        };
        let plex = work.plex;
        let target = path.clone();
        let hints = tokio::task::spawn_blocking(move || sidecar::read(&target, plex)).await??;
        if work.source.checked_probe().await?.as_ref() != Some(&path) {
            result.fail(work, "source_changed");
        } else {
            result.issue = hints.is_none().then_some("invalid_sidecar");
            result.hints = hints;
        }
        return Ok(());
    }

    let mut cached = work.cached.as_ref();
    if work.probe {
        let file_lock = PgAdvisoryLock::new(format!("heya:probe:{}", work.id));
        let Some(mut file_guard) = file_lock.try_acquire(conn).await?.left() else {
            result.fail(work, "probe_busy");
            return Ok(());
        };
        let conn = file_guard.as_mut();
        let Some(path) = work.source.checked_probe().await? else {
            result.fail(work, "source_changed");
            return Ok(());
        };
        let refresh_generation = work.force_probe.then_some(work.generation);
        let cached_probe = if let Some(value) = cache
            .get(&work.source.stamp)
            .or(work.cached.as_ref())
            .filter(|value| {
                refresh_generation.is_none_or(|generation| value["_scan_generation"] == generation)
            }) {
            Some(value.clone())
        } else {
            sqlx::query_scalar(
                "SELECT f.probe FROM library_file f JOIN library l ON l.id=f.library_id
                 WHERE f.stamp=$1 AND NOT f.retired AND f.missing_since IS NULL
                   AND f.class IN ('primary','extra') AND (l.kind='books')=$2
                   AND f.probe @> '{\"inspector\":2}'
                   AND ($3::bigint IS NULL OR f.probe @> jsonb_build_object('_scan_generation',$3))
                 LIMIT 1",
            )
            .bind(&work.source.stamp)
            .bind(kind == Kind::Books)
            .bind(refresh_generation)
            .fetch_optional(&mut *conn)
            .await?
        };
        let (mut value, inspected) = if let Some(value) = cached_probe {
            (value, false)
        } else {
            let value = if kind == Kind::Books {
                super::books::read(&path, work.size_bytes).await
            } else {
                probe::read_path(&path, work.size_bytes.try_into()?).await
            }
            .with_context(|| format!("probe {}", work.source.path))?;
            (value, true)
        };
        let verify = work.verify
            && kind != Kind::Books
            && value.get("error").is_none()
            && value.get("sample_decoded").is_none();
        if verify {
            let ok = probe::verify(&path).await?;
            value["sample_decoded"] = Value::Bool(ok);
            if !ok {
                value["error"] = Value::from("sample_decode_failed");
            }
        }
        if work.source.checked_probe().await?.as_ref() != Some(&path) {
            result.fail(work, "source_changed");
            return Ok(());
        }
        value["inspector"] = json!(2);
        // Share an explicit reprobe with aliases in later batches.
        if let Some(generation) = refresh_generation {
            value["_scan_generation"] = json!(generation);
        }
        stats.inspected += usize::from(inspected);
        stats.reused += usize::from(!inspected);
        stats.verified += usize::from(verify);
        stats.invalid_media += usize::from(value.get("error").is_some());
        // Bound memory to the current batch, including aliased files.
        cache.insert(work.source.stamp.clone(), value.clone());
        result.probe = Some(value);
        cached = result.probe.as_ref();
    }
    if work.parse_entry {
        (result.entry, result.issue) = parse::identify(kind, &work.source.path, hints, cached);
    }
    Ok(())
}

async fn check_processing_root(conn: &mut PgConnection, library: &Library) -> Result<()> {
    let Some(url) = &library.smb_url else {
        let root = Path::new(&library.root_path);
        ensure!(tokio::fs::canonicalize(root).await.ok().as_deref() == Some(root),
            "library root is offline");
        return Ok(());
    };
    if sqlx::query_scalar::<_, bool>("SELECT to_regclass('library_smb_proof') IS NOT NULL")
        .fetch_one(&mut *conn).await?
        && let Some(expected) = sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT identity_hash FROM library_smb_proof WHERE library_id=$1",
        ).bind(library.id).fetch_optional(&mut *conn).await?
    {
        return super::inventory::processing_identity(library, expected).await;
    }
    smb::probe_mount(url, &library.root_path).await?;
    Ok(())
}

async fn step(
    conn: &mut PgConnection,
    library: &Library,
    scope: Scope<'_>,
    stats: &mut Report,
    strict: bool,
) -> Result<bool> {
    let sidecar_due = if scope.files.is_none() {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM library_file_work WHERE library_id=$1 AND sidecar AND due IS NOT NULL)"
        ).bind(library.id).fetch_one(&mut *conn).await?
    } else {
        false
    };
    let work = candidates(conn, library, sidecar_due, scope).await?;
    if work.is_empty() {
        return Ok(false);
    }
    // A disconnected mount is a library outage. Do not spend file retry budgets.
    check_processing_root(conn, library).await?;
    let hints = hints(conn, &work, library.id).await?;
    let mut cache = HashMap::new();
    let mut results = Vec::with_capacity(work.len());
    let mut bytes = 0;
    let started = Instant::now();
    for candidate in &work {
        let mut result = Processed::new(candidate);
        let processing = tokio::time::timeout(
            Duration::from_secs(45),
            process_file(
                conn,
                candidate,
                library.kind,
                &hints,
                &mut cache,
                &mut result,
                stats,
            ),
        )
        .await
        .context("file processing timed out")
        .and_then(|result| result);
        if let Err(error) = processing {
            if strict || error.is::<sqlx::Error>() {
                return Err(error);
            }
            tracing::debug!(library_id=%library.id, file_id=%candidate.id, "file processing failed");
            result.fail(candidate, "inspection_failed");
        }
        stats.rescan_required += usize::from(result.error == Some("source_changed"));
        stats.busy += usize::from(result.error == Some("probe_busy"));
        stats.failed += usize::from(result.error.is_some() && result.delay.is_none());
        stats.selected += 1;
        bytes += result
            .probe
            .as_ref()
            .map_or(0, |value| value.to_string().len());
        results.push(result);
        if bytes >= 8 * 1024 * 1024 {
            apply(conn, library, &mut results).await?;
            results.clear();
            cache.clear();
            bytes = 0;
        }
        if !strict && started.elapsed() >= PROCESS_WINDOW {
            break;
        }
    }
    apply(conn, library, &mut results).await?;
    Ok(true)
}

async fn apply(
    conn: &mut PgConnection,
    library: &Library,
    results: &mut Vec<Processed<'_>>,
) -> Result<()> {
    if results.is_empty() {
        return Ok(());
    }
    check_processing_root(conn, library).await?;
    let mut tx = conn.begin().await?;
    // Serialize writes with inventory, config changes and relocation. Never
    // hold this lock while reading media or invoking an inspector.
    let Some((root, links)): Option<(String, Option<String>)> =
        sqlx::query_as("SELECT root_path,link_root FROM library WHERE id=$1 FOR UPDATE")
            .bind(library.id)
            .fetch_optional(&mut *tx)
            .await?
    else {
        return Ok(());
    };
    if root != library.root_path || links != library.link_root {
        return Ok(());
    }
    let ids: Vec<_> = results.iter().map(|r| r.id).collect();
    let current: HashMap<_, _> = sqlx::query_as::<_, (Uuid, i64, String)>(
        "SELECT w.file_id,w.generation,f.stamp FROM library_file_work w JOIN library_file f ON f.id=w.file_id
         WHERE w.file_id=ANY($1) AND NOT f.retired AND f.missing_since IS NULL"
    ).bind(ids).fetch_all(&mut *tx).await?.into_iter().map(|(id, generation, stamp)| (id, (generation, stamp))).collect();
    results.retain(|r| {
        current
            .get(&r.id)
            .is_some_and(|(generation, stamp)| *generation == r.generation && stamp == r.stamp)
    });
    if results.is_empty() {
        return Ok(());
    }
    let changed: i64 = sqlx::query_scalar(
        "WITH result AS MATERIALIZED (
             SELECT * FROM jsonb_to_recordset($1) AS x(id uuid, probe jsonb, entry jsonb,
                 issue text, hints jsonb, sidecar bool, parsed bool, parked bool, suspended_probe bool,
                 error text, delay integer, attempts smallint)
         ), file_updates AS (
             SELECT f.id,
                 CASE
                    WHEN x.error IS NULL THEN coalesce(x.probe,f.probe)
                    WHEN x.error='source_changed' AND f.probe @> '{\"pending\":true}'
                        THEN f.probe || '{\"rescan_required\":true}'::jsonb
                    ELSE f.probe
                 END probe,
                 CASE WHEN x.sidecar AND x.error IS NULL THEN x.hints ELSE f.sidecar END sidecar,
                 coalesce(x.error,x.issue) issue
             FROM result x JOIN library_file f ON f.id=x.id
             WHERE x.error IS NULL OR x.delay IS NULL
         ), saved AS (
             UPDATE library_file f SET probe=u.probe,sidecar=u.sidecar,issue=u.issue FROM file_updates u
             WHERE f.id=u.id AND (f.probe,f.sidecar,f.issue) IS DISTINCT FROM (u.probe,u.sidecar,u.issue)
         ), removed AS (
             DELETE FROM library_entry e USING result x
             WHERE e.file_id=x.id AND x.parsed AND x.entry IS NULL AND x.error IS NULL
             RETURNING e.file_id
         ), updated AS (
             INSERT INTO library_entry AS old (file_id,title,year,creator,album,artist,disc,track,part,
                 season,episodes,absolute,episode_title,ids)
             SELECT id,e.* FROM result x
             CROSS JOIN LATERAL jsonb_to_record(x.entry) AS e(title text,year integer,creator text,
                 album text,artist text,disc integer,track integer,part integer,season integer,
                 episodes integer[],absolute integer,episode_title text,ids jsonb)
             WHERE x.entry IS NOT NULL AND x.error IS NULL
             ON CONFLICT(file_id) DO UPDATE SET title=excluded.title,year=excluded.year,
                 creator=excluded.creator,album=excluded.album,artist=excluded.artist,disc=excluded.disc,
                 track=excluded.track,part=excluded.part,season=excluded.season,episodes=excluded.episodes,
                 absolute=excluded.absolute,episode_title=excluded.episode_title,ids=excluded.ids
             WHERE old IS DISTINCT FROM excluded
             RETURNING file_id
         ), finished AS (
             DELETE FROM library_file_work w USING result x
             WHERE w.file_id=x.id AND NOT x.parked AND x.error IS NULL
         ), retained AS (
             UPDATE library_file_work w SET
                 parse_entry=w.parse_entry AND x.error IS NOT NULL,
                 due=CASE WHEN x.suspended_probe AND x.error IS NULL THEN w.due
                          ELSE clock_timestamp()+make_interval(secs=>x.delay) END,
                 attempts=x.attempts,error_code=x.error
             FROM result x WHERE w.file_id=x.id AND (x.parked OR x.error IS NOT NULL)
         )
         SELECT (SELECT count(*) FROM removed)+(SELECT count(*) FROM updated)"
    ).bind(Json(&*results)).fetch_one(&mut *tx).await?;
    if changed > 0 {
        sqlx::query("UPDATE library SET scan_catalog_dirty=true,scan_catalog_changes=scan_catalog_changes+$2 WHERE id=$1")
            .bind(library.id).bind(changed).execute(&mut *tx).await?;
    }

    // Sonic uses the existing bounded stamp queue and policy. Probes that
    // only complete playback facts also need an opportunity to feed it.
    if library.kind == Kind::Music && results.iter().any(|r| r.probe.is_some()) {
        sqlx::query(
            "UPDATE library SET sonic_pending=true WHERE id=$1 AND sonic AND NOT sonic_pending",
        )
        .bind(library.id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn finish(
    conn: &mut PgConnection,
    library: &Library,
    stats: &Report,
    scope: Scope<'_>,
    partial: bool,
) -> Result<()> {
    check_processing_root(conn, library).await?;
    let mut tx = conn.begin().await?;
    let Some((dirty, indexed, checkpoint)): Option<(bool, bool, bool)> = sqlx::query_as(
        "SELECT scan_catalog_dirty,indexed,scan_catalog_changes>=scan_catalog_window FROM library WHERE id=$1 AND root_path=$2 FOR UPDATE"
    ).bind(library.id).bind(&library.root_path).fetch_optional(&mut *tx).await? else { return Ok(()) };
    // Inventory can land between the last batch and this transaction.
    let ready: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM library_file_work WHERE library_id=$1 AND due <= clock_timestamp()
            AND ($2::bigint IS NULL OR sidecar OR parse_entry OR generation=$2))",
    ).bind(library.id).bind(scope.probe_generation).fetch_one(&mut *tx).await?;
    // Pending workers leave the previous entry intact. Publish processed batches
    // while other files wait, with a growing threshold to bound full rebuilds.
    if ready && (!partial || (indexed && !checkpoint)) {
        return Ok(());
    }
    if !indexed && !dirty && ready {
        return Ok(());
    }
    super::catalog::publish(&mut tx, library, dirty || !indexed).await?;
    if dirty || !indexed || stats.selected != 0 {
        sqlx::query(
            "UPDATE library SET scan_catalog_dirty=false,scan_catalog_changes=0,
                sonic_pending=sonic_pending OR (sonic AND kind='music' AND $3),
                scan_catalog_window=CASE WHEN $2 AND NOT $4 THEN 128
                    WHEN $2 THEN least(scan_catalog_window*2, 1000000000) ELSE 128 END,
                last_report=last_report || jsonb_build_object(
                'processing_pending',w.pending,'processing_failed',w.failed,
                'identified',f.identified,'needs_review',f.needs_review,'invalid_media',f.invalid_media,
                'invalid_sidecars',f.invalid_sidecars,'pending_probes',f.pending_probes)
             FROM (SELECT count(*) FILTER(WHERE due IS NOT NULL) pending,
                    count(*) FILTER(WHERE due IS NULL AND error_code IS NOT NULL) failed
                   FROM library_file_work WHERE library_id=$1) w,
                  (SELECT count(e.file_id) identified,
                     count(*) FILTER(WHERE f.class='primary' AND e.file_id IS NULL AND f.issue IS NOT NULL) needs_review,
                     count(*) FILTER(WHERE f.probe ? 'error') invalid_media,
                     count(*) FILTER(WHERE f.issue='invalid_sidecar') invalid_sidecars,
                     count(*) FILTER(WHERE f.probe @> '{\"pending\":true}') pending_probes
                   FROM library_file f LEFT JOIN library_entry e ON e.file_id=f.id
                   WHERE f.library_id=$1 AND NOT f.retired AND f.missing_since IS NULL) f
             WHERE id=$1"
        ).bind(library.id).bind(ready).bind(dirty || !indexed).bind(indexed).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn next_delay(
    conn: &mut PgConnection,
    id: Uuid,
    scope: Scope<'_>,
) -> Result<Option<Duration>> {
    // When any sidecar retries, wait before making its dependents visible.
    let seconds: Option<f64> = sqlx::query_scalar(
        "SELECT extract(epoch FROM coalesce(
            (SELECT due FROM library_file_work WHERE library_id=$1 AND sidecar AND due IS NOT NULL
             ORDER BY due LIMIT 1),
            (SELECT due FROM library_file_work WHERE library_id=$1 AND NOT sidecar AND due IS NOT NULL
               AND ($2::bigint IS NULL OR parse_entry OR generation=$2)
             ORDER BY due LIMIT 1)
         )-clock_timestamp())::float8"
    ).bind(id).bind(scope.probe_generation).fetch_one(conn).await?;
    Ok(seconds.map(|seconds| Duration::from_secs_f64(seconds.clamp(0.0, 3600.0))))
}

pub(super) async fn drain(
    conn: &mut PgConnection,
    library: &Library,
    generation: Option<i64>,
) -> Result<Report> {
    let scope = Scope {
        probe_generation: generation,
        files: None,
    };
    let mut stats = Report::default();
    loop {
        while step(conn, library, scope, &mut stats, true).await? {}
        match next_delay(conn, library.id, scope).await? {
            Some(wait) => tokio::time::sleep(wait.max(Duration::from_millis(50))).await,
            None => break,
        }
    }
    finish(conn, library, &stats, scope, false).await?;
    Ok(stats)
}

impl Worker<Process> for Processor {
    type Error = anyhow::Error;

    fn timeout(&self, _: &Job<Process>) -> WorkerTimeout {
        WorkerTimeout::After(Duration::from_secs(120))
    }

    async fn work(&self, ctx: WorkContext, job: Job<Process>) -> Result<WorkOutcome> {
        let id = job.args.id;
        let locker = lock(id);
        let Some(mut conn) = locker.try_acquire(self.0.acquire().await?).await?.left() else {
            return Ok(WorkOutcome::Snooze(BUSY_DELAY));
        };
        let Some(library) = library(&mut conn, id).await? else {
            return Ok(WorkOutcome::Cancel);
        };
        let token = ctx.cancellation_token();
        let result = async {
            let started = Instant::now();
            let scope = Scope::default();
            let mut stats = Report::default();
            while started.elapsed() < PROCESS_WINDOW
                && stats.selected < 512
                && step(&mut conn, &library, scope, &mut stats, false).await?
            {}
            let delay = next_delay(&mut conn, id, scope).await?;
            finish(&mut conn, &library, &stats, scope, delay.is_some()).await?;
            if let Some(delay) = delay {
                return Ok(WorkOutcome::Snooze(delay.max(Duration::from_millis(10))));
            }
            ctx.record_output(&stats)?;
            Ok(WorkOutcome::Complete)
        };
        tokio::select! {
            result = result => result,
            _ = token.cancelled() => Ok(WorkOutcome::Cancel),
        }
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
    let locker = lock(library_id);
    let mut conn = locker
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
    check_processing_root(&mut conn, &library).await?;
    let mut tx = conn.begin().await?;
    sqlx::query("SELECT id FROM library WHERE id=$1 FOR UPDATE")
        .bind(library_id)
        .fetch_one(&mut *tx)
        .await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO library_file_work AS old
             (file_id,library_id,generation,path,sidecar,parse_entry,probe_required,probe,force_probe,verify,due)
         SELECT id,library_id,0,path,false,class='primary',true,true,false,false,now()
         FROM library_file WHERE library_id=$1 AND class='primary' AND NOT retired AND missing_since IS NULL
           AND probe @> '{\"pending\":true}' AND NOT probe @> '{\"rescan_required\":true}'
         ORDER BY path LIMIT $2
         ON CONFLICT(file_id) DO UPDATE SET probe=true,parse_entry=true,due=now(),attempts=0,error_code=NULL
         RETURNING file_id"
    ).bind(library_id).bind(i64::from(limit)).fetch_all(&mut *tx).await?;
    if !ids.is_empty() {
        schedule(pool, &mut tx, library_id).await?;
    }
    tx.commit().await?;
    let mut stats = Report::default();
    let scope = Scope {
        files: Some(&ids),
        probe_generation: None,
    };
    while step(&mut conn, &library, scope, &mut stats, true).await? {}
    finish(&mut conn, &library, &stats, scope, false).await?;
    stats.more_pending = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM library_file WHERE library_id=$1 AND class='primary'
               AND NOT retired AND missing_since IS NULL AND probe @> '{\"pending\":true}'
               AND NOT probe @> '{\"rescan_required\":true}')",
    )
    .bind(library_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(stats)
}

impl Worker<ProbeFiles> for Prober {
    type Error = anyhow::Error;

    fn timeout(&self, _: &Job<ProbeFiles>) -> WorkerTimeout {
        WorkerTimeout::After(Duration::from_secs(6 * 3600))
    }

    async fn work(&self, ctx: WorkContext, job: Job<ProbeFiles>) -> Result<WorkOutcome> {
        let report = tokio::select! {
            report = run(&self.0, job.args.library_id, job.args.limit) => report?,
            _ = ctx.cancellation_token().cancelled() => return Ok(WorkOutcome::Cancel),
        };
        ctx.record_output(&report)?;
        Ok(WorkOutcome::Complete)
    }
}
