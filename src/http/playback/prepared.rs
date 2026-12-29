//! Versioned seek boundaries and seek-bar pictures shared by workers and playback.
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tempfile::{NamedTempFile, TempDir};
use tokio::{sync::Mutex, task::spawn_blocking};
use uuid::Uuid;

use super::{Profile, plan, render};
use crate::library::{
    inventory::{Source, facts},
    probe,
    trickplay::{self, Sheets},
    volume::{MediaInput, Purpose},
};

/// The folder with the sheets of one video. Older versions kept `frames`.
const SHEETS: &str = "trickplay";
static LOCKS: [Mutex<()>; 256] = [const { Mutex::const_new(()) }; 256];
static USAGE: std::sync::Mutex<Option<(std::time::SystemTime, u64)>> = std::sync::Mutex::new(None);
/// The stored limit. Zero leaves the environment or the default in charge.
static LIMIT: AtomicU64 = AtomicU64::new(0);
const DEFAULT_LIMIT: u64 = 5 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LimitSource {
    Setting,
    Environment,
    Default,
}

pub fn set_cache_limit(bytes: Option<u64>) {
    LIMIT.store(bytes.unwrap_or(0), Ordering::Relaxed);
}

pub fn cache_limit() -> (u64, LimitSource) {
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
pub struct Removed {
    pub removed_files: u64,
    pub removed_bytes: u64,
    /// Files that stayed because a playback session uses them.
    pub kept_files: u64,
}

/// A generated file in the video cache, or a folder of sheets, by content and
/// kind.
struct Entry {
    path: PathBuf,
    stem: String,
    modified: std::time::SystemTime,
    bytes: u64,
}

impl Entry {
    fn remove(&self) -> std::io::Result<()> {
        if self.path.extension().is_some_and(|e| e == SHEETS) {
            fs::remove_dir_all(&self.path)
        } else {
            fs::remove_file(&self.path)
        }
    }
}

/// The bytes of all files in a folder.
fn size(folder: &Path) -> u64 {
    walkdir::WalkDir::new(folder)
        .into_iter()
        .filter_map(|entry| entry.ok()?.metadata().ok())
        .filter(std::fs::Metadata::is_file)
        .map(|meta| meta.len())
        .sum()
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
        let kind = path.extension().and_then(|e| e.to_str());
        let folder = entry.file_type()?.is_dir();
        if !(folder && kind == Some(SHEETS) || !folder && matches!(kind, Some("frames" | "seek"))) {
            continue;
        }
        let stem = stem.to_owned();
        let meta = entry.metadata()?;
        let bytes = if folder { size(&path) } else { meta.len() };
        files.push(Entry {
            path,
            stem,
            modified: meta.modified()?,
            bytes,
        });
    }
    Ok(files)
}

/// The size and number of files in the video cache.
pub async fn cache_usage() -> Result<(u64, u64)> {
    spawn_blocking(|| {
        let files = entries(&crate::storage::dir("video"))?;
        Ok((files.iter().map(|f| f.bytes).sum(), files.len() as u64))
    })
    .await?
}

/// The names that have preview pictures on disk.
pub async fn preview_names() -> Result<HashSet<String>> {
    spawn_blocking(|| {
        Ok(entries(&crate::storage::dir("video"))?
            .into_iter()
            .filter(|f| f.path.extension().is_some_and(|e| e == SHEETS))
            .map(|f| f.stem)
            .collect())
    })
    .await?
}

// Ask for the first key in the preview index. An unordered EXISTS can
// scan every row in the other queues before it finds a preview.
const PREVIEWS_PENDING: &str =
    "SELECT (SELECT file_id FROM work WHERE queue='previews' ORDER BY file_id LIMIT 1) IS NOT NULL";

/// The seek indexes and previews that were made for no file that a library has.
/// None while the name of a file is still to be worked out.
pub async fn unused(pool: &PgPool) -> Result<Vec<PathBuf>> {
    let files = spawn_blocking(|| entries(&crate::storage::dir("video"))).await??;
    let waits: bool = sqlx::query_scalar(PREVIEWS_PENDING).fetch_one(pool).await?;
    if waits {
        return Ok(Vec::new());
    }
    let mut keep = in_use(pool).await?;
    let stems: Vec<&str> = files.iter().map(|file| file.stem.as_str()).collect();
    let known: Vec<String> =
        sqlx::query_scalar("SELECT name FROM preview_names WHERE name=ANY($1)")
            .bind(&stems)
            .fetch_all(pool)
            .await?;
    keep.extend(known);
    let day = std::time::Duration::from_secs(24 * 60 * 60);
    Ok(files
        .into_iter()
        .filter(|file| !keep.contains(&file.stem))
        .filter(|file| file.modified.elapsed().is_ok_and(|age| age > day))
        .map(|file| file.path)
        .collect())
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
        if keep.contains(&file.stem) || file.remove().is_err() {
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
    let sessions: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT DISTINCT file_id,file_stamp FROM playbacks WHERE expires_at>now()")
            .fetch_all(pool)
            .await?;
    Ok(names(pool, &sessions).await?.into_values().collect())
}

/// Trim the cache to `target` bytes without touching files in use.
pub async fn trim_cache(pool: &PgPool, target: u64) -> Result<Removed> {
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

/// The seek-bar pictures of a file: those beside the video, or Heya's own.
pub async fn sheets_of(pool: &PgPool, id: Uuid) -> Result<Option<Sheets>> {
    if let Some(sheets) = Sheets::find(pool, id).await? {
        return Ok(Some(sheets));
    }
    let known: Option<(String, Option<i64>)> =
        sqlx::query_as("SELECT content_stamp,duration_ms FROM library_files WHERE id=$1")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    let Some((stamp, duration)) = known else {
        return Ok(None);
    };
    let Some(name) = names(pool, &[(id, stamp)]).await?.remove(&id) else {
        return Ok(None);
    };
    let folder = crate::storage::dir("video")
        .join(name)
        .with_extension(SHEETS);
    let duration = duration.unwrap_or_default().max(0) as u64;
    Ok(spawn_blocking(move || Sheets::own(&folder, duration)).await?)
}

/// The sheets that Heya made of a file and still keeps, by their place in the
/// set, such as `320 - 10x10/0.jpg`.
#[cfg(unix)]
pub async fn kept_sheets(pool: &PgPool, id: Uuid, stamp: &str) -> Result<Vec<(String, PathBuf)>> {
    let Some(name) = names(pool, &[(id, stamp.to_owned())]).await?.remove(&id) else {
        return Ok(Vec::new());
    };
    let folder = crate::storage::dir("video")
        .join(name)
        .with_extension(SHEETS);
    let found = spawn_blocking(move || {
        let sheets = Sheets::own(&folder, 0)?;
        sheets
            .paths()
            .map(|path| {
                let place = path.strip_prefix(&folder).ok()?.to_str()?;
                Some((place.to_owned(), path.to_owned()))
            })
            .collect::<Option<Vec<_>>>()
    });
    Ok(found.await?.unwrap_or_default())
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
pub async fn name_due(pool: &PgPool, wait: bool) -> Result<bool> {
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
        "SELECT d.file_id,d.changes,f.content_stamp FROM work d
         JOIN library_files f ON f.id=d.file_id WHERE d.queue='previews' ORDER BY d.id LIMIT $1",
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
        "DELETE FROM work WHERE queue='previews' AND file_id IN (
             SELECT d.file_id FROM work d
             JOIN unnest($1::uuid[],$2::int[]) done(id,changes)
               ON d.file_id=done.id AND d.changes=done.changes WHERE d.queue='previews'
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
pub async fn mark_old_names(pool: &PgPool) -> Result<()> {
    sqlx::query(
        "INSERT INTO work(queue,changes,file_id)
         SELECT 'previews',0,file_id FROM preview_names WHERE format<>$1 ON CONFLICT DO NOTHING",
    )
    .bind(names_format())
    .execute(pool)
    .await?;
    Ok(())
}

/// The format of what is made of a video. A new one makes every file due.
pub const FORMAT: &str = "v1";

/// The rules that give a file its picture name. A new one makes every name due
/// and leaves what is made of the videos.
const NAMES: u32 = 1;

/// What the kept picture names were worked out under.
fn names_format() -> String {
    format!("{FORMAT}:{NAMES}")
}

/// The file itself cannot be prepared, so another attempt would not either.
#[derive(Debug)]
pub struct Unfit;

impl std::fmt::Display for Unfit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the file cannot be prepared")
    }
}

/// Whether a failure says that the data of the file is at fault. Only what a
/// tool says about the data counts: a share, a disk or a tool that fails says
/// something else, and anything unknown counts for them.
pub(super) fn data_fault(error: &anyhow::Error) -> bool {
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

/// The name of an output in the video step.
pub fn kind_of(preview: bool) -> &'static str {
    if preview { "trickplay" } else { "keyframes" }
}

/// Keep that a file is done, for as long as its content is the same.
pub async fn note(
    pool: &PgPool,
    file: Uuid,
    stamp: &str,
    preview: bool,
    outcome: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO steps(family,done_at,file_id,step,stamp,outcome)
         SELECT 'video',now(),id,$2,$3,$4 FROM library_files WHERE id=$1
         ON CONFLICT (file_id,step) WHERE family='video' DO UPDATE
         SET stamp=excluded.stamp,outcome=excluded.outcome,done_at=now()",
    )
    .bind(file)
    .bind(kind_of(preview))
    .bind(format!("{FORMAT}:{stamp}"))
    .bind(outcome)
    .execute(pool)
    .await?;
    if preview && outcome == "made" {
        crate::library::look_again_at_file(pool, file).await?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub struct Video {
    digest: [u8; 32],
    stream: u32,
    duration: u64,
}

impl Video {
    pub fn new(file: Uuid, stamp: &str, stream: u32, duration: u64) -> Self {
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

    /// The seek-bar pictures that Heya made of this video.
    pub async fn sheets(self) -> Option<Sheets> {
        let folder = self.path(SHEETS);
        spawn_blocking(move || Sheets::own(&folder, self.duration))
            .await
            .ok()?
    }
}

/// A new folder beside the cache, so that work does not count as a change of
/// it. What a stopped server left there goes after a day.
pub(super) fn workplace() -> Result<TempDir> {
    let dir = crate::storage::dir("video-making");
    fs::create_dir_all(&dir)?;
    for old in fs::read_dir(&dir)?.flatten() {
        let age = old
            .metadata()
            .and_then(|m| m.modified())
            .map(|t| t.elapsed());
        if matches!(age, Ok(Ok(age)) if age > Duration::from_secs(86_400)) {
            let _ = fs::remove_dir_all(old.path());
        }
    }
    Ok(TempDir::new_in(dir)?)
}

/// Make the seek-bar pictures in the form of Jellyfin. The folder goes
/// when it is dropped.
pub async fn sheets(
    input: &MediaInput,
    video: Video,
    workload: &str,
    budget: Duration,
) -> Result<TempDir> {
    let (program, reshape) = render::stills(workload);
    let made = spawn_blocking(workplace).await??;
    let filter = format!(
        "fps=1/{}:start_time=0:round=up:eof_action=pass,\
         scale='trunc(min({},iw)/2)*2':-2{reshape},tile={GRID}x{GRID}",
        trickplay::SECONDS,
        trickplay::WIDTH,
        GRID = trickplay::GRID,
    );
    let mut cmd = crate::background::tool(program);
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
        "-fps_mode",
        "passthrough",
        "-q:v",
        "5",
        "-c:v",
        "mjpeg",
        "-threads",
        "1",
        "-f",
        "image2",
        "-start_number",
        "0",
        "%d.jpg",
    ])
    .current_dir(made.path());
    probe::output_or_reason(cmd, 1 << 10, budget)
        .await
        .context("no preview pictures")?;
    let (folder, duration) = (made.path().to_owned(), video.duration);
    spawn_blocking(move || trickplay::settle(&folder, duration)).await??;
    Ok(made)
}

pub async fn prepare(pool: &PgPool, id: Uuid, stamp: &str, preview: bool) -> Result<()> {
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
    // Ready-made pictures beside the video spare reading all of it.
    if preview && Sheets::find(pool, id).await?.is_some() {
        return note(pool, id, stamp, preview, "made").await;
    }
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
    if preview && video.sheets().await.is_some() || !preview && video.stored().await.is_some() {
        return note(pool, id, stamp, preview, "made").await;
    }
    let input = file.input().await?;
    let made = if preview {
        sheets(&input, video, &plan.workload, budget)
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
        Some(made) => {
            let current = source.checked(pool, Purpose::Scan).await?;
            ensure!(current.target() == file.target(), "source changed");
            // Somebody who plays a video gets its pictures. Work ahead must
            // not push out what it has just made.
            let played: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT FROM playbacks WHERE file_id=$1)")
                    .bind(id)
                    .fetch_one(pool)
                    .await?;
            if !keep_sheets(video.path(SHEETS), made, played).await? {
                tracing::warn!("the video cache is full, so no more pictures are made ahead");
                return Ok(());
            }
        }
        // Boundaries that could not be kept are only good for one playback.
        None if video.stored().await.is_none() => return Ok(()),
        None => {}
    }
    note(pool, id, stamp, preview, "made").await
}

async fn save(path: PathBuf, data: Vec<u8>) -> Result<()> {
    spawn_blocking(move || {
        let bytes = data.len() as u64;
        put(&path, bytes, true, |dir| {
            let mut tmp = NamedTempFile::new_in(dir)?;
            tmp.write_all(&data)?;
            tmp.persist(&path)?;
            Ok(())
        })
        .map(|_| ())
    })
    .await?
}

/// Move new sheets to their place. `false` when they do not fit and nothing
/// may go for them.
async fn keep_sheets(path: PathBuf, made: TempDir, make_room: bool) -> Result<bool> {
    spawn_blocking(move || {
        let bytes = size(made.path());
        put(&path, bytes, make_room, |_| {
            if path.exists() {
                fs::remove_dir_all(&path)?;
            }
            // The place is taken by the rename, so nothing is left to remove.
            fs::rename(made.keep(), &path)?;
            Ok(())
        })
    })
    .await?
}

/// Whether work ahead still has room for pictures.
pub async fn room_ahead() -> Result<bool> {
    let (used, _) = cache_usage().await?;
    let limit = cache_limit().0;
    Ok(used < limit - limit / 20)
}

/// Add something of this size to the cache. The oldest go when it is full, if
/// they may. Otherwise it is not added.
fn put(
    path: &Path,
    bytes: u64,
    room: bool,
    write: impl FnOnce(&Path) -> Result<()>,
) -> Result<bool> {
    let dir = path.parent().context("missing cache directory")?;
    fs::create_dir_all(dir)?;
    let max = cache_limit().0;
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
        _ => {
            let Some(total) = make_room(dir, path, max, bytes, room)? else {
                return Ok(false);
            };
            total
        }
    };
    write(dir)?;
    *usage = Some((dir.metadata()?.modified()?, total));
    Ok(true)
}

/// The size of the cache with the new entry. `None` when it does not fit and
/// nothing may go.
fn make_room(dir: &Path, path: &Path, max: u64, bytes: u64, room: bool) -> Result<Option<u64>> {
    let mut files = entries(dir)?;
    files.retain(|file| file.path != path);
    let mut total = bytes + files.iter().map(|file| file.bytes).sum::<u64>();
    if total > max {
        if !room {
            return Ok(None);
        }
        // Leave headroom so the next batch avoids another directory walk.
        files.sort_unstable_by(|a, b| (a.modified, &a.path).cmp(&(b.modified, &b.path)));
        for file in files {
            if total <= max - max / 20 {
                break;
            }
            file.remove()?;
            total -= file.bytes;
        }
    }
    Ok(Some(total))
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn preview_check_skips_other_queues() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("preview_check").await;
        crate::db::migrate(&pool).await?;
        sqlx::raw_sql(
            "INSERT INTO work(queue,album_id)
               SELECT 'labels',uuidv7() FROM generate_series(1,20000);",
        )
        .execute(&pool)
        .await?;
        assert!(
            !sqlx::query_scalar::<_, bool>(PREVIEWS_PENDING)
                .fetch_one(&pool)
                .await?
        );
        sqlx::raw_sql(
            "INSERT INTO libraries(id,name,kind) VALUES(md5('l')::uuid,'video','movies');
             INSERT INTO library_paths(id,library_id,path) VALUES(md5('p')::uuid,md5('l')::uuid,'/example');
             INSERT INTO library_files(id,library_id,library_path_id,path,class,size_bytes,modified_at,content_stamp,probed_at)
               SELECT uuidv7(),md5('l')::uuid,md5('p')::uuid,n::text,'primary',1,now(),'stamp',now()
               FROM generate_series(1,1000) n;
             ANALYZE work;",
        )
        .execute(&pool)
        .await?;
        assert!(
            sqlx::query_scalar::<_, bool>(PREVIEWS_PENDING)
                .fetch_one(&pool)
                .await?
        );
        let plan: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {PREVIEWS_PENDING}"
        )))
        .fetch_one(&pool)
        .await?;
        let root = &plan[0]["Plan"];
        let blocks = root["Shared Hit Blocks"].as_u64().unwrap()
            + root["Shared Read Blocks"].as_u64().unwrap();
        assert!(blocks < 50, "preview check visited {blocks} blocks: {plan}");
        Ok(())
    }

    #[test]
    fn work_ahead_never_pushes_out_what_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("a".repeat(64)).with_extension(SHEETS);
        fs::create_dir_all(old.join("320 - 10x10")).unwrap();
        fs::write(old.join("320 - 10x10/0.jpg"), [0; 90]).unwrap();
        let new = dir.path().join("b".repeat(64)).with_extension(SHEETS);
        assert_eq!(make_room(dir.path(), &new, 100, 20, false).unwrap(), None);
        assert!(old.exists());
        assert_eq!(
            make_room(dir.path(), &new, 100, 10, false).unwrap(),
            Some(100)
        );
        // For somebody who plays, the oldest go as a whole.
        assert_eq!(
            make_room(dir.path(), &new, 100, 20, true).unwrap(),
            Some(20)
        );
        assert!(!old.exists());
    }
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
