//! Smaller copies of songs for players that only read seekable files: the whole
//! song is encoded once to AAC-LC in M4A, kept under the data directory, and
//! served in byte ranges under the ticket of an original-file session.
use std::{
    collections::HashMap,
    path::{Path as FsPath, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant, SystemTime},
};

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    process::Command,
    sync::Semaphore,
};
use uuid::Uuid;

use super::{Key, Result, Session, hidden};
use crate::{
    account,
    http::{ApiError, client::Identity, files},
    library::{probe, volume::range},
};

/// The encoder's priming: one AAC frame of silence at the start.
const DELAY: u32 = 1024;
const FRAME: u64 = 1024;
const MAX_CACHE: u64 = 4 << 30;
/// About 100 minutes of 48 kHz stereo while it is decoded.
const MAX_PCM: u64 = 2 << 30;
const TIMEOUT: Duration = Duration::from_secs(180);
const MAX_QUEUED: usize = 8;
static ENCODES: Semaphore = Semaphore::const_new(2);
static QUEUED: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);
/// Which copy a playback session reads, until its ticket has certainly expired.
static SESSIONS: LazyLock<Mutex<HashMap<Uuid, (PathBuf, Instant)>>> =
    LazyLock::new(Default::default);

/// One copy to make.
pub(super) struct Job {
    pub file_id: Uuid,
    pub file: files::LocalFile,
    pub stream: u32,
    pub channels: u32,
    pub sample_rate: u32,
    pub kbps: u32,
}

/// What a finished copy decodes to.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Info {
    pub delay_samples: u32,
    pub padding_samples: u32,
    pub sample_rate: u32,
    pub channels: u32,
}

/// The name of a copy's folder, which is also the version of its bytes.
fn version(file_id: Uuid, stamp: &str, stream: u32, kbps: u32) -> String {
    let key = format!("{file_id}:{stamp}:{stream}:{kbps}");
    hex::encode(account::digest(&key))
}

pub(super) fn folder_of(version: &str) -> PathBuf {
    crate::storage::dir("music-quality").join(version)
}

impl Job {
    fn version(&self) -> String {
        version(self.file_id, &self.file.stamp, self.stream, self.kbps)
    }

    fn folder(&self) -> PathBuf {
        folder_of(&self.version())
    }

    fn channels(&self) -> u32 {
        self.channels.clamp(1, 2)
    }

    /// AAC-LC tops out at 96 kHz, and nothing above 48 kHz is audible.
    fn rate(&self) -> u32 {
        match self.sample_rate {
            rate if rate <= 48_000 => rate,
            rate if rate % 11_025 == 0 => 44_100,
            _ => 48_000,
        }
    }

    /// Whether the decoded sound would not fit.
    pub(super) fn too_long(&self, duration_ms: u64) -> bool {
        let second = u64::from(self.rate()) * u64::from(self.channels()) * 4;
        duration_ms.saturating_mul(second) / 1000 >= MAX_PCM
    }
}

/// A copy that is made and can be downloaded.
pub(super) struct Ready {
    pub version: String,
    pub size: u64,
    pub info: Info,
}

/// Copies asked for ahead of playback are made one at a time. The other encoder
/// stays free for what someone is about to hear.
static AHEAD: Semaphore = Semaphore::const_new(1);
/// Copies that failed, so that a client that asks again learns it.
static FAILED: LazyLock<Mutex<HashMap<PathBuf, Instant>>> = LazyLock::new(Default::default);
const RETRY: Duration = Duration::from_secs(600);

/// The copy, when it exists. Otherwise start on it if no other one is being
/// made ahead, and say that it is not ready.
pub(super) async fn ready_or_start(pool: &PgPool, job: Job) -> Result<Option<Ready>> {
    let folder = job.folder();
    if let Some(info) = cached(&folder).await {
        let size = tokio::fs::metadata(folder.join("audio.m4a"))
            .await
            .map_err(ApiError::unavailable)?
            .len();
        return Ok(Some(Ready {
            version: job.version(),
            size,
            info,
        }));
    }
    let failed = FAILED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&folder)
        .is_some_and(|at| at.elapsed() < RETRY);
    if failed {
        return Err(super::bad("copy_failed"));
    }
    if let Ok(slot) = AHEAD.try_acquire()
        && let Some(task) = start(pool, job)
    {
        tokio::spawn(async move {
            let _slot = slot;
            let made = matches!(task.await, Ok(Some(_)));
            let mut failed = FAILED.lock().unwrap_or_else(|e| e.into_inner());
            failed.retain(|_, at| at.elapsed() < RETRY);
            if !made {
                failed.insert(folder, Instant::now());
            }
        });
    }
    Ok(None)
}

/// Encodes in the background unless the copy exists or too much is waiting.
pub(super) fn start(
    pool: &PgPool,
    job: Job,
) -> Option<tokio::task::JoinHandle<Option<(PathBuf, Info)>>> {
    let folder = job.folder();
    let key = folder.to_string_lossy().into_owned();
    let lock = {
        let mut queued = QUEUED.lock().unwrap_or_else(|e| e.into_inner());
        queued.retain(|_, lock| Arc::strong_count(lock) > 1);
        if !queued.contains_key(&key) && queued.len() >= MAX_QUEUED {
            return None;
        }
        queued.entry(key).or_default().clone()
    };
    let pool = pool.clone();
    Some(tokio::spawn(async move {
        let _one = lock.lock().await;
        if let Some(info) = cached(&folder).await {
            return Some((folder, info));
        }
        let id = job.file_id;
        match encode(&pool, &job, &folder).await {
            Ok(info) => Some((folder, info)),
            Err(error) => {
                tracing::warn!(file = %id, %error, "could not encode a smaller copy of a song");
                None
            }
        }
    }))
}

async fn cached(folder: &FsPath) -> Option<Info> {
    let info = folder.join("info.json");
    let parsed = serde_json::from_slice(&tokio::fs::read(&info).await.ok()?).ok()?;
    tokio::fs::metadata(folder.join("audio.m4a")).await.ok()?;
    // Eviction takes the least recently used copy.
    if let Ok(file) = std::fs::File::options().append(true).open(info) {
        let _ = file.set_modified(SystemTime::now());
    }
    Some(parsed)
}

async fn run(command: Command) -> anyhow::Result<Vec<u8>> {
    probe::output_with_timeout(command, 1 << 20, TIMEOUT)
        .await?
        .ok_or_else(|| anyhow::anyhow!("FFmpeg failed"))
}

async fn encode(pool: &PgPool, job: &Job, folder: &FsPath) -> anyhow::Result<Info> {
    let _slot = ENCODES.acquire().await?;
    let _copy = super::render::COPIES.acquire().await?;
    let root = folder
        .parent()
        .ok_or_else(|| anyhow::anyhow!("no cache folder"))?;
    tokio::fs::create_dir_all(root).await?;
    let scratch = tempfile::tempdir_in(root)?;
    let pcm = scratch.path().join("audio.f32");
    let output = scratch.path().join("audio.m4a");
    let channels = job.channels();
    let rate = job.rate();
    let input = files::input(pool, &job.file)
        .await
        .map_err(|_| anyhow::anyhow!("the source is not available"))?;
    // Decoding first gives the song's exact length in samples.
    let mut decode = Command::new("ffmpeg");
    decode
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            input.protocols(),
            "-format_whitelist",
            probe::FORMATS,
            "-i",
        ])
        .arg(&input)
        .args(["-map", &format!("0:{}", job.stream), "-vn", "-sn", "-dn"])
        .args(["-ac", &channels.to_string(), "-ar", &rate.to_string()])
        .args(["-fs", &MAX_PCM.to_string(), "-f", "f32le"])
        .arg(&pcm);
    run(decode).await?;
    let bytes = tokio::fs::metadata(&pcm).await?.len();
    let samples = bytes / (4 * u64::from(channels));
    anyhow::ensure!(samples > 0 && bytes < MAX_PCM, "no audio, or too long");
    let mut aac = Command::new("ffmpeg");
    aac.args(["-nostdin", "-v", "error", "-f", "f32le"])
        .args(["-ar", &rate.to_string(), "-ac", &channels.to_string(), "-i"])
        .arg(&pcm)
        .args(["-c:a", "aac", "-b:a", &format!("{}k", job.kbps)])
        // No edit list: the play reply states the delay and padding instead,
        // and the player trims once.
        .args(["-use_editlist", "0", "-movflags", "+faststart", "-f", "mp4"])
        .arg(&output);
    run(aac).await?;
    let mut count = Command::new("ffprobe");
    count
        .args(["-v", "error", "-select_streams", "a:0", "-count_packets"])
        .args(["-show_entries", "stream=nb_read_packets", "-of", "csv=p=0"])
        .arg(&output);
    let packets: u64 = String::from_utf8(run(count).await?)?
        .trim()
        .trim_end_matches(',')
        .parse()?;
    let padding = (packets * FRAME)
        .checked_sub(u64::from(DELAY) + samples)
        .ok_or_else(|| anyhow::anyhow!("the encoded file is short"))?;
    let info = Info {
        delay_samples: DELAY,
        padding_samples: u32::try_from(padding)?,
        sample_rate: rate,
        channels,
    };
    tokio::fs::remove_file(&pcm).await?;
    tokio::fs::write(scratch.path().join("info.json"), serde_json::to_vec(&info)?).await?;
    // The source must still be the scanned one.
    files::open(pool, &job.file)
        .await
        .map_err(|_| anyhow::anyhow!("the source changed"))?;
    let _ = tokio::fs::remove_dir_all(folder).await;
    tokio::fs::rename(scratch.keep(), folder).await?;
    let current = folder.to_path_buf();
    tokio::task::spawn_blocking(move || prune(&current)).await??;
    Ok(info)
}

/// Drop the least recently used copies once the cache is over its limit. A copy
/// that a session may still read stays.
fn prune(current: &FsPath) -> std::io::Result<()> {
    let Some(root) = current.parent() else {
        return Ok(());
    };
    let mut entries = Vec::new();
    let mut total = 0;
    for entry in std::fs::read_dir(root)?.flatten() {
        let path = entry.path();
        // An encode in progress has no info.json yet. An old folder without
        // one was left by a server that stopped in the middle.
        let Ok(used) = std::fs::metadata(path.join("info.json")).and_then(|m| m.modified()) else {
            let age = std::fs::metadata(&path).and_then(|m| m.modified());
            if age.is_ok_and(|at| at.elapsed().is_ok_and(|age| age > 4 * TIMEOUT)) {
                let _ = std::fs::remove_dir_all(path);
            }
            continue;
        };
        let size = std::fs::metadata(path.join("audio.m4a")).map_or(0, |m| m.len());
        total += size;
        entries.push((used, size, path));
    }
    entries.sort_by_key(|entry| entry.0);
    for (_, size, path) in entries {
        if total <= MAX_CACHE {
            break;
        }
        let in_use = SESSIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|(folder, until)| *folder == path && *until > Instant::now());
        if path != current && !in_use {
            std::fs::remove_dir_all(path)?;
            total -= size;
        }
    }
    Ok(())
}

/// Let the session read this copy.
pub(super) fn attach(playback: Uuid, folder: PathBuf) {
    let now = Instant::now();
    let mut sessions = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
    sessions.retain(|_, (_, until)| *until > now);
    sessions.insert(playback, (folder, now + Duration::from_secs(4 * 3600)));
}

/// The same ticket, grant and file checks as the original file's route.
pub(super) async fn serve(
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(key): Query<Key>,
    headers: HeaderMap,
) -> Result<Response> {
    if key.ticket.len() != 64 || !key.ticket.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(super::unauthorized());
    }
    let quiet: Option<bool> = sqlx::query_scalar(files::active_ticket!(
        "SELECT (a.max_streams IS NOT NULL OR p.outside) AND coalesce(p.last_read_at,p.created_at)<=clock_timestamp()-interval '60 seconds'",
        "AND p.id=$1 AND p.ticket_hash=$2 AND p.mode='direct'"
    ))
    .bind(id)
    .bind(account::digest(&key.ticket))
    .fetch_optional(&pool)
    .await?;
    let quiet = quiet.ok_or_else(hidden)?;
    super::recall(&pool, id).await?;
    super::check_direct_state(id, None)?;
    if quiet && !crate::rights::resume_stream(&pool, id).await? {
        return Err(ApiError::new(StatusCode::CONFLICT, "stream_limit"));
    }
    let folder = SESSIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .map(|entry| entry.0.clone())
        .ok_or_else(hidden)?;
    read(&pool, id, &folder, &headers).await
}

/// The bytes that a session asks for, after its checks.
async fn read(
    pool: &PgPool,
    playback: Uuid,
    folder: &FsPath,
    headers: &HeaderMap,
) -> Result<Response> {
    let (response, sent) = deliver(folder, headers).await?;
    if sent == 0 {
        return Ok(response);
    }
    let mut tx = crate::db::begin_unsynced(pool).await?;
    sqlx::query("UPDATE playback_sessions SET last_read_at=clock_timestamp() WHERE id=$1")
        .bind(playback)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    super::record_direct_bytes(playback, sent as i64);
    Ok(response)
}

/// A copy for a player that knows no tickets. `ticket` is the digest of the one
/// that its sign-in has for the original, and is checked as for the original.
pub(super) async fn send(
    pool: &PgPool,
    file: Uuid,
    ticket: &[u8],
    folder: &FsPath,
    headers: &HeaderMap,
) -> Result<Response> {
    let found: Option<(Uuid, bool)> = sqlx::query_as(files::active_ticket!(
        "SELECT p.id,(a.max_streams IS NOT NULL OR p.outside) AND coalesce(p.last_read_at,p.created_at)<=clock_timestamp()-interval '60 seconds'",
        "AND f.id=$1 AND p.ticket_hash=$2 AND p.mode='direct'"
    ))
    .bind(file)
    .bind(ticket)
    .fetch_optional(pool)
    .await?;
    let (playback, quiet) = found.ok_or_else(hidden)?;
    if quiet && !crate::rights::resume_stream(pool, playback).await? {
        return Err(ApiError::new(StatusCode::CONFLICT, "stream_limit"));
    }
    read(pool, playback, folder, headers).await
}

#[derive(Deserialize)]
pub(super) struct Copy {
    stream: u32,
    kbps: u32,
}

/// A copy for a client that keeps songs on its disk. The account token opens
/// it, as it opens the original.
pub(super) async fn download(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(copy): Query<Copy>,
    headers: HeaderMap,
) -> Result<Response> {
    let source = super::source(&pool, &session, id).await?;
    if !crate::rights::download_allowed(&pool, &session.rights, id).await? {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "download_not_allowed"));
    }
    let most = session.rights.limits.max_music_kbps;
    if most.is_some_and(|most| copy.kbps > u32::try_from(most).unwrap_or_default()) {
        return Err(super::refused("quality_not_allowed"));
    }
    let folder = folder_of(&version(id, &source.file.stamp, copy.stream, copy.kbps));
    cached(&folder).await.ok_or_else(hidden)?;
    Ok(deliver(&folder, &headers).await?.0)
}

/// The requested bytes of a copy, and how many they are.
async fn deliver(folder: &FsPath, headers: &HeaderMap) -> Result<(Response, usize)> {
    let mut file = tokio::fs::File::open(folder.join("audio.m4a"))
        .await
        .map_err(|_| hidden())?;
    let size = file.metadata().await.map_err(ApiError::unavailable)?.len();
    // The folder is named by the version of the bytes in it.
    let name = folder
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let etag = format!("\"{name}\"");
    let (status, start, end) = match files::requested_range(headers, &etag) {
        None => (StatusCode::OK, 0, size.saturating_sub(1)),
        Some(raw) => match raw.to_str().ok().and_then(|v| range(v, size)) {
            Some((start, end)) => (StatusCode::PARTIAL_CONTENT, start, end),
            None => {
                let response = (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_RANGE, format!("bytes */{size}"))],
                )
                    .into_response();
                return Ok((response, 0));
            }
        },
    };
    file.seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(ApiError::unavailable)?;
    let mut bytes = Vec::new();
    file.take(end - start + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(ApiError::unavailable)?;
    let sent = bytes.len();
    let mut response = (
        status,
        [
            (header::CONTENT_TYPE, "audio/mp4"),
            (header::ACCEPT_RANGES, "bytes"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        [(header::ETAG, etag)],
        bytes,
    )
        .into_response();
    if status == StatusCode::PARTIAL_CONTENT
        && let Ok(value) = format!("bytes {start}-{end}/{size}").parse()
    {
        response.headers_mut().insert(header::CONTENT_RANGE, value);
    }
    Ok((response, sent))
}
