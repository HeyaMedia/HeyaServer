//! Versioned seek boundaries and scrub frames shared by workers and playback.
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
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
/// The stored limit. Zero leaves the environment or the default in charge.
static LIMIT: AtomicU64 = AtomicU64::new(0);
const DEFAULT_LIMIT: u64 = 5 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LimitSource {
    Setting,
    Environment,
    Default,
}

pub(crate) fn set_cache_limit(bytes: Option<u64>) {
    LIMIT.store(bytes.unwrap_or(0), Ordering::Relaxed);
}

pub(crate) fn cache_limit() -> (u64, LimitSource) {
    let env = std::env::var("HEYA_VIDEO_CACHE_BYTES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok());
    match (LIMIT.load(Ordering::Relaxed), env) {
        (0, Some(bytes)) => (bytes, LimitSource::Environment),
        (0, None) => (DEFAULT_LIMIT, LimitSource::Default),
        (bytes, _) => (bytes, LimitSource::Setting),
    }
}

/// What a removal took from the video cache.
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct Removed {
    pub removed_files: u64,
    pub removed_bytes: u64,
    /// Files that stayed because a playback session uses them.
    pub kept_files: u64,
}

/// A generated file in the video cache, by content and kind.
struct Entry {
    path: PathBuf,
    stem: String,
    modified: std::time::SystemTime,
    bytes: u64,
}

fn entries(dir: &Path) -> Result<Vec<Entry>> {
    let listing = match fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut files = Vec::new();
    for entry in listing {
        let entry = entry?;
        let path = entry.path();
        let Some(stem) = path
            .file_stem()
            .and_then(|v| v.to_str())
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            continue;
        };
        if !entry.file_type()?.is_file()
            || !matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("frames" | "seek")
            )
        {
            continue;
        }
        let stem = stem.to_owned();
        let meta = entry.metadata()?;
        files.push(Entry {
            path,
            stem,
            modified: meta.modified()?,
            bytes: meta.len(),
        });
    }
    Ok(files)
}

/// The size and number of files in the video cache.
pub(crate) async fn cache_usage() -> Result<(u64, u64)> {
    spawn_blocking(|| {
        let files = entries(&crate::storage::dir("video"))?;
        Ok((files.iter().map(|f| f.bytes).sum(), files.len() as u64))
    })
    .await?
}

/// The names that have preview pictures on disk.
pub(crate) async fn preview_names() -> Result<HashSet<String>> {
    spawn_blocking(|| {
        Ok(entries(&crate::storage::dir("video"))?
            .into_iter()
            .filter(|f| f.path.extension().is_some_and(|e| e == "frames"))
            .map(|f| f.stem)
            .collect())
    })
    .await?
}

/// Remove the oldest files until the cache holds at most `target` bytes.
/// Files in `keep`, and files the system refuses to remove, stay.
fn evict(dir: &Path, target: u64, keep: &HashSet<String>) -> Result<Removed> {
    let mut removed = Removed::default();
    if !dir.is_dir() {
        return Ok(removed);
    }
    let mut usage = USAGE.lock().unwrap_or_else(|e| e.into_inner());
    let lock = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(".lock"))?;
    lock.lock()?;
    *usage = None;
    let mut files = entries(dir)?;
    let mut total: u64 = files.iter().map(|f| f.bytes).sum();
    files.sort_by_key(|f| f.modified);
    for file in files {
        if total <= target {
            break;
        }
        if keep.contains(&file.stem) || fs::remove_file(&file.path).is_err() {
            removed.kept_files += 1;
            continue;
        }
        total -= file.bytes;
        removed.removed_files += 1;
        removed.removed_bytes += file.bytes;
    }
    Ok(removed)
}

/// Cache names that belong to files with an open playback session.
async fn in_use(pool: &PgPool) -> Result<HashSet<String>> {
    let sessions: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT DISTINCT file_id,file_stamp FROM playback_sessions WHERE expires_at>now()",
    )
    .fetch_all(pool)
    .await?;
    Ok(names(pool, &sessions).await?.into_values().collect())
}

/// Trim the cache to `target` bytes without touching files in use.
pub(crate) async fn trim_cache(pool: &PgPool, target: u64) -> Result<Removed> {
    let keep = in_use(pool).await?;
    spawn_blocking(move || evict(&crate::storage::dir("video"), target, &keep)).await?
}

/// The cache name of each file that playback can plan.
async fn names(pool: &PgPool, files: &[(Uuid, String)]) -> Result<HashMap<Uuid, String>> {
    // A file and stamp always give the same name, and planning reads many rows.
    type Known = HashMap<(Uuid, String), Option<String>>;
    static KNOWN: std::sync::LazyLock<std::sync::Mutex<Known>> =
        std::sync::LazyLock::new(Default::default);
    let mut result = HashMap::new();
    let mut unknown = Vec::new();
    {
        let known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        for file in files {
            match known.get(file) {
                Some(Some(name)) => {
                    result.insert(file.0, name.clone());
                }
                Some(None) => {}
                None => unknown.push(file.clone()),
            }
        }
    }
    for batch in unknown.chunks(500) {
        let mut planned = plan_names(pool, batch).await?;
        let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        for (id, stamp) in batch {
            let name = planned.remove(id);
            if let Some(name) = &name {
                result.insert(*id, name.clone());
            }
            // Bound the memory. A dropped name costs one more plan.
            if known.len() >= 1 << 20 {
                known.clear();
            }
            known.insert((*id, stamp.clone()), name);
        }
    }
    Ok(result)
}

/// The cache name of each of these files that playback can plan.
async fn plan_names(pool: &PgPool, files: &[(Uuid, String)]) -> Result<HashMap<Uuid, String>> {
    let ids: Vec<_> = files.iter().map(|f| f.0).collect();
    let sources: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id,path FROM library_files WHERE id=ANY($1)")
            .bind(&ids)
            .fetch_all(pool)
            .await?;
    let paths: HashMap<_, _> = sources.into_iter().collect();
    let mut facts = facts::load(&mut *pool.acquire().await?, &ids).await?;
    let mut result = HashMap::new();
    for (id, stamp) in files {
        let name = facts.remove(id).and_then(|facts| {
            let extension = Path::new(paths.get(id)?)
                .extension()
                .and_then(|v| v.to_str())
                .unwrap_or("");
            let plan = plan::decide(
                &facts.probe,
                &Profile::default(),
                extension,
                &crate::rights::Limits::NONE,
            )
            .ok()?;
            let video = Video::new(*id, stamp, plan.video?, plan.duration_ms);
            Some(hex::encode(video.digest))
        });
        if let Some(name) = name {
            result.insert(*id, name);
        }
    }
    Ok(result)
}

/// Keep the picture name of the video files that are marked as due, so that
/// the previews page counts them without planning. Reads no media and starts
/// no work. A file that changes while it is planned stays marked. True while
/// more are due. One caller names at a time: with `wait` this one waits for its
/// turn, and without it leaves the names to the other caller.
pub(crate) async fn name_due(pool: &PgPool, wait: bool) -> Result<bool> {
    const TOGETHER: usize = 500;
    // Held over the planning too, so that an older plan is never written over a
    // newer one. Changes to files do not take it.
    let mut tx = pool.begin().await?;
    if wait {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('preview_names'))")
            .execute(&mut *tx)
            .await?;
    } else if !sqlx::query_scalar::<_, bool>(
        "SELECT pg_try_advisory_xact_lock(hashtext('preview_names'))",
    )
    .fetch_one(&mut *tx)
    .await?
    {
        return Ok(false);
    }
    let due: Vec<(Uuid, i32, String)> = sqlx::query_as(
        "SELECT d.file_id,d.changes,f.content_stamp FROM preview_names_due d
         JOIN library_files f ON f.id=d.file_id LIMIT $1",
    )
    .bind(TOGETHER as i64)
    .fetch_all(&mut *tx)
    .await?;
    if due.is_empty() {
        return Ok(false);
    }
    let files: Vec<_> = due.iter().map(|d| (d.0, d.2.clone())).collect();
    let planned = plan_names(pool, &files).await?;
    let ids: Vec<_> = due.iter().map(|d| d.0).collect();
    sqlx::query(
        "INSERT INTO preview_names(file_id,stamp,format,name)
         SELECT f.id,d.stamp,$4,d.name FROM unnest($1::uuid[],$2::text[],$3::text[]) d(id,stamp,name)
         JOIN library_files f ON f.id=d.id ORDER BY f.id
         ON CONFLICT (file_id) DO UPDATE
         SET stamp=excluded.stamp,format=excluded.format,name=excluded.name",
    )
    .bind(&ids)
    .bind(due.iter().map(|d| d.2.as_str()).collect::<Vec<_>>())
    .bind(ids.iter().map(|id| planned.get(id)).collect::<Vec<_>>())
    .bind(names_format())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM preview_names_due WHERE file_id IN (
             SELECT d.file_id FROM preview_names_due d
             JOIN unnest($1::uuid[],$2::int[]) done(id,changes)
               ON d.file_id=done.id AND d.changes=done.changes
             FOR UPDATE OF d SKIP LOCKED)",
    )
    .bind(&ids)
    .bind(due.iter().map(|d| d.1).collect::<Vec<_>>())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(due.len() == TOGETHER)
}

/// Name anew what was named under another format.
pub(crate) async fn mark_old_names(pool: &PgPool) -> Result<()> {
    sqlx::query(
        "INSERT INTO preview_names_due(file_id)
         SELECT file_id FROM preview_names WHERE format<>$1 ON CONFLICT DO NOTHING",
    )
    .bind(names_format())
    .execute(pool)
    .await?;
    Ok(())
}

/// The format of what is made of a video. A new one makes every file due.
pub(crate) const FORMAT: &str = "v1";

/// The rules that give a file its picture name. A new one makes every name due
/// and leaves what is made of the videos.
const NAMES: u32 = 1;

/// What the kept picture names were worked out under.
fn names_format() -> String {
    format!("{FORMAT}:{NAMES}")
}

/// The file itself cannot be prepared, so another attempt would not either.
#[derive(Debug)]
pub(crate) struct Unfit;

impl std::fmt::Display for Unfit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the file cannot be prepared")
    }
}

/// Whether a failure says that the data of the file is at fault. Only what a
/// tool says about the data counts: a share, a disk or a tool that fails says
/// something else, and anything unknown counts for them.
fn data_fault(error: &anyhow::Error) -> bool {
    const SAID: [&str; 6] = [
        "Invalid data found when processing input",
        "moov atom not found",
        "Invalid NAL unit size",
        "does not contain any stream",
        "matches no streams",
        "invalid previews",
    ];
    let said = format!("{error:#}");
    SAID.iter().any(|sign| said.contains(sign))
}

/// The name of an output in `video_made`.
pub(crate) fn kind_of(preview: bool) -> &'static str {
    if preview { "trickplay" } else { "keyframes" }
}

/// Keep that a file is done, for as long as its content is the same.
pub(crate) async fn note(
    pool: &PgPool,
    file: Uuid,
    stamp: &str,
    preview: bool,
    outcome: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO video_made(file_id,kind,stamp,outcome)
         SELECT id,$2,$3,$4 FROM library_files WHERE id=$1
         ON CONFLICT (file_id,kind) DO UPDATE
         SET stamp=excluded.stamp,outcome=excluded.outcome,at=now()",
    )
    .bind(file)
    .bind(kind_of(preview))
    .bind(format!("{FORMAT}:{stamp}"))
    .bind(outcome)
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct Video {
    digest: [u8; 32],
    stream: u32,
    duration: u64,
}

impl Video {
    pub(crate) fn new(file: Uuid, stamp: &str, stream: u32, duration: u64) -> Self {
        let digest = Sha256::digest(format!("{FORMAT}:{file}:{stamp}:{stream}:{duration}")).into();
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

async fn frames(
    input: &MediaInput,
    video: Video,
    workload: &str,
    budget: Duration,
) -> Result<Vec<u8>> {
    let (program, reshape) = render::stills(workload);
    let seconds = video.duration.div_ceil(MAX_FRAMES as u64 * 1000).max(10);
    let filter = format!(
        "fps=1/{seconds}:start_time=0:round=up:eof_action=pass,scale='min(320,iw)':-2{reshape}"
    );
    let mut cmd = Command::new(program);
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
    let bytes = probe::output_or_reason(cmd, MAX_SHEET, budget)
        .await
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
    // A worker knows the program already. A command line run has to look.
    crate::accelerator::find_reshaper().await;
    // Both jobs read the whole file, so a large one on a share needs longer.
    let budget = Duration::from_secs(600 + file.size() / 10_000_000);
    let plan = plan::decide(
        &probe,
        &Profile::default(),
        extension,
        &crate::rights::Limits::NONE,
    )
    .map_err(|code| {
        let error = anyhow::anyhow!(code);
        if code == "not_playable" {
            error.context(Unfit)
        } else {
            error
        }
    })?;
    let Some(stream) = plan.video else {
        return Err(anyhow::anyhow!("no video").context(Unfit));
    };
    let video = Video::new(id, stamp, stream, plan.duration_ms);
    if preview && video.frame(0).await.is_some() || !preview && video.stored().await.is_some() {
        return note(pool, id, stamp, preview, "made").await;
    }
    let input = file.input().await?;
    let made = if preview {
        frames(&input, video, &plan.workload, budget)
            .await
            .map(Some)
    } else {
        video.boundaries(&input, budget).await.map(|_| None)
    };
    let data = match made {
        Ok(data) => data,
        Err(error) => {
            // What a tool says of a file that it could not read counts for
            // nothing.
            input.reached()?;
            return Err(if input.unbroken() && data_fault(&error) {
                error.context(Unfit)
            } else {
                error
            });
        }
    };
    match data {
        Some(data) => {
            let current = source.checked(pool, Purpose::Scan).await?;
            ensure!(current.target() == file.target(), "source changed");
            save(video.path("frames"), data).await?;
        }
        // Boundaries that could not be kept are only good for one playback.
        None if video.stored().await.is_none() => return Ok(()),
        None => {}
    }
    note(pool, id, stamp, preview, "made").await
}

async fn save(path: PathBuf, data: Vec<u8>) -> Result<()> {
    spawn_blocking(move || -> Result<()> {
        let dir = path.parent().context("missing cache directory")?;
        fs::create_dir_all(dir)?;
        let max = cache_limit().0;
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

#[cfg(test)]
mod fault_tests {
    use super::data_fault;

    #[test]
    fn only_what_is_said_about_the_data_blames_the_file() {
        let of = |said: &str| data_fault(&anyhow::anyhow!("media tool exit status: 1: {said}"));
        assert!(of("x.mkv: Invalid data found when processing input"));
        assert!(of("moov atom not found"));
        for other in [
            "Input/output error",
            "Server returned 5XX Server Error reply",
            "No such filter: 'libplacebo'",
            "Unknown encoder 'mjpeg'",
            "No space left on device",
            "Cannot allocate memory",
        ] {
            assert!(!of(other), "{other}");
        }
        assert!(!data_fault(&anyhow::anyhow!("start media tool")));
    }
}
