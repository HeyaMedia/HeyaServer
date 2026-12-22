//! Versioned seek boundaries and scrub frames shared by workers and playback.
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tempfile::NamedTempFile;
use tokio::{process::Command, sync::Mutex, task::spawn_blocking};
use uuid::Uuid;

use super::{Profile, plan, render};
use crate::library::{
    inventory::{Source, facts},
    probe,
    volume::{MediaInput, Purpose},
};

const MAX_SHEET: u64 = 32 << 20;
const MAX_FRAME: u64 = 2 << 20;
const MAX_FRAMES: usize = 1200;
static LOCKS: [Mutex<()>; 256] = [const { Mutex::const_new(()) }; 256];
static USAGE: std::sync::Mutex<Option<(std::time::SystemTime, u64)>> = std::sync::Mutex::new(None);

#[derive(Clone, Copy)]
pub(crate) struct Video {
    digest: [u8; 32],
    stream: u32,
    duration: u64,
}

impl Video {
    pub(crate) fn new(file: Uuid, stamp: &str, stream: u32, duration: u64) -> Self {
        let digest = Sha256::digest(format!("v1:{file}:{stamp}:{stream}:{duration}")).into();
        Self {
            digest,
            stream,
            duration,
        }
    }

    fn path(self, extension: &str) -> PathBuf {
        crate::storage::dir("video")
            .join(hex::encode(self.digest))
            .with_extension(extension)
    }

    async fn stored(self) -> Option<Vec<i64>> {
        let path = self.path("seek");
        spawn_blocking(move || {
            let mut data = Vec::new();
            File::open(path)
                .ok()?
                .take((1 << 20) + 1)
                .read_to_end(&mut data)
                .ok()?;
            if data.len() > 1 << 20 || !data.len().is_multiple_of(8) {
                return None;
            }
            let times: Vec<_> = data
                .as_chunks::<8>()
                .0
                .iter()
                .copied()
                .map(i64::from_le_bytes)
                .collect();
            (times.first() == Some(&0)
                && times.last() == Some(&(self.duration as i64))
                && times.len() >= 2
                && times.windows(2).all(|p| p[0] >= 0 && p[1] > p[0]))
            .then_some(times)
        })
        .await
        .ok()?
    }

    pub(super) async fn boundaries(self, input: &MediaInput, budget: Duration) -> Result<Vec<i64>> {
        if let Some(times) = self.stored().await {
            return Ok(times);
        }
        let _guard = LOCKS[self.digest[0] as usize].lock().await;
        if let Some(times) = self.stored().await {
            return Ok(times);
        }
        let times = render::keyframes(input, self.stream, self.duration, budget).await?;
        let bytes = times.iter().flat_map(|t| t.to_le_bytes()).collect();
        // A read-only or full cache must not invalidate a good playback plan.
        if let Err(error) = save(self.path("seek"), bytes).await {
            tracing::warn!(%error, "could not retain keyframe boundaries");
        }
        Ok(times)
    }

    pub(super) async fn frame(self, at_ms: u64) -> Option<Vec<u8>> {
        let path = self.path("frames");
        spawn_blocking(move || read_frame(&path, at_ms))
            .await
            .ok()?
    }
}

// Header: sampling interval and count, followed by count+1 absolute byte
// offsets. A preview needs two offsets and a single JPEG, never the full file.
fn read_frame(path: &Path, at: u64) -> Option<Vec<u8>> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0; 8];
    file.read_exact(&mut buf).ok()?;
    let interval = u32::from_le_bytes(buf[..4].try_into().ok()?) as u64;
    let count = u32::from_le_bytes(buf[4..].try_into().ok()?) as u64;
    if !(1..=MAX_FRAMES as u64).contains(&count) || interval == 0 {
        return None;
    }
    let index = (at / interval).min(count - 1);
    file.seek(SeekFrom::Start(8 + index * 4)).ok()?;
    file.read_exact(&mut buf).ok()?;
    let start = u32::from_le_bytes(buf[..4].try_into().ok()?) as u64;
    let end = u32::from_le_bytes(buf[4..].try_into().ok()?) as u64;
    if start < 8 + (count + 1) * 4 || !(1..=MAX_FRAME).contains(&end.checked_sub(start)?) {
        return None;
    }
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = vec![0; (end - start) as usize];
    file.read_exact(&mut bytes).ok()?;
    (bytes.starts_with(b"\xff\xd8") && bytes.ends_with(b"\xff\xd9")).then_some(bytes)
}

async fn frames(input: &MediaInput, video: Video) -> Result<Vec<u8>> {
    let seconds = video.duration.div_ceil(MAX_FRAMES as u64 * 1000).max(10);
    let filter =
        format!("fps=1/{seconds}:start_time=0:round=up:eof_action=pass,scale='min(320,iw)':-2");
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "2",
        "-filter_threads",
        "1",
        "-protocol_whitelist",
        input.protocols(),
        "-format_whitelist",
        probe::FORMATS,
        "-skip_frame",
        "nokey",
        "-i",
    ])
    .arg(input)
    .args([
        "-map",
        &format!("0:{}", video.stream),
        "-map_metadata",
        "-1",
        "-an",
        "-sn",
        "-vf",
        &filter,
        "-frames:v",
        &MAX_FRAMES.to_string(),
        "-q:v",
        "5",
        "-c:v",
        "mjpeg",
        "-threads",
        "1",
        "-f",
        "image2pipe",
        "pipe:1",
    ]);
    let bytes = probe::output_with_timeout(cmd, MAX_SHEET, Duration::from_secs(600))
        .await?
        .context("no preview frames")?;
    ensure!(
        bytes.starts_with(b"\xff\xd8") && bytes.ends_with(b"\xff\xd9"),
        "invalid previews"
    );
    let mut offsets = vec![0usize];
    for (i, marker) in bytes.windows(4).enumerate() {
        if marker == b"\xff\xd9\xff\xd8" {
            ensure!(offsets.len() < MAX_FRAMES, "too many previews");
            offsets.push(i + 2);
        }
    }
    let count = offsets.len();
    offsets.push(bytes.len());
    ensure!(
        offsets
            .windows(2)
            .all(|p| p[1] - p[0] <= MAX_FRAME as usize),
        "oversized preview"
    );
    let header = 8 + offsets.len() * 4;
    let mut result = Vec::with_capacity(header + bytes.len());
    result.extend(u32::try_from(seconds * 1000)?.to_le_bytes());
    result.extend((count as u32).to_le_bytes());
    for start in offsets {
        result.extend(((start + header) as u32).to_le_bytes());
    }
    result.extend(bytes);
    Ok(result)
}

pub(crate) async fn prepare(pool: &PgPool, id: Uuid, stamp: &str, preview: bool) -> Result<()> {
    let (source, probe) = {
        let mut conn = pool.acquire().await?;
        let Some(source) = Source::load(&mut conn, id)
            .await?
            .filter(|s| s.stamp == stamp)
        else {
            return Ok(());
        };
        let probe = facts::load(&mut conn, &[id])
            .await?
            .remove(&id)
            .context("no probe")?
            .probe;
        (source, probe)
    };
    let file = source.checked(pool, Purpose::Scan).await?;
    let extension = file
        .target()
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or("");
    let plan = plan::decide(&probe, &Profile::default(), extension)
        .map_err(|code| anyhow::anyhow!(code))?;
    let video = Video::new(id, stamp, plan.video.context("no video")?, plan.duration_ms);
    if preview && video.frame(0).await.is_some() || !preview && video.stored().await.is_some() {
        return Ok(());
    }
    let input = file.input().await?;
    let data = if preview {
        frames(&input, video).await?
    } else {
        video.boundaries(&input, Duration::from_secs(600)).await?;
        return Ok(());
    };
    let current = source.checked(pool, Purpose::Scan).await?;
    ensure!(current.target() == file.target(), "source changed");
    save(video.path("frames"), data).await
}

async fn save(path: PathBuf, data: Vec<u8>) -> Result<()> {
    spawn_blocking(move || -> Result<()> {
        let dir = path.parent().context("missing cache directory")?;
        fs::create_dir_all(dir)?;
        let max = std::env::var("HEYA_VIDEO_CACHE_BYTES")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(5 << 30);
        let bytes = data.len() as u64;
        ensure!(bytes <= max, "video cache budget too small");
        // Independent queue and HTTP processes can share this directory.
        // A write by another process invalidates our in-memory byte count.
        let mut usage = USAGE.lock().unwrap_or_else(|e| e.into_inner());
        let lock = File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.join(".lock"))?;
        lock.lock()?;
        let modified = dir.metadata()?.modified()?;
        let total = match usage.take() {
            Some((time, used)) if time == modified && used <= max - bytes && !path.exists() => {
                used + bytes
            }
            _ => make_room(dir, &path, max, bytes)?,
        };
        let mut tmp = NamedTempFile::new_in(dir)?;
        tmp.write_all(&data)?;
        tmp.persist(path.clone())?;
        *usage = Some((dir.metadata()?.modified()?, total));
        Ok(())
    })
    .await?
}

fn make_room(dir: &Path, path: &Path, max: u64, bytes: u64) -> Result<u64> {
    let mut files = Vec::new();
    let mut total = bytes;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p == path
            || !entry.file_type()?.is_file()
            || !matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("frames" | "seek")
            )
            || !p
                .file_stem()
                .and_then(|v| v.to_str())
                .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            continue;
        }
        let meta = entry.metadata()?;
        total += meta.len();
        files.push((meta.modified()?, p, meta.len()));
    }
    if total > max {
        // Leave headroom so the next batch avoids another directory walk.
        files.sort_unstable();
        for (_, file, len) in files {
            if total <= max - max / 20 {
                break;
            }
            fs::remove_file(file)?;
            total -= len;
        }
    }
    Ok(total)
}
