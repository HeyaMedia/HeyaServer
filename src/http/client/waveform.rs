//! The shape of a song for the seek bar. Sonic analysis already stores one for
//! most songs. Other songs are decoded once, one at a time, and the result is
//! kept under the data directory.
use super::*;
use crate::{
    library::{
        inventory::Source,
        probe,
        volume::{MediaInput, Purpose},
    },
    storage,
};
use anyhow::{Context, Result, ensure};
use axum::{http::header, response::IntoResponse};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::{process::Command, sync::Semaphore};

const PEAKS: usize = 800;
const RATE: usize = 4000;
/// The longest song to decode, in seconds.
const LONGEST: usize = 3600;
/// Songs that may wait for the decoder. Later requests ask again.
const WAITING: usize = 32;
/// How long a song that did not decode is left alone.
const RETRY: Duration = Duration::from_secs(600);

static DECODER: Semaphore = Semaphore::const_new(1);
static ASKED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);
static FAILED: LazyLock<Mutex<HashMap<PathBuf, Instant>>> = LazyLock::new(Default::default);

#[derive(Serialize, JsonSchema)]
pub(super) struct Waveform {
    /// False while the server still reads the song. Ask again shortly.
    ready: bool,
    /// Loudness from start to end, 0 to 255. The loudest part is 255.
    peaks: Vec<u8>,
}

#[derive(sqlx::FromRow)]
struct Song {
    file_id: Uuid,
    stamp: String,
    stored: Option<Vec<f32>>,
}

pub(super) async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<axum::response::Response, ApiError> {
    // Analysis reads at most ten minutes. A stored shape counts only when it
    // covers the whole song.
    let song: Song = sqlx::query_as(
        "SELECT f.id AS file_id,f.content_stamp AS stamp,
                CASE WHEN p.analyzed_ms>=coalesce(f.duration_ms,t.duration_ms)-2000
                    AND cardinality(p.waveform_summary)>0 THEN p.waveform_summary END AS stored
         FROM entities t
         JOIN library_access g ON g.library_id=t.library_id AND g.account_id=$2
         JOIN libraries l ON l.id=t.library_id AND l.kind='music' AND l.removed_at IS NULL
         JOIN entity_files s ON s.entity_id=t.id
         JOIN library_files f ON f.id=s.file_id AND f.class='primary' AND f.status='ok'
             AND NOT f.rescan_needed
         LEFT JOIN sonic_analysis p ON p.file_id=f.id
         WHERE t.id=$1 AND t.kind='track' AND t.available
         ORDER BY s.part_number,f.id LIMIT 1",
    )
    .bind(id)
    .bind(session.user)
    .fetch_optional(&pool)
    .await?
    .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found"))?;
    if let Some(stored) = song.stored {
        return Ok(ready(scale(&stored)));
    }
    let path = cache(song.file_id, &song.stamp);
    if let Ok(peaks) = tokio::fs::read(&path).await {
        return Ok(ready(peaks));
    }
    let failed = FAILED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&path)
        .is_some_and(|at| at.elapsed() < RETRY);
    if failed {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "no_waveform"));
    }
    start(pool, song.file_id, song.stamp, path);
    Ok((
        StatusCode::ACCEPTED,
        [(header::RETRY_AFTER, "2")],
        Json(Waveform {
            ready: false,
            peaks: Vec::new(),
        }),
    )
        .into_response())
}

/// Where a song is audible, for a player that overlaps songs. A missing value
/// means that nothing has read that part of the song.
#[derive(Default, Serialize, JsonSchema)]
pub(in crate::http) struct Audible {
    start_ms: Option<i64>,
    end_ms: Option<i64>,
}

impl Audible {
    pub(in crate::http) fn known(&self) -> bool {
        self.start_ms.is_some()
    }
}

/// The most silence or fade a player may leave out at either end.
const TRIM: i64 = 15_000;
/// A song has ended when it stays this far under its loudest part, -34 dB.
const ENDED: f32 = 0.02;

/// The audible part of a song, from the shape that the seek bar shows. Sonic
/// analysis also states where the sound starts and stops, at -60 dBFS.
pub(in crate::http) async fn audible(
    pool: &PgPool,
    file_id: Uuid,
    stamp: &str,
    duration_ms: i64,
) -> sqlx::Result<Audible> {
    let analyzed: Option<Shape> = sqlx::query_as(
        "SELECT analyzed_ms,active_start_ms,active_end_ms,waveform_summary FROM sonic_analysis
         WHERE file_id=$1 AND analyzed_ms IS NOT NULL AND active_start_ms IS NOT NULL
           AND active_end_ms IS NOT NULL AND cardinality(waveform_summary)>0",
    )
    .bind(file_id)
    .fetch_optional(pool)
    .await?;
    Ok(audible_of(analyzed, file_id, stamp, duration_ms).await)
}

/// What analysis stored of a file: the length it read, where the sound starts
/// and stops, and the shape.
pub(in crate::http) type Shape = (i64, i64, i64, Vec<f32>);

/// As `audible`, from a row that was read already.
pub(in crate::http) async fn audible_of(
    analyzed: Option<Shape>,
    file_id: Uuid,
    stamp: &str,
    duration_ms: i64,
) -> Audible {
    if duration_ms <= 0 {
        return Audible::default();
    }
    if let Some((analyzed, start, stop, shape)) = analyzed {
        // Analysis keeps the loudest 10 ms of equal parts, and reads at most
        // ten minutes.
        let part = analyzed.div_euclid(10).max(1).unsigned_abs().div_ceil(256) * 10;
        let whole = analyzed >= duration_ms - 2000;
        return Audible {
            start_ms: Some(start.min(TRIM)),
            end_ms: whole
                .then(|| last_loud(&shape, part as i64))
                .flatten()
                .map(|end| {
                    end.min(stop)
                        .clamp((duration_ms - TRIM).max(0), duration_ms)
                }),
        };
    }
    // A song without analysis has a shape once its seek bar was shown.
    let Ok(peaks) = tokio::fs::read(cache(file_id, stamp)).await else {
        return Audible::default();
    };
    if peaks.is_empty() || duration_ms > LONGEST as i64 * 1000 {
        return Audible::default();
    }
    let shape: Vec<f32> = peaks.iter().map(|&peak| f32::from(peak)).collect();
    let at = |index: usize| index as i64 * duration_ms / shape.len() as i64;
    Audible {
        start_ms: peaks
            .iter()
            .position(|&peak| peak > 0)
            .map(|first| at(first).min(TRIM)),
        end_ms: shape
            .iter()
            .rposition(|&peak| peak >= ENDED * 255.0)
            .map(|last| at(last + 1).max((duration_ms - TRIM).max(0))),
    }
}

/// The end of the last part that reaches [`ENDED`].
fn last_loud(shape: &[f32], part_ms: i64) -> Option<i64> {
    let loudest = shape.iter().copied().fold(0., f32::max);
    shape
        .iter()
        .rposition(|&level| loudest > 0. && level >= loudest * ENDED)
        .map(|last| (last as i64 + 1) * part_ms)
}

fn cache(file_id: Uuid, stamp: &str) -> PathBuf {
    storage::dir("waveforms/v2").join(format!(
        "{}-{}",
        file_id,
        hex::encode(&crate::account::digest(stamp)[..8])
    ))
}

fn ready(peaks: Vec<u8>) -> axum::response::Response {
    (
        [(header::CACHE_CONTROL, "private, max-age=3600")],
        Json(Waveform { ready: true, peaks }),
    )
        .into_response()
}

fn start(pool: PgPool, file_id: Uuid, stamp: String, path: PathBuf) {
    {
        let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
        if asked.len() >= WAITING || !asked.insert(path.clone()) {
            return;
        }
    }
    tokio::spawn(async move {
        let result = async {
            let _slot = DECODER.acquire().await?;
            make(&pool, file_id, &stamp, &path).await
        }
        .await;
        if let Err(error) = result {
            tracing::debug!(%file_id, %error, "no waveform");
            // Storage that went away says nothing about the file.
            if !crate::library::volume::unreachable(&error) {
                FAILED
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(path.clone(), Instant::now());
            }
        }
        ASKED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&path);
    });
}

async fn make(pool: &PgPool, file_id: Uuid, stamp: &str, path: &std::path::Path) -> Result<()> {
    let mut conn = pool.acquire().await?;
    let source = Source::load(&mut conn, file_id)
        .await?
        .filter(|s| s.stamp == stamp)
        .context("source changed")?;
    // Scan connections leave the ones that playback uses alone.
    let file = source.checked(&mut *conn, Purpose::Scan).await?;
    drop(conn);
    let input = file.input().await?;
    let peaks = decode(&input).await?;
    let folder = path.parent().context("no cache folder")?;
    tokio::fs::create_dir_all(folder).await?;
    let part = path.with_extension("part");
    tokio::fs::write(&part, peaks).await?;
    tokio::fs::rename(&part, path).await?;
    Ok(())
}

async fn decode(input: &MediaInput) -> Result<Vec<u8>> {
    let mut ffmpeg = Command::new("ffmpeg");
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
            "1",
            "-i",
        ])
        .arg(input)
        // Squared before the rate falls, so that high sounds such as cymbals count.
        .args(["-map", "0:a:0", "-vn", "-af"])
        .arg(format!(
            "aformat=sample_fmts=fltp:channel_layouts=mono,asplit[a][b];[a][b]amultiply,aresample={RATE}"
        ))
        .arg("-t")
        .arg(LONGEST.to_string())
        .args(["-f", "f32le", "pipe:1"]);
    let bytes =
        probe::output_with_timeout(ffmpeg, (LONGEST * RATE * 4) as u64, Duration::from_secs(90))
            .await;
    input.reached()?;
    let bytes = bytes?.context("audio decode failed")?;
    tokio::task::spawn_blocking(move || {
        // The measure that sonic analysis stores: the loudest 10 ms in each part.
        let energy: Vec<f32> = bytes
            .as_chunks::<4>()
            .0
            .chunks(RATE / 100)
            .map(|frame| {
                let sum: f32 = frame.iter().map(|&power| f32::from_le_bytes(power)).sum();
                (sum / frame.len() as f32).max(0.).sqrt()
            })
            .collect();
        ensure!(!energy.is_empty(), "no audio");
        let parts = energy.len().min(PEAKS);
        let peaks: Vec<f32> = (0..parts)
            .map(|part| {
                energy[part * energy.len() / parts..(part + 1) * energy.len() / parts]
                    .iter()
                    .copied()
                    .fold(0., f32::max)
            })
            .collect();
        Ok(scale(&peaks))
    })
    .await?
}

fn scale(values: &[f32]) -> Vec<u8> {
    let loudest = values.iter().copied().fold(0., f32::max);
    values
        .iter()
        .map(|value| {
            if loudest > 0. {
                (value / loudest * 255.).round() as u8
            } else {
                0
            }
        })
        .collect()
}
