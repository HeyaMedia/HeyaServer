//! The light pass: how songs begin and end, and the beats at both ends. It reads
//! a little more than the first and the last minute of a file. New songs get
//! their edges with their loudness, and their beats here.
use super::{beats, edges, inference, mix, models};
use crate::{
    background,
    library::{
        inventory::Source,
        volume::{MediaInput, Purpose},
    },
};
use anyhow::{Context, Result, ensure};
use beats::Sound;
use futures_util::{StreamExt, stream};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::{PgPool, postgres::PgAdvisoryLock};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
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
/// Songs that somebody loves or plays, which a run looks at before all others.
const FIRST: i64 = 20_000;
/// Seconds of the beginning, and the least of the end: as much as the beats
/// need, and a little more for a length in the tags that is a little off.
const HEAD: u32 = beats::WINDOW;
const TAIL_MS: i64 = (beats::WINDOW as i64 + 5) * 1000;

/// Music files without the edges, or without the beats if they are asked for.
macro_rules! missing {
    ($from:literal, $order:literal) => {
        concat!(
            "SELECT f.id,f.content_stamp FROM ",
            $from,
            " JOIN library_files f ON f.id=s.file_id
             JOIN libraries l ON l.id=f.library_id AND l.removed_at IS NULL AND l.kind='music'
             WHERE s.loudness_blocks IS NOT NULL
               AND f.class='primary' AND f.status='ok' AND NOT f.rescan_needed
               AND (NOT EXISTS (SELECT FROM song_edges e
                        WHERE e.file_id=s.file_id AND e.version=$1)
                    OR $2::smallint IS NOT NULL AND NOT EXISTS (SELECT FROM song_beats b
                        WHERE b.file_id=s.file_id AND b.version=$2))
             ORDER BY ",
            $order
        )
    };
}

/// Songs that somebody loves, and then those that are played most.
async fn wanted(pool: &PgPool, finder: bool) -> sqlx::Result<Vec<(Uuid, String)>> {
    let query = concat!(
        "WITH songs AS MATERIALIZED (
             SELECT entity_id,sum(rank) AS rank FROM (
                 SELECT li.entity_id,1000000 AS rank FROM lists l
                     JOIN list_items li ON li.list_id=l.id WHERE l.type IN ('loved','liked')
                 UNION ALL
                 SELECT entity_id,count(*) FROM play_events WHERE kind='track' GROUP BY entity_id
             ) x GROUP BY entity_id
         ), files AS MATERIALIZED (
             SELECT ef.file_id,max(songs.rank) AS rank FROM songs
             JOIN entity_files ef ON ef.entity_id=songs.entity_id GROUP BY ef.file_id
         ) ",
        missing!(
            "files JOIN sonic_analysis s ON s.file_id=files.file_id",
            "files.rank DESC,s.file_id LIMIT $3"
        )
    );
    sqlx::query_as(query)
        .bind(edges::VERSION)
        .bind(finder.then_some(beats::VERSION))
        .bind(FIRST)
        .fetch_all(pool)
        .await
}

/// Measure songs until none is left, the time is up or the analysis has work.
pub(crate) async fn run(pool: &PgPool) -> Result<i64> {
    let lock = PgAdvisoryLock::new("heya:song-edges");
    let Some(_guard) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok(0);
    };
    let started = Instant::now();
    let mut done = 0;
    if analyzing(pool).await? {
        return Ok(0);
    }
    let finder = models::beats().await.is_some();
    let mut first = wanted(pool, finder).await?;
    // A file that cannot be read gets its next try with the next run.
    let mut after = Uuid::nil();
    while started.elapsed() < RUN && !analyzing(pool).await? {
        let files: Vec<(Uuid, String)> = if first.is_empty() {
            let query = missing!(
                "(SELECT * FROM sonic_analysis WHERE file_id>$3) s",
                "s.file_id LIMIT $4"
            );
            let files = sqlx::query_as(query)
                .bind(edges::VERSION)
                .bind(finder.then_some(beats::VERSION))
                .bind(after)
                .bind(BATCH)
                .fetch_all(pool)
                .await?;
            let Some((last, _)) = files.last() else { break };
            after = *last;
            files
        } else {
            first.drain(..first.len().min(BATCH as usize)).collect()
        };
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
        tracing::info!(
            songs = done,
            seconds,
            beats = finder,
            "measured how songs begin and end"
        );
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

/// What is known of the ends of a song.
#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
pub(crate) struct Ends {
    /// How the song begins and ends, where that is measured.
    #[serde(skip_serializing_if = "Option::is_none")]
    edges: Option<edges::Known>,
    /// The beats at both ends. Left out until they are measured, and for songs
    /// without a steady beat.
    #[serde(skip_serializing_if = "Option::is_none")]
    beats: Option<beats::Known>,
}

impl Ends {
    /// Also true for a song without a beat. [`soon`] looks once more.
    pub(crate) fn missing(&self) -> bool {
        self.edges.is_none() || self.beats.is_none()
    }
}

/// What is known of these files. The caller has checked who may play them.
pub(crate) async fn known(pool: &PgPool, files: &[Uuid]) -> sqlx::Result<HashMap<Uuid, Ends>> {
    let (mut edges, mut beats) =
        tokio::try_join!(edges::known(pool, files), beats::known(pool, files))?;
    Ok(files
        .iter()
        .map(|file| {
            let ends = Ends {
                edges: edges.remove(file),
                beats: beats.remove(file),
            };
            (*file, ends)
        })
        .collect())
}

/// The ends of a song that a player prepares. What is missing is measured for
/// its next answer.
pub(crate) async fn known_or_soon(pool: &PgPool, file: Uuid, stamp: &str) -> sqlx::Result<Ends> {
    let known = known(pool, &[file])
        .await?
        .remove(&file)
        .unwrap_or_default();
    if known.missing() {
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
        // A song without beats has a row that says so.
        let wanted = async {
            let finder = models::beats().await.is_some();
            sqlx::query_scalar::<_, bool>(
                "SELECT NOT EXISTS (SELECT FROM song_edges WHERE file_id=$1 AND version=$2)
                     OR $3::smallint IS NOT NULL
                        AND NOT EXISTS (SELECT FROM song_beats WHERE file_id=$1 AND version=$3)",
            )
            .bind(file)
            .bind(edges::VERSION)
            .bind(finder.then_some(beats::VERSION))
            .fetch_one(&pool)
            .await
        };
        if !wanted.await.unwrap_or(false) {
            // Nothing is missing.
        } else if let Err(error) = measure(&pool, file, &stamp).await {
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
    let beats = match models::beats().await {
        Some(dir) => Some(count(dir, &found.edges, found.first, found.last).await?),
        None => None,
    };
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
    found.edges.save(&mut tx, id).await?;
    if let Some(beats) = beats {
        beats::save(&beats, &mut tx, id).await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// The beats of both ends. A song that has none gets an empty answer.
async fn count(
    dir: PathBuf,
    edges: &edges::Edges,
    first: Sound,
    last: Sound,
) -> Result<beats::Beats> {
    let Some(loud) = edges
        .loud()
        .filter(|_| edges.length_ms >= beats::SHORTEST_MS)
    else {
        return Ok(beats::Beats::default());
    };
    background::compute(move || {
        inference::beats(&dir, |nets| beats::read(nets, &first, &last, loud))
    })
    .await?
}

/// Both ends of a song, from one reading.
pub(crate) async fn read(
    input: &MediaInput,
    length: Option<i64>,
    container: Option<&str>,
) -> Result<Option<mix::Part>> {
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
            found = first.edges.joined(last.edges, from).map(|edges| mix::Part {
                edges,
                first: first.first,
                last: last.last,
            });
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
