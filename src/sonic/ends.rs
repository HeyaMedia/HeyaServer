//! The light pass: how the songs begin and end that were analyzed before that
//! was measured. It reads the first and the last minute of a file. New songs
//! get it with their loudness.
use super::{edges, mix};
use crate::{
    background,
    library::{
        inventory::Source,
        volume::{MediaInput, Purpose},
    },
};
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream};
use sqlx::{PgPool, postgres::PgAdvisoryLock};
use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// The scheduled task.
pub(crate) const TASK: &str = "song_edges";
/// A run ends before the next one is due.
const RUN: Duration = Duration::from_secs(55 * 60);
/// Songs between two looks at what else the server does.
const BATCH: i64 = 24;
/// Songs at once. One while somebody plays something.
const WIDTH: usize = 2;
/// Seconds of the beginning, and the least of the end. More than a minute, for
/// a length in the tags that is a little off.
const HEAD: u32 = 62;
const TAIL_MS: i64 = 75_000;

/// Measure songs until none is left, the time is up or the analysis has work.
pub(crate) async fn run(pool: &PgPool) -> Result<i64> {
    let lock = PgAdvisoryLock::new("heya:song-edges");
    let Some(_guard) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok(0);
    };
    let started = Instant::now();
    let mut done = 0;
    // A file that cannot be read gets its next try with the next run.
    let mut after = Uuid::nil();
    while started.elapsed() < RUN && !analyzing(pool).await? {
        let files: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT f.id,f.content_stamp FROM sonic_analysis s
             JOIN library_files f ON f.id=s.file_id
             JOIN libraries l ON l.id=f.library_id AND l.removed_at IS NULL AND l.kind='music'
             WHERE s.file_id>$1 AND s.loudness_blocks IS NOT NULL
               AND f.class='primary' AND f.status='ok' AND NOT f.rescan_needed
               AND NOT EXISTS (SELECT FROM song_edges e WHERE e.file_id=s.file_id AND e.version=$2)
             ORDER BY s.file_id LIMIT $3",
        )
        .bind(after)
        .bind(edges::VERSION)
        .bind(BATCH)
        .fetch_all(pool)
        .await?;
        let Some((last, _)) = files.last() else { break };
        after = *last;
        let plays = crate::http::playing(pool, false).await? > 0;
        let width = if plays { 1 } else { WIDTH };
        let measured: Vec<bool> = stream::iter(files)
            .map(|(file, stamp)| async move {
                match measure(pool, file, &stamp).await {
                    Ok(saved) => saved,
                    Err(error) => {
                        tracing::debug!(%file, error=%format!("{error:#}"), "could not read the ends of a song");
                        false
                    }
                }
            })
            .buffer_unordered(width)
            .collect()
            .await;
        done += measured.into_iter().filter(|saved| *saved).count() as i64;
    }
    if done > 0 {
        let seconds = started.elapsed().as_secs();
        tracing::info!(songs = done, seconds, "measured how songs begin and end");
    }
    Ok(done)
}

/// The analysis reads whole songs and comes first. Who pauses it wants no
/// songs read, so its waiting jobs count then too.
async fn analyzing(pool: &PgPool) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM river_job
             WHERE queue='sonic' AND state IN ('available','running'))",
    )
    .fetch_one(pool)
    .await
}

/// The edges of a song that a player prepares. Without them they are measured
/// for its next answer.
pub(crate) async fn known_or_soon(
    pool: &PgPool,
    file: Uuid,
    stamp: &str,
) -> sqlx::Result<Option<edges::Known>> {
    let known = edges::known(pool, &[file]).await?.remove(&file);
    if known.is_none() {
        soon(pool, file, stamp);
    }
    Ok(known)
}

/// Measure a song that a player prepares, ahead of all others. Nobody waits
/// for it: the next answer has the result.
pub(crate) fn soon(pool: &PgPool, file: Uuid, stamp: &str) {
    static NOW: LazyLock<Mutex<HashSet<Uuid>>> = LazyLock::new(Mutex::default);
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    /// Songs that wait here. A longer list is left to the pass.
    const MOST: usize = 40;
    {
        let mut now = NOW.lock().unwrap_or_else(PoisonError::into_inner);
        if now.len() >= MOST || !now.insert(file) {
            return;
        }
    }
    let (pool, stamp) = (pool.clone(), stamp.to_owned());
    tokio::spawn(background::job(async move {
        let _slot = SLOTS.acquire().await;
        if let Err(error) = measure(&pool, file, &stamp).await {
            tracing::debug!(%file, error=%format!("{error:#}"), "could not read the ends of a song");
        }
        NOW.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&file);
    }));
}

/// False when the file is no longer the one that was asked for, or its loudness
/// is still to be measured, which gives the edges as well.
async fn measure(pool: &PgPool, id: Uuid, stamp: &str) -> Result<bool> {
    let row: Option<(Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT f.duration_ms,f.container FROM library_files f
         JOIN sonic_analysis s ON s.file_id=f.id AND s.loudness_blocks IS NOT NULL
         WHERE f.id=$1 AND f.content_stamp=$2",
    )
    .bind(id)
    .bind(stamp)
    .fetch_optional(pool)
    .await?;
    let Some((length, container)) = row else {
        return Ok(false);
    };
    let source = {
        let mut conn = pool.acquire().await?;
        Source::load(&mut conn, id).await?
    };
    let Some(source) = source.filter(|source| source.stamp == stamp) else {
        return Ok(false);
    };
    let file = source.checked(pool, Purpose::Playback).await?;
    let input = file.input().await?;
    let found = read(&input, length, container.as_deref())
        .await?
        .context("the song does not decode")?;
    let current = source.checked(pool, Purpose::Playback).await?;
    ensure!(current.target() == file.target(), "source changed");
    let mut tx = pool.begin().await?;
    let same: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM library_files WHERE id=$1 AND content_stamp=$2 FOR UPDATE",
    )
    .bind(id)
    .bind(stamp)
    .fetch_optional(&mut *tx)
    .await?;
    if same.is_none() {
        return Ok(false);
    }
    found.save(&mut tx, id).await?;
    tx.commit().await?;
    Ok(true)
}

pub(crate) async fn read(
    input: &MediaInput,
    length: Option<i64>,
    container: Option<&str>,
) -> Result<Option<edges::Edges>> {
    // The end by itself, where a jump into the file is exact. In an MP3 it is
    // a guess, and reading one whole takes little.
    let exact = container.is_some_and(|name| {
        ["flac", "mp4", "ogg", "wav"]
            .iter()
            .any(|kind| name.split(',').any(|n| n == *kind))
    });
    let from = (length.unwrap_or_default() - TAIL_MS) / 100 * 100;
    let mut found = None;
    if exact && from > i64::from(HEAD) * 1000 {
        let from = i32::try_from(from)?;
        if let Some(first) = mix::follow(input, 0, Some(HEAD)).await
            && let Some(last) = mix::follow(input, from, None).await
        {
            found = first.joined(last, from);
        }
        // Before anything is read, a share always says no.
        input.whole()?;
    }
    if found.is_none() {
        found = mix::follow(input, 0, None).await;
    }
    input.whole()?;
    Ok(found)
}
