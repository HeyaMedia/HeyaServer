//! Short, independent clips from checked library files. No playback session is created.
use std::{
    collections::{HashMap, VecDeque},
    sync::{LazyLock, Mutex},
    time::Duration,
};

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use sqlx::PgPool;
use tokio::{
    process::Command,
    sync::{Semaphore, watch},
    time::{Instant, timeout, timeout_at},
};
use uuid::Uuid;

use crate::library::{
    inventory::Source,
    probe,
    volume::{MediaInput, Purpose, range},
};

use super::{ApiError, ItemLink, catalog, hidden, profile, public_host};

const WAIT: Duration = Duration::from_secs(8);
const MAX_BYTES: u64 = 490_000;
const KEPT: usize = 32;
const WAITING: usize = 16;
static ENCODERS: Semaphore = Semaphore::const_new(2);
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

type Key = (Uuid, String);
type Answer = Result<Bytes, Failure>;

#[derive(Clone, Copy)]
enum Failure {
    Missing,
    Busy,
}

#[derive(Default)]
struct Cache {
    ready: VecDeque<(Key, Bytes)>,
    building: HashMap<Key, watch::Receiver<Option<Answer>>>,
}

fn cache() -> std::sync::MutexGuard<'static, Cache> {
    CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) async fn get(
    State(pool): State<PgPool>,
    Path(link): Path<ItemLink>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    // The secret and the host's current grants gate even a cache hit and every range.
    let mut tx = profile::snapshot(&pool).await?;
    let host = public_host(&mut tx, &link.secret).await?;
    let id = link.id()?;
    let song = catalog::songs(&mut tx, host, &[id])
        .await?
        .pop()
        .ok_or_else(hidden)?;
    let mut sources = Vec::new();
    for file in song.files.0 {
        if let Some(source) = Source::load(&mut tx, file.id)
            .await
            .map_err(ApiError::unavailable)?
        {
            sources.push((file.id, source));
        }
    }
    tx.commit().await?;

    let deadline = Instant::now() + WAIT;
    for (file_id, source) in sources {
        let key = (file_id, source.stamp.clone());
        let result = timeout_at(deadline, clip(&pool, key.clone(), source)).await;
        let bytes = match result {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(Failure::Missing)) => continue,
            _ => {
                let mut conn = pool.acquire().await?;
                public_host(&mut conn, &link.secret).await?;
                let mut response =
                    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "guest_preview_busy")
                        .into_response();
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
                return Ok(response);
            }
        };
        let mut tx = profile::snapshot(&pool).await?;
        if public_host(&mut tx, &link.secret).await? != host {
            return Err(hidden());
        }
        let still_visible = catalog::songs(&mut tx, host, &[id])
            .await?
            .pop()
            .is_some_and(|song| song.files.0.iter().any(|file| file.id == file_id));
        let unchanged = Source::load(&mut tx, file_id)
            .await
            .map_err(ApiError::unavailable)?
            .is_some_and(|source| source.stamp == key.1);
        if still_visible && unchanged {
            tx.commit().await?;
            return Ok(answer(bytes, &headers));
        }
        return Err(hidden());
    }
    Err(hidden())
}

async fn clip(pool: &PgPool, key: Key, source: Source) -> Answer {
    let mut pending = {
        let mut store = cache();
        if let Some(index) = store.ready.iter().position(|(id, _)| id == &key) {
            let entry = store.ready.remove(index).expect("cache index");
            let bytes = entry.1.clone();
            store.ready.push_back(entry);
            return Ok(bytes);
        }
        if let Some(pending) = store.building.get(&key) {
            pending.clone()
        } else {
            if store.building.len() >= WAITING {
                return Err(Failure::Busy);
            }
            let (send, receive) = watch::channel(None);
            store.building.insert(key.clone(), receive.clone());
            let pool = pool.clone();
            tokio::spawn(async move {
                let result = timeout(WAIT, make(&pool, key.0, source))
                    .await
                    .unwrap_or(Err(Failure::Busy));
                let mut cache = cache();
                if let Ok(bytes) = &result {
                    if cache.ready.len() >= KEPT {
                        cache.ready.pop_front();
                    }
                    cache.ready.push_back((key.clone(), bytes.clone()));
                }
                send.send_replace(Some(result));
                cache.building.remove(&key);
            });
            receive
        }
    };
    pending
        .wait_for(Option::is_some)
        .await
        .map_err(|_| Failure::Busy)?
        .clone()
        .unwrap_or(Err(Failure::Busy))
}

async fn make(pool: &PgPool, id: Uuid, source: Source) -> Answer {
    let _slot = ENCODERS.acquire().await.map_err(|_| Failure::Busy)?;
    // Use the scanner's connection and the same safeguarded input as waveform reads.
    let file = source
        .checked(pool, Purpose::Scan)
        .await
        .map_err(|_| Failure::Missing)?;
    let input = file.input().await.map_err(|_| Failure::Missing)?;
    let duration = duration(&input).await.ok_or(Failure::Missing)?;
    let shape: Option<(i64, i64, Vec<f32>)> = sqlx::query_as(
        "SELECT analyzed_ms,active_start_ms,waveform_summary FROM sonic_analysis
         WHERE file_id=$1 AND analyzed_ms>0 AND active_start_ms IS NOT NULL AND cardinality(waveform_summary)>0",
    ).bind(id).fetch_optional(pool).await.map_err(|_| Failure::Busy)?;
    let (start, length) = window(duration, shape);
    let mut encoder = Command::new("ffmpeg");
    let fade = (length * 0.1).min(0.25);
    encoder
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
            "-filter_threads",
            "1",
            "-ss",
        ])
        .arg(format!("{start:.3}"))
        .arg("-i")
        .arg(&input)
        .args([
            "-map",
            "0:a:0",
            "-vn",
            "-sn",
            "-dn",
            "-map_metadata",
            "-1",
            "-t",
        ])
        .arg(format!("{length:.3}"))
        .arg("-af")
        .arg(format!(
            "afade=t=in:d={fade:.3},afade=t=out:st={:.3}:d={fade:.3}",
            length - fade
        ))
        .args([
            "-ac",
            "2",
            "-ar",
            "44100",
            "-threads",
            "1",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "112k",
            "-f",
            "mp3",
            "pipe:1",
        ]);
    let output = probe::output_with_timeout(encoder, MAX_BYTES, WAIT).await;
    input.reached().map_err(|_| Failure::Missing)?;
    output
        .map_err(|_| Failure::Missing)?
        .filter(|bytes| !bytes.is_empty())
        .map(Bytes::from)
        .ok_or(Failure::Missing)
}

async fn duration(input: &MediaInput) -> Option<f64> {
    let mut ask = Command::new("ffprobe");
    ask.args([
        "-v",
        "error",
        "-protocol_whitelist",
        input.protocols(),
        "-format_whitelist",
        probe::FORMATS,
        "-select_streams",
        "a:0",
        "-show_entries",
        "stream=duration:format=duration",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
    ])
    .arg(input);
    let bytes = probe::output_with_timeout(ask, 4096, WAIT).await.ok()??;
    input.reached().ok()?;
    // Prefer the audio stream's duration. A container can outlast the stream.
    let seconds = std::str::from_utf8(&bytes)
        .ok()?
        .lines()
        .find_map(|line| line.parse::<f64>().ok())?;
    (seconds.is_finite() && seconds >= 0.2).then_some(seconds)
}

fn window(duration: f64, shape: Option<(i64, i64, Vec<f32>)>) -> (f64, f64) {
    if duration < 45.0 {
        return (duration * 0.25, duration * 0.5);
    }
    // Leave room for MP3 framing and encoder delay in the 30 second limit.
    let length = 29.8;
    let anchor = shape.and_then(|(analyzed, active, peaks)| {
        let step = (analyzed as f64 / 1000.0) / peaks.len() as f64;
        let after = f64::max(active as f64 / 1000.0, duration * 0.18);
        let before = f64::min(duration * 0.55, duration - length - 0.05);
        let width = ((length / step).ceil() as usize).clamp(1, peaks.len());
        peaks
            .windows(width)
            .enumerate()
            .filter(|(index, _)| (after..=before).contains(&(*index as f64 * step)))
            .map(|(index, peaks)| (index as f64 * step, peaks.iter().sum::<f32>()))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(start, _)| start)
    });
    let start = anchor
        .unwrap_or(duration * 0.3)
        .min(duration - length - 0.05);
    (start, length)
}

fn answer(clip: Bytes, headers: &HeaderMap) -> Response {
    let size = clip.len() as u64;
    let common = [
        (header::CONTENT_TYPE, "audio/mpeg"),
        (header::ACCEPT_RANGES, "bytes"),
        (header::CACHE_CONTROL, "private, no-store"),
    ];
    let Some(asked) = headers.get(header::RANGE) else {
        return (common, clip).into_response();
    };
    match asked.to_str().ok().and_then(|value| range(value, size)) {
        Some((from, to)) => (
            StatusCode::PARTIAL_CONTENT,
            common,
            [(header::CONTENT_RANGE, format!("bytes {from}-{to}/{size}"))],
            clip.slice(from as usize..=to as usize),
        )
            .into_response(),
        None => (
            StatusCode::RANGE_NOT_SATISFIABLE,
            common,
            [(header::CONTENT_RANGE, format!("bytes */{size}"))],
        )
            .into_response(),
    }
}
