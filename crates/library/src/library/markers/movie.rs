//! Credits of a movie, read from the picture: the longest nearly black stretch
//! near the end, which is what text rolling over black looks like. Only for
//! files that no chapter and no public service marks.
use super::{CREDITS, Episode, Run, audio, cache::Cache, online};
use crate::library::probe;
use crate::library::volume::{self, Purpose};
use anyhow::{Context, Result, ensure};
use sqlx::PgPool;
use std::{path::Path, time::Instant};
use uuid::Uuid;

use super::super::progress::{self, Phase, Progress, Task, Unit};

/// Share of dark pixels, in percent, that makes a frame part of the credits.
const DARK: u8 = 90;
/// Logos and pictures between credits may interrupt the dark this long.
const GAP_MS: i64 = 30_000;
/// Shorter stretches are dark scenes and fades.
const SHORTEST_MS: i64 = 60_000;
const LONGEST_TAIL_MS: i64 = 900_000;

/// Movie files that need a look, those added or played last first. `$1` is a
/// library or null, `$2` a file or null.
const FILES: &str = "
    SELECT * FROM (SELECT DISTINCT ON (file.id) file.id, file.content_stamp, file.path,
           file.library_path_id, file.duration_ms, 0 AS number, item.title,
           greatest(item.added_at, (SELECT max(progress.last_played_at)
               FROM account_items progress WHERE progress.position_unit IS NOT NULL AND progress.entity_id = item.id)) AS used
    FROM entities item
    JOIN libraries library ON library.id = item.library_id AND library.removed_at IS NULL
    JOIN entity_files link ON link.entity_id = item.id AND link.library_id = library.id
    JOIN library_files file ON file.id = link.file_id AND file.library_id = library.id
    WHERE item.kind = 'movie' AND item.available AND file.class = 'primary' AND file.status = 'ok'
      AND file.duration_ms BETWEEN 1200000 AND 172800000
      AND ($1::uuid IS NULL OR library.id = $1) AND ($2::uuid IS NULL OR file.id = $2)
      AND ($2::uuid IS NOT NULL OR file.markers_detected_stamp IS DISTINCT FROM file.content_stamp)
      AND EXISTS (SELECT FROM file_streams stream
          WHERE stream.file_id = file.id AND stream.source = 'embedded' AND stream.kind = 'video')
      AND NOT EXISTS (SELECT FROM segments mark WHERE mark.owner='file' AND mark.file_id = file.id
          AND (mark.kind = 'chapter' AND lower(btrim(mark.title)) = ANY($3)
            OR mark.kind = 'credits' AND mark.source <> 'local'
               AND mark.detection_signature = file.content_stamp))
    ORDER BY file.id) found ORDER BY used DESC NULLS LAST, id";

#[derive(sqlx::FromRow)]
struct Movie {
    #[sqlx(flatten)]
    file: Episode,
    title: String,
}

async fn movies(
    pool: &PgPool,
    library: Option<Uuid>,
    file: Option<Uuid>,
) -> sqlx::Result<Vec<Movie>> {
    sqlx::query_as(FILES)
        .bind(library)
        .bind(file)
        .bind(CREDITS)
        .fetch_all(pool)
        .await
}

/// Ask the services first, and read the picture only when they have no credits.
/// A time says that the rest has to wait for a service.
pub(super) async fn library(pool: &PgPool, library: Uuid, run: &Run) -> Result<Option<Instant>> {
    let rows = movies(pool, Some(library), None).await?;
    let total = rows.len();
    let (mut failed, mut later) = (false, None);
    for (done, movie) in rows.into_iter().enumerate() {
        let update = Progress::new(Task::DetectMarkers, Some(library), Phase::Detecting)
            .named(&movie.title, None)
            .count(done, total, Unit::Files);
        progress::report(pool, update).await;
        if online::enabled(pool).await? {
            let file = movie.file.id;
            if let Some(until) = online::look(pool, file).await? {
                later = later.max(Some(until));
                continue;
            }
            let known = online::known(pool, &[file]).await?;
            if known.contains_key(&(file, "credits".to_owned())) {
                run.processed(pool, false, false).await?;
                run.online(pool, 1).await?;
                continue;
            }
        }
        // Storage that went away ends the run here, to be taken up again.
        let result = match one(pool, &movie.file).await {
            Err(error) if crate::library::volume::unreachable(&error) => return Err(error),
            result => result,
        };
        run.processed(pool, matches!(result, Ok((_, true))), result.is_err())
            .await?;
        match result {
            Ok((Some(_), _)) => run.detected(pool, 1).await?,
            Ok((None, _)) => {}
            Err(error) => {
                tracing::warn!(target: "heya::library::markers::movie", file_id=%movie.file.id, error=%format!("{error:#}"), "could not read movie picture");
                failed = true;
            }
        }
    }
    // The run that goes on later reads failed files again.
    ensure!(later.is_some() || !failed, "marker_source_unavailable");
    Ok(later)
}

/// Look at one file now, without a job.
pub async fn file(pool: &PgPool, file: Uuid) -> Result<Option<(i64, i64)>> {
    let movie = movies(pool, None, Some(file))
        .await?
        .pop()
        .context("not a movie file, or its credits are already marked")?;
    Ok(one(pool, &movie.file).await?.0)
}

/// Find, keep and publish the credits of one file. The flag says that the
/// answer came from the cache.
async fn one(pool: &PgPool, movie: &Episode) -> Result<(Option<(i64, i64)>, bool)> {
    let volume = volume::for_path(pool, movie.library_path_id, Purpose::Scan).await?;
    let path = Path::new(&movie.path);
    let file = volume.checked(path, &movie.content_stamp).await?;
    let cache = Cache::new(movie);
    let (found, reused) = match cache.load_credits().await {
        Some(found) => (found, true),
        None => {
            let input = file.input().await?;
            let tail = (movie.duration_ms / 4).min(LONGEST_TAIL_MS);
            let start = movie.duration_ms - tail;
            let mut ffmpeg = crate::background::tool("ffmpeg");
            // Key frames are enough, and decoding only those is far faster.
            ffmpeg
                .args(["-nostdin", "-v", "error", "-xerror", "-skip_frame", "nokey"])
                .args(["-protocol_whitelist", input.protocols()])
                .args(["-format_whitelist", probe::FORMATS])
                .args(["-ss", &format!("{:.3}", start as f64 / 1000.), "-i"])
                .arg(&input)
                .args([
                    "-map",
                    "0:V:0",
                    "-an",
                    "-sn",
                    "-dn",
                    "-fps_mode",
                    "passthrough",
                    "-vf",
                ])
                .arg("blackframe=amount=0:threshold=32,metadata=print:file=-")
                .args(["-f", "null", "-"]);
            let report = audio::decode(ffmpeg, input.as_ref()).await;
            input.reached()?;
            let report = report?;
            let frames = frames(&String::from_utf8_lossy(&report), start);
            ensure!(!frames.is_empty(), "missing video");
            ensure!(
                volume.checked(path, &movie.content_stamp).await?.target() == file.target(),
                "source changed"
            );
            let found = credits(&frames, movie.duration_ms);
            cache.save_credits(found).await;
            (found, false)
        }
    };
    publish(pool, movie, found).await?;
    Ok((found, reused))
}

async fn publish(pool: &PgPool, movie: &Episode, found: Option<(i64, i64)>) -> Result<()> {
    let mut tx = pool.begin().await?;
    // A scan may have replaced the file while it was read.
    let current = sqlx::query(
        "UPDATE library_files SET markers_detected_stamp = content_stamp
         WHERE id = $1 AND content_stamp = $2",
    )
    .bind(movie.id)
    .bind(&movie.content_stamp)
    .execute(&mut *tx)
    .await?;
    ensure!(current.rows_affected() == 1, "source changed");
    sqlx::query(
        "DELETE FROM segments WHERE owner='file' AND file_id = $1 AND kind = 'credits' AND source = 'local'",
    )
    .bind(movie.id)
    .execute(&mut *tx)
    .await?;
    if let Some((start, end)) = found {
        sqlx::query(
            "INSERT INTO segments(owner,id,ordinal,source,file_id, kind, start_ms, end_ms, detection_signature)
             VALUES ('file',uuidv7(),0,'local',$1, 'credits', $2, $3, 'blackframe:' || $4)",
        )
        .bind(movie.id)
        .bind(start)
        .bind(end)
        .bind(&movie.content_stamp)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Time and dark share of each frame that the filter printed.
fn frames(report: &str, offset_ms: i64) -> Vec<(i64, u8)> {
    let mut frames = Vec::new();
    let mut time = None;
    for line in report.lines() {
        if let Some((_, text)) = line.split_once("pts_time:") {
            time = text.trim().parse::<f64>().ok();
        } else if let Some(text) = line.strip_prefix("lavfi.blackframe.pblack=")
            && let (Some(time), Ok(dark)) = (time.take(), text.trim().parse())
        {
            frames.push((offset_ms + (time * 1000.).round() as i64, dark));
        }
    }
    frames
}

/// The longest dark stretch. Credits end with the file unless a picture of
/// `GAP_MS` or more follows them, such as a scene after the credits.
fn credits(frames: &[(i64, u8)], duration_ms: i64) -> Option<(i64, i64)> {
    let mut best: Option<(i64, i64)> = None;
    let mut run: Option<(i64, i64)> = None;
    for &(time, dark) in frames {
        if dark < DARK || time > duration_ms {
            continue;
        }
        let current = match run {
            Some((start, last)) if time - last <= GAP_MS => (start, time),
            _ => (time, time),
        };
        run = Some(current);
        if best.is_none_or(|(start, end)| current.1 - current.0 > end - start) {
            best = Some(current);
        }
    }
    let (start, end) = best.filter(|(start, end)| end - start >= SHORTEST_MS)?;
    Some((
        start,
        if duration_ms - end <= GAP_MS {
            duration_ms
        } else {
            end
        },
    ))
}
