pub(crate) mod album;
pub(crate) mod basics;
pub(crate) mod beats;
mod dsp;
pub(crate) mod edges;
pub(crate) mod ends;
pub(crate) mod index;
mod inference;
pub(crate) use inference::small;
mod mix;
pub(crate) use mix::Mix;
mod models;
pub(crate) mod now;
pub(crate) mod projection;
pub(crate) mod room;
mod semantic;
pub(crate) mod text;
pub(crate) mod unmeasured;
pub(crate) mod video_search;

// Apply a dispatch boundary to every ordered input. Otherwise a merge join
// can read the entire processed prefix on one side before returning a file.
// Foreign keys keep a file, its folder and its songs in one library. Comparing
// them again here would make the planner give up its fast joins.
macro_rules! eligible_files {
    ($($lower:literal)?) => {
        concat!(
            "SELECT f.id AS file_id, f.content_stamp, f.library_id, f.duration_ms
             FROM library_files f JOIN libraries l ON l.id = f.library_id
             WHERE l.kind = 'music' AND l.removed_at IS NULL
               AND f.class = 'primary' AND f.status = 'ok'
               AND NOT f.inspection_pending AND NOT f.rescan_needed AND NOT f.verification_needed
               AND NOT EXISTS (SELECT FROM unmeasured_songs u WHERE u.file_id = f.id
                   AND u.stamp = f.content_stamp
                   AND (u.result = 'unreadable' OR 'analysis' = ANY(u.parts)))",
            $(" AND f.id >= ", $lower,)?
            " AND f.id IN (SELECT a.file_id FROM file_streams a WHERE a.kind = 'audio'",
            $(" AND a.file_id >= ", $lower,)?
            ") AND f.id IN (
               SELECT m.file_id FROM entity_files m JOIN entities t ON t.id = m.entity_id
               WHERE t.kind = 'track' AND t.available",
            $(" AND m.file_id >= ", $lower,)?
            ")"
        )
    };
}

pub mod queue;
pub use models::{CLAP_VERSION, Model, VERSION, inventory};

use crate::library::{
    probe,
    volume::{File, MediaInput, Volume},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(clap::Subcommand)]
pub enum Command {
    /// Download and verify the pinned model files.
    Models,
    /// Queue missing profiles for one music library.
    Queue {
        name: String,
        /// Include this library in scheduled analyses.
        #[arg(long,action=clap::ArgAction::Set)]
        scheduled: Option<bool>,
        /// Retry previously failed or cancelled files.
        #[arg(long)]
        retry: bool,
    },
    /// Report per-library analysis coverage.
    Status,
    /// Analyze one local track without storing the result.
    Analyze { path: PathBuf },
}
pub async fn command(action: Command) -> Result<()> {
    match action {
        Command::Models => {
            crate::cli::json(&json!({"models":models::prepare().await?,"version":models::VERSION}))
        }
        Command::Queue {
            name,
            scheduled,
            retry,
        } => {
            let pool = crate::db::connect().await?;
            crate::db::ready(&pool).await?;
            let id = sqlx::query_scalar(
                "SELECT id FROM libraries WHERE name = $1 AND kind = 'music' AND removed_at IS NULL",
            )
                .bind(name)
                .fetch_one(&pool)
                .await
                .context("unknown music library")?;
            let mut tx = pool.begin().await?;
            let queued = queue::request(&pool, &mut tx, id, scheduled, retry).await?;
            tx.commit().await?;
            crate::cli::json(&json!({"queued":queued,"library_id":id}))
        }
        Command::Status => {
            let pool = crate::db::connect().await?;
            crate::db::ready(&pool).await?;
            crate::cli::json(&status(&pool).await?)
        }
        Command::Analyze { path } => {
            let file = Volume::open_path(&path).await?;
            let input = file.input().await?;
            let mut profile = analyze(&file, &input, None, false, None).await?;
            profile.details["dimensions"] = json!(profile.vector.len());
            profile.details["clap_embedding"] = json!(profile.clap);
            profile.details["fingerprint_words"] = json!(profile.fingerprint.len() / 4);
            crate::cli::json(&profile.details)
        }
    }
}

struct Profile {
    details: Value,
    vector: Vec<f32>,
    clap: Vec<f32>,
    fingerprint: Vec<u8>,
    meter: Option<mix::Meter>,
}

/// The share of broken packets at which FFmpeg gives up: none. A damaged file is
/// read as far as it decodes, and `enough` says whether that is worth keeping.
const DAMAGED: &str = "1";

/// Sound of a damaged file that is enough to describe it, in seconds.
const PART: f64 = 30.0;

/// Whether what a damaged file gave is worth keeping: about its whole length, or
/// enough of it to describe.
fn enough(seconds: f64, duration: f64) -> bool {
    reached(seconds, duration) || duration.is_finite() && seconds >= PART
}

/// Whether a decode that skipped damaged packets reached about the whole length.
fn reached(seconds: f64, duration: f64) -> bool {
    duration.is_finite()
        && duration > 0.0
        && (seconds - duration).abs() <= (duration * 0.005).max(0.5)
}

async fn decode(input: &MediaInput, recover: bool) -> Result<Option<Vec<u8>>> {
    let mut ffmpeg = crate::background::tool("ffmpeg");
    if recover {
        ffmpeg.args(["-max_error_rate", DAMAGED]);
    } else {
        ffmpeg.arg("-xerror");
    }
    ffmpeg
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            input.protocols(),
            "-format_whitelist",
            probe::FORMATS,
            "-threads",
            "2",
            "-i",
        ])
        .arg(input)
        .args([
            "-map", "0:a:0", "-vn", "-ac", "1", "-ar", "16000", "-t", "600", "-f", "s16le",
            "pipe:1",
        ]);
    let bytes = probe::output(ffmpeg, 20 << 20).await;
    input.whole()?;
    bytes
}

fn complete_audio(duration: f64, bytes: usize) -> bool {
    // At 16 kHz, mono s16le has 32,000 bytes per second.
    duration.is_finite() && enough(bytes as f64 / 32_000.0, duration.min(600.0))
}

/// The first ten minutes as 16 kHz mono, and the length if damaged packets
/// were skipped.
async fn decoded(file: &File, input: &MediaInput) -> Result<(Vec<u8>, Option<f64>)> {
    let found = match decode(input, false).await? {
        Some(bytes) => (bytes, None),
        None => {
            // Many files have a few damaged packets, and some are cut off.
            let info = probe::read(file).await?;
            let duration = info["format"]["duration"]
                .as_str()
                .and_then(|v| v.parse::<f64>().ok())
                .context("audio decode failed")?;
            let bytes = decode(input, true)
                .await?
                .filter(|data| complete_audio(duration, data.len()))
                .context("audio decode failed")?;
            let (found, whole) = (bytes.len() as f64 / 32_000.0, duration.min(600.0));
            if reached(found, whole) {
                // Nearly always an old name tag behind the music, which FFmpeg
                // takes for a packet.
                tracing::debug!("skipped damaged packets, the whole song was analyzed");
            } else {
                damaged(&format!("analyzed {found:.0} of {whole:.0} seconds"));
            }
            (bytes, Some(duration))
        }
    };
    ensure!(
        found.0.len() >= 16000,
        "need at least half a second of audio"
    );
    Ok(found)
}

fn samples(bytes: &[u8]) -> Vec<i16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(i16::from_le_bytes)
        .collect()
}

/// What the analysis finds without a model: the audible part, tempo, key and
/// the shape.
async fn levels(file: &File) -> Result<Value> {
    let input = file.input().await?;
    let (bytes, _) = decoded(file, &input).await?;
    let found = crate::background::compute(move || dsp::features(&samples(&bytes))).await??;
    input.whole()?;
    Ok(found.0)
}

/// The time since the last reading, for the log.
struct Lap(std::time::Instant);

impl Lap {
    fn new() -> Self {
        Self(std::time::Instant::now())
    }

    fn ms(&mut self) -> u64 {
        let now = std::time::Instant::now();
        now.duration_since(std::mem::replace(&mut self.0, now))
            .as_millis() as u64
    }
}

tokio::task_local! {
    /// The file of this job, to name it in the log.
    static FILE: Option<Uuid>;
}

/// Says once for each file that a part of it is lost, whichever job or pass finds it.
fn damaged(found: &str) {
    static SAID: std::sync::Mutex<std::collections::BTreeSet<Uuid>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let file = FILE.try_with(|file| *file).ok().flatten();
    let new = file.is_none_or(|file| SAID.lock().unwrap_or_else(|e| e.into_inner()).insert(file));
    if new {
        tracing::warn!(file_id = ?file, "damaged audio file, a part of the song is lost: {found}");
    }
}

/// The seconds that the analysis describes.
const READ: u32 = 600;

/// The samples and the loudness of a whole song from one decode. None for a
/// damaged file or one that FFmpeg does not measure: each part is then tried on
/// its own.
async fn both(
    input: &MediaInput,
    duration_ms: Option<i64>,
) -> Result<Option<(Vec<u8>, mix::Meter)>> {
    let pcm = tempfile::NamedTempFile::new()?;
    let meter = mix::measure(input, None, duration_ms, Some((pcm.path(), READ))).await;
    input.whole()?;
    let Some(meter) = meter else {
        return Ok(None);
    };
    let bytes = tokio::fs::read(pcm.path()).await?;
    Ok((bytes.len() >= 16_000).then_some((bytes, meter)))
}

/// `metered` skips the full-mix loudness pass when the song already has one.
async fn analyze(
    file: &File,
    input: &MediaInput,
    duration_ms: Option<i64>,
    metered: bool,
    // What a levels job stored, and whether there is a fingerprint too.
    known: Option<(Value, bool)>,
) -> Result<Profile> {
    let mut lap = Lap::new();
    let one = if metered {
        None
    } else {
        both(input, duration_ms).await?
    };
    let (bytes, recovered, mut meter) = match one {
        Some((bytes, meter)) => (bytes, None, Some(meter)),
        None => {
            let (bytes, recovered) = decoded(file, input).await?;
            (bytes, recovered, None)
        }
    };
    let decode_ms = lap.ms();
    let dir = if inference::loaded() && inference::audio_loaded() {
        models::directory()?
    } else {
        models::prepare().await.context("model_setup_failed")?
    };
    let discogs = dir.clone();
    lap.ms();
    let (mut details, vector, fingerprint) = crate::background::compute(move || -> Result<_> {
        let samples = samples(&bytes);
        drop(bytes);
        let (mut details, fingerprint) = match known {
            // An empty fingerprint keeps the stored one.
            Some((details, true)) => (details, Vec::new()),
            Some((details, false)) => (details, dsp::fingerprint(&samples)?),
            None => dsp::features(&samples)?,
        };
        if recovered.is_some() {
            details["recovered_audio"] = json!(true);
        }
        let patches = dsp::patches(&samples);
        let dsp_ms = lap.ms();
        let (vector, predicted) = inference::analyze(&discogs, &patches)?;
        tracing::info!(dsp_ms, effnet_ms = lap.ms(), "analysis parts");
        details["model"] = json!(models::VERSION);
        details["inference"] = predicted;
        Ok((details, vector, fingerprint))
    })
    .await??;
    let mut lap = Lap::new();
    let clap = semantic::audio(
        file,
        input,
        details["analyzed_ms"].as_u64().unwrap_or_default(),
        dir,
    )
    .await?;
    let clap_ms = lap.ms();
    if !metered && meter.is_none() {
        let ms = recovered.map(|seconds| (seconds * 1000.0) as i64);
        meter = mix::measure(input, recovered, ms, None).await;
    }
    input.whole()?;
    tracing::info!(decode_ms, clap_ms, meter_ms = lap.ms(), "analysis parts");
    details["mix"] = json!(meter.as_ref().map(|meter| meter.mix));
    Ok(Profile {
        details,
        vector,
        clap,
        fingerprint,
        meter,
    })
}

/// The level that a stored row states.
pub(crate) fn mix_of(loudness: Option<f32>, peak: Option<f32>) -> Option<Mix> {
    Mix::from_levels(loudness, peak)
}

pub(crate) async fn mix_for_file(
    pool: &PgPool,
    file_id: Uuid,
    stamp: &str,
) -> sqlx::Result<Option<Mix>> {
    let row: Option<(Option<f32>, Option<f32>)> = sqlx::query_as(
        "SELECT p.loudness_lufs, p.true_peak_dbtp FROM sonic_analysis p
         JOIN library_files f ON f.id = p.file_id
         JOIN library_paths r ON r.id = f.library_path_id
         JOIN libraries l ON l.id = r.library_id AND l.removed_at IS NULL
         WHERE f.id = $1 AND f.content_stamp = $2 AND p.model_version IN ($3, $4)
           AND f.class = 'primary' AND f.status = 'ok'
           AND NOT f.inspection_pending AND NOT f.rescan_needed AND NOT f.verification_needed",
    )
    .bind(file_id)
    .bind(stamp)
    .bind(VERSION)
    .bind(basics::VERSION)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|(loudness, peak)| Mix::from_levels(loudness, peak)))
}

#[derive(Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct ProviderTiming {
    verified: bool,
    /// Median time per batch in microseconds.
    us: Option<u64>,
    /// Lowest cosine similarity to the CPU output across the eight windows.
    cosine: Option<f32>,
    error: Option<String>,
}

#[derive(Clone, serde::Serialize, schemars::JsonSchema)]
pub struct SonicLibrary {
    library_id: uuid::Uuid,
    name: String,
    scheduled: bool,
    pending: bool,
    eligible: i64,
    analyzed: i64,
    failed: i64,
    queued: i64,
    mean_ms: Option<f64>,
    latest_provider: Option<String>,
    latest_timings: Option<BTreeMap<String, ProviderTiming>>,
}

/// Tracks of one music library that search by description can find.
#[derive(Clone, serde::Serialize, schemars::JsonSchema, sqlx::FromRow)]
pub struct TextCoverage {
    library_id: Uuid,
    name: String,
    /// Tracks that can be analyzed.
    tracks: i64,
    with_text_embedding: i64,
}

/// For a question about every eligible file. The planner expects few of them and
/// would look up the file link and the track of each one separately.
async fn whole_library(pool: &PgPool) -> sqlx::Result<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL enable_nestloop = off")
        .execute(&mut *tx)
        .await?;
    // Compiling these joins costs more than it saves.
    sqlx::query("SET LOCAL jit = off").execute(&mut *tx).await?;
    Ok(tx)
}

/// What is counted over all songs of a music library.
#[derive(Clone, Default, sqlx::FromRow)]
struct Tally {
    library_id: Uuid,
    eligible: i64,
    analyzed: i64,
    mean_ms: Option<f64>,
    /// The file that was analyzed last.
    latest: Option<Uuid>,
    /// Songs that are long enough for beats, those that were looked at, and
    /// those with a steady beat.
    long: i64,
    measured: i64,
    steady: i64,
}

async fn count(pool: &PgPool) -> sqlx::Result<Vec<Tally>> {
    // Read the narrow columns of all analyzed files once, not one for each track.
    sqlx::query_as(concat!(
        "SELECT f.library_id,count(*) AS eligible,
             count(p.file_id) FILTER (WHERE p.full_result) AS analyzed,
             (avg(p.elapsed_ms) FILTER (WHERE p.full_result))::float8 AS mean_ms,
             (array_agg(p.file_id ORDER BY p.analyzed_at DESC,p.file_id)
                 FILTER (WHERE p.file_id IS NOT NULL))[1] AS latest,
             count(*) FILTER (WHERE f.duration_ms>=$3) AS long,
             count(b.file_id) FILTER (WHERE f.duration_ms>=$3) AS measured,
             count(*) FILTER (WHERE f.duration_ms>=$3
                 AND (b.start_beat_ms IS NOT NULL OR b.end_beat_ms IS NOT NULL)) AS steady
         FROM (",
        eligible_files!(),
        ") f
         LEFT JOIN (SELECT file_id,elapsed_ms,analyzed_at,
                 clap_version IS NOT DISTINCT FROM $2 AND clap_embedding IS NOT NULL AS full_result
             FROM sonic_analysis WHERE model_version=$1 OFFSET 0) p ON p.file_id=f.file_id
         LEFT JOIN song_beats b ON b.file_id=f.file_id AND b.version=$4
         GROUP BY f.library_id",
    ))
    .bind(VERSION)
    .bind(CLAP_VERSION)
    .bind(i64::from(beats::SHORTEST_MS))
    .bind(beats::VERSION)
    .fetch_all(&mut *whole_library(pool).await?)
    .await
}

/// The counts of all music libraries. Where counting is quick they are of now.
/// In a large library they are up to a minute old, and after a pause the last
/// ones are given while new ones are counted for the next look.
async fn tallies(pool: &PgPool) -> sqlx::Result<Arc<Vec<Tally>>> {
    type Known = Option<(Instant, Arc<Vec<Tally>>)>;
    const QUICK: Duration = Duration::from_millis(100);
    const FRESH: Duration = Duration::from_secs(60);
    const OLD: Duration = Duration::from_secs(3600);
    static KNOWN: Mutex<Known> = Mutex::new(None);
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    async fn renew(pool: &PgPool) -> sqlx::Result<Arc<Vec<Tally>>> {
        let started = Instant::now();
        let counts = Arc::new(count(pool).await?);
        let kept = (started.elapsed() > QUICK).then(|| (Instant::now(), counts.clone()));
        *KNOWN.lock().unwrap_or_else(PoisonError::into_inner) = kept;
        Ok(counts)
    }
    let known = || KNOWN.lock().unwrap_or_else(PoisonError::into_inner).clone();
    if let Some((at, counts)) = known().filter(|(at, _)| at.elapsed() < OLD) {
        if at.elapsed() > FRESH
            && let Ok(one) = ONE.try_lock()
        {
            let pool = pool.clone();
            tokio::spawn(async move {
                let _one = one;
                if let Err(error) = renew(&pool).await {
                    tracing::warn!(%error, "could not count the analyzed songs");
                }
            });
        }
        return Ok(counts);
    }
    let _one = ONE.lock().await;
    // Another look may have counted meanwhile.
    match known().filter(|(at, _)| at.elapsed() < FRESH) {
        Some((_, counts)) => Ok(counts),
        None => renew(pool).await,
    }
}

pub async fn text_coverage(pool: &PgPool) -> Result<Vec<TextCoverage>> {
    let counts = tallies(pool).await?;
    let libraries: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id,name FROM libraries WHERE kind='music' AND removed_at IS NULL ORDER BY name",
    )
    .fetch_all(pool)
    .await?;
    Ok(libraries
        .into_iter()
        .map(|(library_id, name)| {
            let found = counts.iter().find(|one| one.library_id == library_id);
            TextCoverage {
                library_id,
                name,
                tracks: found.map_or(0, |one| one.eligible),
                with_text_embedding: found.map_or(0, |one| one.analyzed),
            }
        })
        .collect())
}

pub async fn status(pool: &PgPool) -> Result<Vec<SonicLibrary>> {
    #[derive(sqlx::FromRow)]
    struct Status {
        library_id: Uuid,
        name: String,
        scheduled: bool,
        pending: bool,
        failed: i64,
        queued: i64,
        provider_name: Option<String>,
        timing_providers: Option<Vec<String>>,
        timing_verified: Option<Vec<bool>>,
        timing_us: Option<Vec<Option<i64>>>,
        timing_cosine: Option<Vec<Option<f32>>>,
        timing_errors: Option<Vec<Option<String>>>,
    }

    let counts = tallies(pool).await?;
    let latest: Vec<Uuid> = counts.iter().filter_map(|one| one.latest).collect();
    // Hundreds of thousands of jobs are completed. Those that are not are few,
    // and an index finds them by their state.
    let rows: Vec<Status> = sqlx::query_as(
        "WITH jobs AS MATERIALIZED (
            SELECT id, state IN ('cancelled', 'discarded') AS ended, args->>'id' AS library_key,
                   (args#>>'{target,file_id}')::uuid AS file_id,
                   args#>>'{target,stamp}' AS stamp, args#>>'{target,scope}' AS scope
            FROM river_job WHERE queue = 'sonic' AND kind = 'sonic_analysis' AND args->>'version' = $1
              AND state IN ('available', 'scheduled', 'running', 'retryable', 'pending',
                            'cancelled', 'discarded')
         ), songs AS (
            SELECT f.library_id, count(DISTINCT f.id) FILTER (WHERE NOT j.ended) AS queued,
                count(DISTINCT f.id) FILTER (WHERE j.ended AND NOT EXISTS (
                    SELECT FROM sonic_analysis p WHERE p.file_id = f.id AND p.model_version = $1
                      AND p.clap_version = $3 AND p.clap_embedding IS NOT NULL)
                    AND NOT EXISTS (SELECT FROM jobs n WHERE NOT n.ended AND n.scope = 'file'
                        AND n.file_id = j.file_id AND n.stamp = j.stamp)) AS failed
            FROM jobs j JOIN library_files f ON f.id = j.file_id AND f.content_stamp = j.stamp
                AND f.library_id::text = j.library_key AND f.status = 'ok'
            WHERE j.scope = 'file' GROUP BY f.library_id
         ), latest AS (
            SELECT f.library_id, p.* FROM sonic_analysis p JOIN library_files f ON f.id = p.file_id
            WHERE p.file_id = ANY($4)
         ) SELECT l.id AS library_id, l.name, coalesce(c.value = 'true', false) AS scheduled,
             EXISTS (SELECT FROM jobs j WHERE j.library_key = l.id::text AND j.scope = 'dispatch'
                     AND NOT j.ended) AS pending,
             coalesce(q.failed, 0) AS failed, coalesce(q.queued, 0) AS queued,
             m.provider_name, m.timing_providers, m.timing_verified, m.timing_us, m.timing_cosine, m.timing_errors
         FROM libraries l LEFT JOIN songs q ON q.library_id = l.id
         LEFT JOIN latest m ON m.library_id = l.id
         LEFT JOIN libraries_config c ON c.library_id = l.id AND c.library_path_id IS NULL AND c.key = $2
         WHERE l.kind = 'music' AND l.removed_at IS NULL ORDER BY l.name",
    )
    .bind(VERSION)
    .bind(queue::SCHEDULED_KEY)
    .bind(CLAP_VERSION)
    .bind(latest)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|row| {
            let found = counts.iter().find(|one| one.library_id == row.library_id);
            let latest_timings = row.timing_providers.map(|providers| {
                providers
                    .into_iter()
                    .zip(row.timing_verified.unwrap_or_default())
                    .zip(row.timing_us.unwrap_or_default())
                    .zip(row.timing_cosine.unwrap_or_default())
                    .zip(row.timing_errors.unwrap_or_default())
                    .map(|((((name, verified), us), cosine), error)| {
                        let us = us.and_then(|us| u64::try_from(us).ok());
                        (
                            name,
                            ProviderTiming {
                                verified,
                                us,
                                cosine,
                                error,
                            },
                        )
                    })
                    .collect()
            });
            SonicLibrary {
                library_id: row.library_id,
                name: row.name,
                scheduled: row.scheduled,
                pending: row.pending,
                eligible: found.map_or(0, |one| one.eligible),
                analyzed: found.map_or(0, |one| one.analyzed),
                failed: row.failed,
                queued: row.queued,
                mean_ms: found.and_then(|one| one.mean_ms),
                latest_provider: row.provider_name,
                latest_timings,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_needs_the_expected_audio_length() {
        assert!(complete_audio(347.297959, 11_113_536));
        assert!(complete_audio(700.0, 600 * 32_000));
        // A short file as a whole, and a part of a longer one.
        assert!(complete_audio(12.0, 12 * 32_000));
        assert!(complete_audio(140.0, 30 * 32_000));
        assert!(!complete_audio(140.0, 29 * 32_000));
        assert!(!complete_audio(25.0, 20 * 32_000));
        assert!(!complete_audio(f64::INFINITY, 600 * 32_000));
        assert!(!complete_audio(f64::NAN, 1));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_read_that_fails_is_no_damaged_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("a.wav"), [0; 4096]).unwrap();
        let volume = Volume::fixture(&root);
        let path = std::path::Path::new("a.wav");
        let stamp = volume.stamp(path, &volume.stat(path).await.unwrap());
        let file = volume.checked(path, &stamp).await.unwrap();
        let input = file.input().await.unwrap();
        // Every read of FFmpeg now fails, and not as an outage.
        std::fs::write(root.join("a.wav"), b"changed").unwrap();
        let err = decoded(&file, &input).await.unwrap_err();
        assert!(crate::library::volume::unreachable(&err), "{err:#}");
    }
}
