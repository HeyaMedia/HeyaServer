use super::{
    Mix, Profile, ProviderTiming, analyze, inference,
    models::{CLAP_VERSION, VERSION},
    projection,
};
use crate::{
    keys::{Key, Scope},
    library::{inventory::Source, volume::Purpose},
};
use anyhow::{Context, Result, ensure};
use riverqueue::{
    Client, InsertOpts, Job, JobArgs, WorkContext, WorkOutcome, Worker, WorkerTimeout,
    jiff::Timestamp,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use std::{
    collections::BTreeMap,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(super) const SCHEDULED_KEY: &str = "sonic_scheduled";
/// Twice the most songs at once, so that none waits for the next search.
const WINDOW: i64 = 2 * crate::jobs::settings::MOST_SONIC_TRACKS as i64;
/// In the queue of the libraries the dispatcher has 1, songs that a person
/// requested have 2 and the others 3. With the same priority as the songs, the
/// dispatcher would find the next ones only after the last one has ended.
const FILE_PRIORITY: i16 = 3;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
enum Target {
    Dispatch {
        retry: bool,
    },
    File {
        file_id: Uuid,
        stamp: String,
    },
    /// As `File`, for a song that somebody plays or is about to play.
    Now {
        file_id: Uuid,
        stamp: String,
    },
    /// Loudness alone, which a song that starts needs.
    Loudness {
        file_id: Uuid,
        stamp: String,
    },
    /// The audible part, tempo, key and the shape. No model.
    Levels {
        file_id: Uuid,
        stamp: String,
    },
    Models,
}

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "sonic_analysis")]
pub struct Analyze {
    id: Uuid,
    version: String,
    target: Target,
}

impl Analyze {
    pub(super) fn now(id: Uuid, file_id: Uuid, stamp: String) -> Self {
        Self {
            id,
            version: VERSION.into(),
            target: Target::Now { file_id, stamp },
        }
    }

    pub(super) fn loudness(id: Uuid, file_id: Uuid, stamp: String) -> Self {
        Self {
            id,
            version: VERSION.into(),
            target: Target::Loudness { file_id, stamp },
        }
    }

    pub(super) fn levels(id: Uuid, file_id: Uuid, stamp: String) -> Self {
        Self {
            id,
            version: VERSION.into(),
            target: Target::Levels { file_id, stamp },
        }
    }
}

pub struct Analyzer(pub PgPool);

async fn lock_library(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<bool> {
    let found: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM libraries WHERE id = $1 AND kind = 'music' AND removed_at IS NULL FOR SHARE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(found.is_some())
}

pub(super) async fn lock_dispatch(tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('heya.sonic.dispatch'))")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Record each library request in River and give it a first batch immediately.
/// The dispatch job remains durable while the per-file window drains.
pub async fn request(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    scheduled: Option<bool>,
    retry: bool,
) -> Result<i64> {
    ensure!(lock_library(tx, id).await?, "expected active music library");
    if let Some(enabled) = scheduled {
        let key = Key::lookup(Scope::Library, SCHEDULED_KEY)?;
        let raw = if enabled { "true" } else { "false" };
        key.parse(raw)?;
        sqlx::query(
            "INSERT INTO libraries_config (library_id, key, value) VALUES ($1, $2, $3)
             ON CONFLICT (library_id, library_path_id, key)
             DO UPDATE SET value = excluded.value, updated_at = now()",
        )
        .bind(id)
        .bind(key.name())
        .bind(raw)
        .execute(&mut **tx)
        .await?;
    }
    let queued = enroll(pool, tx, id, retry).await?;
    crate::scheduler::window::request_analysis(&mut **tx, id).await?;
    Ok(queued)
}

async fn enroll(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    retry: bool,
) -> Result<i64> {
    lock_dispatch(tx).await?;
    // A running dispatcher may have drained its batch and be about to complete.
    // Register a new request unless a dispatcher will still take the lock.
    let active: Option<(i64, bool)> = sqlx::query_as(
        "SELECT id, args#>>'{target,retry}' = 'true' FROM river_job
         WHERE queue = 'sonic' AND kind = 'sonic_analysis' AND args->>'id' = $1
           AND args->>'version' = $2 AND args#>>'{target,scope}' = 'dispatch'
           AND state IN ('available', 'scheduled', 'retryable', 'pending') AND NOT $3::boolean
         ORDER BY id DESC LIMIT 1",
    )
    .bind(id.to_string())
    .bind(VERSION)
    .bind(retry)
    .fetch_optional(&mut **tx)
    .await?;
    let (dispatch_id, retry) = if let Some(active) = active {
        active
    } else {
        let client = Client::builder(pool.clone()).build()?;
        let job = client
            .insert(Analyze {
                id,
                version: VERSION.into(),
                target: Target::Dispatch { retry },
            })
            .opts(
                InsertOpts::default()
                    .with_queue("sonic")
                    .with_priority(1)
                    .with_max_attempts(3),
            )
            .tx(&mut *tx)
            .await?;
        (job.id(), retry)
    };
    let (queued, _) = fill(pool, tx, id, retry.then_some(dispatch_id), false).await?;
    Ok(queued)
}

/// Queue the next songs of a library, up to the window. With `folders`, take
/// the other open songs in their folders along and go over the window for them:
/// a disk reads neighbours much faster than songs from all over the library.
async fn fill(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    retry_before: Option<i64>,
    folders: bool,
) -> Result<(i64, bool)> {
    // Where the last search in whole folders ended. Their songs have IDs from
    // all over the library, so the jobs do not tell it.
    static NEXT: Mutex<BTreeMap<Uuid, Uuid>> = Mutex::new(BTreeMap::new());
    let reached = || NEXT.lock().unwrap_or_else(PoisonError::into_inner);
    let (busy, last): (i64, Option<String>) = sqlx::query_as(
        "SELECT count(*), max((args#>>'{target,file_id}') COLLATE \"C\")
             FILTER (WHERE args->>'id'=$1 AND args->>'version'=$2)
         FROM river_job WHERE queue='sonic' AND kind='sonic_analysis'
           AND args#>>'{target,scope}'='file'
           AND state IN ('available','scheduled','running','retryable','pending')",
    )
    .bind(id.to_string())
    .bind(VERSION)
    .fetch_one(&mut **tx)
    .await?;
    if busy >= WINDOW {
        return Ok((0, true));
    }
    let known = wanted(tx, id).await?;
    if !known.is_empty() {
        let count = known.len() as i64;
        insert(pool, tx, id, known).await?;
        return Ok((count, true));
    }
    let room = WINDOW - busy;
    // Take a page of songs first and read only their jobs. In one step, the
    // planner may read the jobs of every open song before it sorts them.
    const PAGE: i64 = WINDOW + 1;
    const CANDIDATES: &str = concat!(
        "WITH eligible AS NOT MATERIALIZED (", eligible_files!("$5"), "),
         page AS MATERIALIZED (
             SELECT f.file_id,f.content_stamp,p.file_id IS NULL AS unanalyzed FROM eligible f
             LEFT JOIN sonic_analysis p ON p.file_id=f.file_id AND p.model_version=$2 AND p.file_id >= $5
                 AND p.clap_version = $6 AND p.clap_embedding IS NOT NULL
             WHERE f.library_id=$1
               AND (p.file_id IS NULL OR ($3::bigint IS NOT NULL AND (p.loudness_lufs IS NULL OR p.true_peak_dbtp IS NULL)))
             ORDER BY f.file_id LIMIT $4
         )
         SELECT f.file_id,f.content_stamp,
             j.id IS NULL OR (f.unanalyzed AND j.state='completed')
             OR coalesce(j.id < $3 AND j.state IN ('completed','cancelled','discarded'),false)
         FROM page f
         LEFT JOIN LATERAL (
             SELECT id,state FROM river_job WHERE queue='sonic' AND kind='sonic_analysis'
               AND args->>'id'=$1::uuid::text AND args->>'version'=$2
               AND args#>>'{target,scope}'='file'
               AND args @> jsonb_build_object('target',jsonb_build_object('file_id',f.file_id))
               AND args#>>'{target,stamp}'=f.content_stamp
             ORDER BY id DESC LIMIT 1
         ) j ON true
         ORDER BY f.file_id"
    );
    // Active jobs are only a seek hint. Wrap before declaring the library
    // drained so new files, replacements and older retry candidates are seen.
    let mut lower = if folders {
        reached().get(&id).copied()
    } else {
        last.and_then(|key| Uuid::parse_str(&key).ok())
    }
    .unwrap_or_default();
    let mut from_start = lower.is_nil();
    let mut files = Vec::new();
    while files.len() as i64 <= room {
        let page = sqlx::query_as::<_, (Uuid, String, bool)>(CANDIDATES)
            .bind(id)
            .bind(VERSION)
            .bind(retry_before)
            .bind(PAGE)
            .bind(lower)
            .bind(CLAP_VERSION)
            .fetch_all(&mut **tx)
            .await?;
        let next = page
            .last()
            .filter(|_| page.len() as i64 == PAGE)
            .map(|(file_id, ..)| Uuid::from_u128(file_id.as_u128().saturating_add(1)));
        files.extend(
            page.into_iter()
                .filter(|(.., free)| *free)
                .map(|(file_id, stamp, _)| (file_id, stamp)),
        );
        match next {
            Some(next) => lower = next,
            None if from_start => break,
            None if files.len() as i64 > room => break,
            None => {
                from_start = true;
                lower = Uuid::nil();
                files.clear();
            }
        }
    }
    let count = files.len() as i64;
    files.truncate(room as usize);
    if folders && !files.is_empty() {
        let seeds: Vec<Uuid> = files.iter().map(|(file, _)| *file).collect();
        let found = neighbours(tx, id, &seeds).await?;
        if let Some((.., seed)) = found.last() {
            reached().insert(id, seeds[*seed as usize - 1]);
            let count = found.len() as i64;
            let files = found.into_iter().map(|(file, stamp, _)| (file, stamp));
            insert(pool, tx, id, files.collect()).await?;
            return Ok((count, true));
        }
    }
    insert(pool, tx, id, files).await?;
    Ok((count.min(room), count > room))
}

async fn insert(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    files: Vec<(Uuid, String)>,
) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let client = Client::builder(pool.clone()).build()?;
    for (file_id, stamp) in files {
        client
            .insert(Analyze {
                id,
                version: VERSION.into(),
                target: Target::File { file_id, stamp },
            })
            .opts(
                InsertOpts::default()
                    .with_queue("sonic")
                    .with_priority(FILE_PRIORITY)
                    .with_max_attempts(3),
            )
            .tx(&mut *tx)
            .await?;
    }
    Ok(())
}

/// The given songs and the open ones beside them, folder by folder, each with
/// the position of the first given song in its folder. It ends with a whole
/// folder, unless one alone is huge.
async fn neighbours(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    seeds: &[Uuid],
) -> Result<Vec<(Uuid, String, i64)>> {
    const ENOUGH: i64 = 192;
    const MOST: i64 = 512;
    const NEAR: &str = concat!(
        "WITH folders AS MATERIALIZED (
             SELECT b.library_path_id,regexp_replace(b.path,'/[^/]*$','') AS folder,min(s.n) AS n
             FROM unnest($4::uuid[]) WITH ORDINALITY s(id,n) JOIN library_files b ON b.id=s.id
             GROUP BY 1,2
         ), near AS MATERIALIZED (
             SELECT b.id,b.path,d.n FROM folders d
             JOIN library_files b ON b.library_path_id=d.library_path_id
               AND regexp_replace(b.path,'/[^/]*$','')=d.folder
               AND b.class='primary' AND b.status='ok'
         ), open AS (
             SELECT f.file_id,f.content_stamp,w.n,
                 row_number() OVER (ORDER BY w.n,w.path) AS place,
                 row_number() OVER (PARTITION BY w.n ORDER BY w.path) AS track
             FROM near w CROSS JOIN LATERAL (SELECT * FROM (",
        eligible_files!(),
        // Song by song: a join reads every song of the server for a few.
        ") f WHERE f.file_id=w.id OFFSET 0) f
             WHERE f.library_id=$1 AND (w.id=ANY($4) OR NOT EXISTS (
                 SELECT FROM sonic_analysis p WHERE p.file_id=w.id AND p.model_version=$2
                   AND p.clap_version=$3 AND p.clap_embedding IS NOT NULL
             ) AND NOT EXISTS (
                 SELECT FROM river_job WHERE queue='sonic' AND kind='sonic_analysis'
                   AND args->>'id'=$1::uuid::text AND args->>'version'=$2
                   AND args#>>'{target,scope}'='file'
                   AND args @> jsonb_build_object('target',jsonb_build_object('file_id',w.id))
                   AND args#>>'{target,stamp}'=f.content_stamp
             ))
         )
         SELECT file_id,content_stamp,n FROM open WHERE place-track<$5 ORDER BY place LIMIT $6"
    );
    Ok(sqlx::query_as(NEAR)
        .bind(id)
        .bind(VERSION)
        .bind(CLAP_VERSION)
        .bind(seeds)
        .bind(ENOUGH)
        .bind(MOST)
        .fetch_all(&mut **tx)
        .await?)
}

/// Songs that somebody played or loves, the latest first: mixes and similar
/// songs begin with them, long before a large library is through. The search
/// takes a second or two there, so it gives many at once, and after it found
/// none it rests. A song that had a job already is left to the walk through the
/// library, or one that never gets a result would keep all others waiting.
async fn wanted(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<Vec<(Uuid, String)>> {
    const MOST: i64 = 512;
    const REST: Duration = Duration::from_secs(600);
    static NONE: Mutex<BTreeMap<Uuid, Instant>> = Mutex::new(BTreeMap::new());
    let none = || NONE.lock().unwrap_or_else(PoisonError::into_inner);
    if none().get(&id).is_some_and(|at| at.elapsed() < REST) {
        return Ok(Vec::new());
    }
    const WANTED: &str = concat!(
        "WITH wanted AS MATERIALIZED (
             SELECT m.file_id,max(w.at) AS at FROM (
                 SELECT entity_id,last_played_at AS at FROM entity_progress WHERE play_count>0
                 UNION ALL
                 SELECT i.entity_id,uuid_extract_timestamp(i.id) FROM lists l
                 JOIN list_items i ON i.list_id=l.id WHERE l.type='loved'
             ) w JOIN entity_files m ON m.entity_id=w.entity_id GROUP BY 1
         ), open AS MATERIALIZED (
             SELECT w.* FROM wanted w WHERE NOT EXISTS (
                 SELECT FROM sonic_analysis p WHERE p.file_id=w.file_id AND p.model_version=$2
                   AND p.clap_version=$3 AND p.clap_embedding IS NOT NULL)
         ), eligible AS NOT MATERIALIZED (",
        eligible_files!(),
        "), page AS MATERIALIZED (
             SELECT f.file_id,f.content_stamp,w.at FROM open w
             JOIN eligible f ON f.file_id=w.file_id WHERE f.library_id=$1
             ORDER BY w.at DESC NULLS LAST,f.file_id LIMIT $4
         )
         SELECT f.file_id,f.content_stamp FROM page f
         WHERE NOT EXISTS (
             SELECT FROM river_job WHERE queue='sonic' AND kind='sonic_analysis'
               AND args->>'id'=$1::uuid::text AND args->>'version'=$2
               AND args#>>'{target,scope}'='file'
               AND args @> jsonb_build_object('target',jsonb_build_object('file_id',f.file_id))
               AND args#>>'{target,stamp}'=f.content_stamp
         )
         ORDER BY f.at DESC NULLS LAST,f.file_id"
    );
    let files: Vec<(Uuid, String)> = sqlx::query_as(WANTED)
        .bind(id)
        .bind(VERSION)
        .bind(CLAP_VERSION)
        .bind(MOST)
        .fetch_all(&mut **tx)
        .await?;
    if files.is_empty() {
        none().insert(id, Instant::now());
    }
    Ok(files)
}

pub async fn scheduled(pool: &PgPool, requested: bool) -> Result<i64> {
    let key = Key::lookup(Scope::Library, SCHEDULED_KEY)?;
    let libraries: Vec<Uuid> = sqlx::query_scalar(
        "SELECT l.id FROM libraries l JOIN libraries_config c ON c.library_id = l.id
         WHERE l.kind = 'music' AND l.removed_at IS NULL
           AND c.library_path_id IS NULL AND c.key = $1 AND c.value = 'true' ORDER BY l.id",
    )
    .bind(key.name())
    .fetch_all(pool)
    .await?;
    let mut enrolled = 0;
    for id in libraries {
        let mut tx = pool.begin().await?;
        if lock_library(&mut tx, id).await? {
            enroll(pool, &mut tx, id, false).await?;
            if requested {
                crate::scheduler::window::request_analysis(&mut *tx, id).await?;
            }
            enrolled += 1;
        }
        tx.commit().await?;
    }
    Ok(enrolled)
}

async fn dispatch(pool: &PgPool, job: &Job<Analyze>, retry: bool) -> Result<WorkOutcome> {
    let mut tx = pool.begin().await?;
    if !lock_library(&mut tx, job.args.id).await? {
        return Ok(WorkOutcome::Complete);
    }
    lock_dispatch(&mut tx).await?;
    let (_, more) = fill(pool, &mut tx, job.args.id, retry.then_some(job.id()), true).await?;
    // The tracks of a requested analysis do not wait for a window either.
    if crate::scheduler::window::requested(&mut *tx, job.id()).await? {
        crate::scheduler::window::request_analysis(&mut *tx, job.args.id).await?;
    }
    tx.commit().await?;
    Ok(if more {
        // Several songs a second must not empty the window before it returns.
        WorkOutcome::Snooze(Duration::from_secs(2))
    } else {
        WorkOutcome::Complete
    })
}

/// Queue one download of the missing models, or name the one already queued.
pub async fn request_models(pool: &PgPool, tx: &mut Transaction<'_, Postgres>) -> Result<i64> {
    lock_dispatch(tx).await?;
    let active: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM river_job WHERE kind='sonic_analysis' AND args#>>'{target,scope}'='models'
           AND state IN ('available','running','scheduled','retryable','pending')
         ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(id) = active {
        return Ok(id);
    }
    let client = Client::builder(pool.clone()).build()?;
    // The general queue starts the download ahead of waiting tracks.
    let job = client
        .insert(Analyze {
            id: Uuid::nil(),
            version: VERSION.into(),
            target: Target::Models,
        })
        .opts(InsertOpts::default().with_max_attempts(3))
        .tx(&mut *tx)
        .await?;
    Ok(job.id())
}

pub async fn maintain(pool: &PgPool) -> Result<()> {
    // So that the first look at the page of Music analysis does not wait.
    tokio::time::sleep(Duration::from_secs(20)).await;
    if let Err(error) = super::tallies(pool).await {
        tracing::warn!(%error, "could not count the analyzed songs");
    }
    let mut timer = tokio::time::interval(Duration::from_secs(10));
    loop {
        timer.tick().await;
        inference::unload();
        crate::faces::unload();
    }
}

#[derive(Deserialize)]
struct Measurements {
    analyzed_ms: i64,
    active_start_ms: i64,
    active_end_ms: i64,
    mono_lufs: Option<f32>,
    mono_true_peak: f32,
    waveform: Vec<f32>,
    bpm: Option<f32>,
    key: Option<String>,
    mix: Option<Mix>,
    inference: Predictions,
}

#[derive(Deserialize)]
struct Predictions {
    provider: String,
    timings: BTreeMap<String, ProviderTiming>,
    styles: Vec<Style>,
    tags: BTreeMap<String, f32>,
}

#[derive(Deserialize)]
struct Style {
    name: String,
    score: f32,
}

async fn store(
    tx: &mut Transaction<'_, Postgres>,
    file_id: Uuid,
    profile: Profile,
    elapsed_ms: i64,
) -> Result<()> {
    let data: Measurements = serde_json::from_value(profile.details)?;
    let (tags, tag_scores): (Vec<_>, Vec<_>) = data.inference.tags.into_iter().unzip();
    let (styles, style_scores): (Vec<_>, Vec<_>) = data
        .inference
        .styles
        .into_iter()
        .map(|style| (style.name, style.score))
        .unzip();
    let mut verified = Vec::new();
    let mut micros = Vec::new();
    let mut cosine = Vec::new();
    let mut errors = Vec::new();
    let mut providers = Vec::new();
    for (provider, timing) in data.inference.timings {
        providers.push(provider);
        verified.push(timing.verified);
        micros.push(timing.us.and_then(|us| i64::try_from(us).ok()));
        cosine.push(timing.cosine);
        errors.push(timing.error);
    }
    let bands = projection::bands(&profile.vector);
    sqlx::query(
        "INSERT INTO sonic_analysis (
             file_id, model_version, fingerprint, tempo_bpm, musical_key, loudness_lufs,
             waveform_summary, embedding, tags, tag_scores, styles, style_scores,
             analyzed_ms, active_start_ms, active_end_ms, mono_lufs, mono_true_peak,
             true_peak_dbtp, elapsed_ms, provider_name, timing_providers, timing_verified,
             timing_us, timing_cosine, timing_errors, projection_bands, clap_embedding,
             clap_version
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                   $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27, $28)
         ON CONFLICT (file_id) DO UPDATE SET
             model_version = excluded.model_version,
             fingerprint = coalesce(nullif(excluded.fingerprint, ''::bytea), sonic_analysis.fingerprint),
             tempo_bpm = excluded.tempo_bpm, musical_key = excluded.musical_key,
             loudness_lufs = coalesce(excluded.loudness_lufs, sonic_analysis.loudness_lufs),
             waveform_summary = excluded.waveform_summary, embedding = excluded.embedding,
             tags = excluded.tags, tag_scores = excluded.tag_scores, styles = excluded.styles,
             style_scores = excluded.style_scores, analyzed_at = excluded.analyzed_at,
             analyzed_ms = excluded.analyzed_ms, active_start_ms = excluded.active_start_ms,
             active_end_ms = excluded.active_end_ms, mono_lufs = excluded.mono_lufs,
             mono_true_peak = excluded.mono_true_peak,
             true_peak_dbtp = coalesce(excluded.true_peak_dbtp, sonic_analysis.true_peak_dbtp),
             elapsed_ms = excluded.elapsed_ms, provider_name = excluded.provider_name,
             timing_providers = excluded.timing_providers, timing_verified = excluded.timing_verified,
             timing_us = excluded.timing_us, timing_cosine = excluded.timing_cosine,
             timing_errors = excluded.timing_errors, projection_bands = excluded.projection_bands,
             clap_embedding = excluded.clap_embedding,
             clap_version = excluded.clap_version",
    )
    .bind(file_id)
    .bind(VERSION)
    .bind(profile.fingerprint)
    .bind(data.bpm)
    .bind(data.key)
    .bind(data.mix.map(|mix| mix.integrated_lufs as f32))
    .bind(data.waveform)
    .bind(profile.vector)
    .bind(tags)
    .bind(tag_scores)
    .bind(styles)
    .bind(style_scores)
    .bind(data.analyzed_ms)
    .bind(data.active_start_ms)
    .bind(data.active_end_ms)
    .bind(data.mono_lufs)
    .bind(data.mono_true_peak)
    .bind(data.mix.map(|mix| mix.true_peak_dbtp as f32))
    .bind(elapsed_ms)
    .bind(data.inference.provider)
    .bind(providers)
    .bind(verified)
    .bind(micros)
    .bind(cosine)
    .bind(errors)
    .bind(bands)
    .bind(profile.clap)
    .bind(CLAP_VERSION)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn loudness(pool: &PgPool, file_id: Uuid, stamp: &str) -> Result<WorkOutcome> {
    super::basics::prepare(pool, file_id, stamp, super::basics::Task::Loudness).await?;
    let done: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM sonic_analysis WHERE file_id=$1 AND analyzed_ms IS NOT NULL)",
    )
    .bind(file_id)
    .fetch_one(pool)
    .await?;
    crate::http::notify_measured(pool, file_id, done).await?;
    Ok(WorkOutcome::Complete)
}

/// The audible part, tempo, key and the shape, which one short decode gives.
async fn levels(
    pool: &PgPool,
    library_id: Uuid,
    file_id: Uuid,
    stamp: &str,
    priority: i16,
    at: Timestamp,
) -> Result<WorkOutcome> {
    let source = {
        let mut conn = pool.acquire().await?;
        let known: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM sonic_analysis WHERE file_id=$1 AND analyzed_ms IS NOT NULL)",
        )
        .bind(file_id)
        .fetch_one(&mut *conn)
        .await?;
        if known || !eligible(&mut conn, library_id, file_id, stamp).await? {
            None
        } else {
            Source::load(&mut conn, file_id).await?
        }
    };
    if let Some(source) = source.filter(|source| source.stamp == stamp) {
        let file = source
            .checked(pool, Purpose::Playback)
            .await
            .context("source_unavailable")?;
        let found = super::levels(&file).await?;
        let data: Levels = serde_json::from_value(found)?;
        let mut tx = pool.begin().await?;
        let current: Option<String> =
            sqlx::query_scalar("SELECT content_stamp FROM library_files WHERE id = $1 FOR UPDATE")
                .bind(file_id)
                .fetch_optional(&mut *tx)
                .await?;
        if current.as_deref() == Some(stamp) {
            // A row without a model keeps the version of the measurements, so
            // that the whole analysis still finds the file.
            sqlx::query(
                "INSERT INTO sonic_analysis AS s (file_id, model_version, tempo_bpm, musical_key,
                     waveform_summary, analyzed_ms, active_start_ms, active_end_ms, mono_lufs,
                     mono_true_peak)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT (file_id) DO UPDATE SET
                     tempo_bpm=excluded.tempo_bpm, musical_key=excluded.musical_key,
                     waveform_summary=excluded.waveform_summary, analyzed_ms=excluded.analyzed_ms,
                     active_start_ms=excluded.active_start_ms, active_end_ms=excluded.active_end_ms,
                     mono_lufs=excluded.mono_lufs, mono_true_peak=excluded.mono_true_peak
                 WHERE s.analyzed_ms IS NULL",
            )
            .bind(file_id)
            .bind(super::basics::VERSION)
            .bind(data.bpm)
            .bind(data.key)
            .bind(data.waveform)
            .bind(data.analyzed_ms)
            .bind(data.active_start_ms)
            .bind(data.active_end_ms)
            .bind(data.mono_lufs)
            .bind(data.mono_true_peak)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
    }
    crate::http::notify_measured(pool, file_id, true).await?;
    let next = super::now::Wanted {
        file_id,
        stamp: stamp.to_owned(),
        // The priority of a levels job says whether the song plays.
        playing: priority <= 3,
        tagged: false,
    };
    super::now::follow(pool, next, at).await?;
    Ok(WorkOutcome::Complete)
}

/// A song somebody waits for does not wait for a model download.
async fn now(pool: &PgPool, library_id: Uuid, file_id: Uuid, stamp: &str) -> Result<WorkOutcome> {
    if super::inventory()
        .await?
        .iter()
        .any(|model| !model.installed)
    {
        let mut tx = pool.begin().await?;
        request_models(pool, &mut tx).await?;
        tx.commit().await?;
        return Ok(WorkOutcome::Complete);
    }
    process(pool, library_id, file_id, stamp).await
}

#[derive(Deserialize)]
struct Levels {
    analyzed_ms: i64,
    active_start_ms: i64,
    active_end_ms: i64,
    mono_lufs: Option<f32>,
    mono_true_peak: f32,
    waveform: Vec<f32>,
    bpm: Option<f32>,
    key: Option<String>,
}

/// For the jobs of a song that somebody plays. An unmounted local folder gives
/// "not found", which would spend the attempts of every song asked for.
async fn folder_is_away(pool: &PgPool, target: &Target) -> bool {
    let (Target::Now { file_id, .. }
    | Target::Loudness { file_id, .. }
    | Target::Levels { file_id, .. }) = target
    else {
        return false;
    };
    let folder: sqlx::Result<Option<String>> = sqlx::query_scalar(
        "SELECT p.path FROM library_files f JOIN library_paths p ON p.id = f.library_path_id
         JOIN libraries_config c ON c.library_id = p.library_id AND c.library_path_id = p.id
             AND c.key = 'share_type'
         WHERE f.id = $1 AND c.value IN ('file', 'local')",
    )
    .bind(file_id)
    .fetch_optional(pool)
    .await;
    match folder {
        Ok(Some(folder)) => matches!(tokio::fs::try_exists(folder).await, Ok(false)),
        _ => false,
    }
}

async fn eligible(
    conn: &mut PgConnection,
    library_id: Uuid,
    file_id: Uuid,
    stamp: &str,
) -> Result<bool> {
    Ok(sqlx::query_scalar(concat!(
        "SELECT EXISTS (SELECT FROM (",
        eligible_files!(),
        ") f
                        WHERE f.file_id = $1 AND f.library_id = $2 AND f.content_stamp = $3)",
    ))
    .bind(file_id)
    .bind(library_id)
    .bind(stamp)
    .fetch_one(conn)
    .await?)
}

/// Two songs are read at a time, whole, one after the other. Two keep more songs
/// busy than the computer analyzes, and the disks stay free for playback.
static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
const READ_LIMIT: Duration = Duration::from_secs(60);

async fn process(
    pool: &PgPool,
    library_id: Uuid,
    file_id: Uuid,
    stamp: &str,
) -> Result<WorkOutcome> {
    let started = Instant::now();
    let (source, existing, metered, known) = {
        let mut conn = pool.acquire().await?;
        if !eligible(&mut conn, library_id, file_id, stamp).await? {
            return Ok(WorkOutcome::Complete);
        }
        let existing = sqlx::query_as::<_, (i64, bool, bool)>(
            "SELECT coalesce(analyzed_ms, 0),
                    clap_embedding IS NULL OR clap_version IS DISTINCT FROM $3,
                    loudness_lufs IS NULL OR true_peak_dbtp IS NULL
             FROM sonic_analysis WHERE file_id=$1 AND model_version=$2",
        )
        .bind(file_id)
        .bind(VERSION)
        .bind(CLAP_VERSION)
        .fetch_optional(&mut *conn)
        .await?;
        let metered: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM sonic_analysis WHERE file_id=$1
                AND loudness_blocks IS NOT NULL AND loudness_lufs IS NOT NULL)",
        )
        .bind(file_id)
        .fetch_one(&mut *conn)
        .await?;
        let known = sqlx::query_as::<_, (Value, bool)>(
            "SELECT jsonb_build_object('analyzed_ms', analyzed_ms,
                    'active_start_ms', active_start_ms, 'active_end_ms', active_end_ms,
                    'mono_lufs', mono_lufs, 'mono_true_peak', mono_true_peak,
                    'waveform', waveform_summary, 'bpm', tempo_bpm, 'key', musical_key),
                coalesce(octet_length(fingerprint) > 0, false)
             FROM sonic_analysis WHERE file_id=$1 AND model_version=$2
               AND analyzed_ms IS NOT NULL AND active_start_ms IS NOT NULL
               AND active_end_ms IS NOT NULL AND mono_true_peak IS NOT NULL
               AND cardinality(waveform_summary) > 0",
        )
        .bind(file_id)
        .bind(super::basics::VERSION)
        .fetch_optional(&mut *conn)
        .await?;
        (
            Source::load(&mut conn, file_id).await?,
            existing,
            metered,
            known,
        )
    };
    let Some(source) = source.filter(|source| source.stamp == stamp) else {
        return Ok(WorkOutcome::Complete);
    };
    let (duration, size): (Option<i64>, i64) =
        sqlx::query_as("SELECT duration_ms,size_bytes FROM library_files WHERE id=$1")
            .bind(file_id)
            .fetch_optional(pool)
            .await?
            .unwrap_or_default();
    let waits = crate::background::is_low();
    let (_room, whole) = super::room::enter(duration, size.max(0) as u64, waits).await;
    let file = source
        .checked(pool, Purpose::Playback)
        .await
        .context("source_unavailable")?;
    let input = file.input().await?;
    if waits && whole {
        let started = Instant::now();
        {
            let _reader = READERS.acquire().await?;
            let _turn = crate::background::turn(READ_LIMIT).await;
            input.hold().await.context("source_unavailable")?;
        }
        tracing::info!(
            read_ms = started.elapsed().as_millis() as u64,
            "analysis parts"
        );
    }
    // A legacy profile already has Discogs, fingerprint and timing data.
    // Only decode the missing features. Do not refresh its analysis timestamp.
    let (mut profile, mut clap, mut mix) = (None, None, None);
    if let Some((duration, missing_clap, missing_mix)) = existing {
        if missing_clap {
            let dir = if inference::audio_loaded() {
                super::models::directory()?
            } else {
                super::models::prepare_clap()
                    .await
                    .context("model_setup_failed")?
            };
            clap = Some(super::semantic::audio(&file, &input, duration as u64, dir).await?);
        }
        if missing_mix {
            mix = super::mix::measure(&input, None, None, None).await;
            input.whole()?;
        }
    } else {
        profile = Some(analyze(&file, &input, duration, metered, known).await?);
    }
    let current = source
        .checked(pool, Purpose::Playback)
        .await
        .context("source_unavailable")?;
    ensure!(current.target() == file.target(), "source_unavailable");

    let mut tx = pool.begin().await?;
    if !lock_library(&mut tx, library_id).await? {
        return Ok(WorkOutcome::Complete);
    }
    let current_stamp: Option<String> =
        sqlx::query_scalar("SELECT content_stamp FROM library_files WHERE id = $1 FOR UPDATE")
            .bind(file_id)
            .fetch_optional(&mut *tx)
            .await?;
    if current_stamp.as_deref() != Some(stamp) {
        return Ok(WorkOutcome::Complete);
    }
    // The scanner invalidates analysis under the same row lock when it changes the stamp.
    if eligible(&mut tx, library_id, file_id, stamp).await? {
        if let Some(mut profile) = profile {
            mix = profile.meter.take();
            store(
                &mut tx,
                file_id,
                profile,
                started.elapsed().as_millis() as i64,
            )
            .await?;
        }
        if let Some(vector) = clap {
            sqlx::query(
                "UPDATE sonic_analysis SET clap_embedding=$3, clap_version=$4
                WHERE file_id=$1 AND model_version=$2",
            )
            .bind(file_id)
            .bind(VERSION)
            .bind(vector)
            .bind(CLAP_VERSION)
            .execute(&mut *tx)
            .await?;
        }
        if let Some(mix) = mix {
            super::basics::Measurement {
                meter: Some(mix),
                fingerprint: None,
            }
            .save(&mut tx, file_id)
            .await?;
        }
    }
    tx.commit().await?;
    if let Err(error) = super::ends::behind(pool, file_id, &source, &file, &input).await {
        tracing::debug!(%file_id, error=%format!("{error:#}"), "could not read the ends of a song");
    }
    Ok(WorkOutcome::Complete)
}

/// What a step of a waited-for song took: the time in the queue, the time of
/// the step and the size of the file that it reads.
async fn log_step(pool: &PgPool, job: &Job<Analyze>, started: Instant, done: bool) {
    let (step, file_id) = match &job.args.target {
        Target::Loudness { file_id, .. } => ("loudness", file_id),
        Target::Levels { file_id, .. } => ("levels", file_id),
        Target::Now { file_id, .. } => ("models", file_id),
        _ => return,
    };
    let ran_ms = started.elapsed().as_millis() as i64;
    let waited_ms = job.row.attempted_at.map_or(0, |at| {
        at.as_millisecond() - job.row.created_at.as_millisecond()
    });
    let bytes: i64 = sqlx::query_scalar("SELECT size_bytes FROM library_files WHERE id=$1")
        .bind(file_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    tracing::info!(%file_id, step, done, waited_ms, ran_ms, file_mb = bytes / 1_000_000,
        "analysis step");
}

/// Snoozes of a minute each before a read that fails counts as an attempt: a day.
const PATIENT: i64 = 24 * 60;

/// An address of a share or of a stream can hold a name and a password.
fn without_addresses(text: &str) -> String {
    text.split_whitespace()
        .map(|word| {
            if word.contains("://") || word.contains('@') {
                "<address>"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
#[test]
fn a_job_error_holds_no_address() {
    let found = without_addresses("read smb://ann:secret@nas/music/a.flac: \n ann@nas refused");
    assert_eq!(found, "read <address> <address> refused");
}

impl Worker<Analyze> for Analyzer {
    type Error = anyhow::Error;

    fn timeout(&self, job: &Job<Analyze>) -> WorkerTimeout {
        match job.args.target {
            // The largest model is 500 MB.
            Target::Models => WorkerTimeout::After(Duration::from_secs(1800)),
            _ => crate::jobs::settings::timeout("sonic_analysis"),
        }
    }

    async fn work(&self, ctx: WorkContext, job: Job<Analyze>) -> Result<WorkOutcome> {
        if job.args.version != VERSION {
            return Ok(WorkOutcome::Cancel);
        }
        let run = async {
            match &job.args.target {
                Target::Dispatch { retry } => dispatch(&self.0, &job, *retry).await,
                Target::File { file_id, stamp } => {
                    process(&self.0, job.args.id, *file_id, stamp).await
                }
                Target::Now { file_id, stamp } => now(&self.0, job.args.id, *file_id, stamp).await,
                Target::Loudness { file_id, stamp } => loudness(&self.0, *file_id, stamp).await,
                Target::Levels { file_id, stamp } => {
                    let (priority, at) = (job.row.priority, job.row.scheduled_at);
                    levels(&self.0, job.args.id, *file_id, stamp, priority, at).await
                }
                Target::Models => super::models::prepare()
                    .await
                    .map(|_| WorkOutcome::Complete)
                    .context("model_setup_failed"),
            }
        };
        // The song that plays has priority 1 for its loudness and 3 for the
        // other steps. Loudness with 3 is of a song further down a list. The
        // songs of a library are in a queue of their own, and nobody waits for
        // them, whichever priority they have.
        let playing = match job.args.target {
            Target::Loudness { .. } => job.row.priority == 1,
            Target::Now { .. } | Target::Levels { .. } => matches!(job.row.priority, 1 | 3),
            _ => false,
        };
        let file = match job.args.target {
            Target::File { file_id, .. }
            | Target::Now { file_id, .. }
            | Target::Loudness { file_id, .. }
            | Target::Levels { file_id, .. } => Some(file_id),
            _ => None,
        };
        let run = async {
            let result = run.await;
            // Loudness explains its own failures.
            let (
                Err(error),
                Target::File { file_id, stamp }
                | Target::Now { file_id, stamp }
                | Target::Levels { file_id, stamp },
            ) = (&result, &job.args.target)
            else {
                return result;
            };
            use super::unmeasured::{ANALYSIS, explains};
            if explains(&self.0, *file_id, stamp, ANALYSIS, error).await? {
                return Ok(WorkOutcome::Complete);
            }
            result
        };
        let run = super::FILE.scope(
            file,
            crate::background::when(!playing, crate::library::volume::pulse::guarded(run)),
        );
        let started = Instant::now();
        let result = tokio::select! {
            _ = ctx.cancellation_token().cancelled() => {
                // A server that stops must not end the analysis of a library, nor
                // the job of a song somebody waits for. A cancel by an
                // administrator still ends the job.
                return Ok(WorkOutcome::Snooze(Duration::from_secs(1)));
            }
            result = run => result,
        };
        log_step(&self.0, &job, started, result.is_ok()).await;
        match result {
            Ok(outcome) => Ok(outcome),
            // Storage that went away is no failed attempt. A file whose read
            // still fails after a day, while its folder answers, fails as any
            // other: a bad place on a disk would otherwise be read for ever.
            Err(err)
                if crate::library::volume::unreachable(&err)
                    && (job.row.metadata.get::<i64>("snoozes").ok().flatten() < Some(PATIENT)
                        || folder_is_away(&self.0, &job.args.target).await) =>
            {
                Ok(WorkOutcome::Snooze(Duration::from_secs(60)))
            }
            Err(_) if folder_is_away(&self.0, &job.args.target).await => {
                Ok(WorkOutcome::Snooze(Duration::from_secs(60)))
            }
            Err(err) => {
                let code = match err.to_string().as_str() {
                    "source_unavailable" => "source_unavailable",
                    "audio decode failed" | "need at least half a second of audio" => {
                        "decode_failed"
                    }
                    "model_setup_failed" => "model_setup_failed",
                    _ if matches!(job.args.target, Target::Models) => "model_setup_failed",
                    _ => "analysis_failed",
                };
                if code == "analysis_failed" {
                    // The cause goes with the job, where an administrator reads it.
                    anyhow::bail!("{code}: {}", without_addresses(&format!("{err:#}")))
                }
                anyhow::bail!("{code}")
            }
        }
    }
}
