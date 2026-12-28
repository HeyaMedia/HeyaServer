//! The light pass: how songs begin and end, and the beats at both ends. It reads
//! a little more than the first and the last minute of a file. New songs get
//! both right behind their analysis. This finds them for all others.
use super::{beats, edges, inference, mix, models};
use crate::{
    background,
    jobs::settings,
    library::{
        inventory::Source,
        volume::{File, MediaInput, Purpose},
    },
};
use anyhow::{Context, Result, ensure};
use beats::Sound;
use futures_util::{StreamExt, stream::FuturesUnordered};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::{PgPool, postgres::PgAdvisoryLock};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        LazyLock, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

/// The scheduled task.
pub(crate) const TASK: &str = "song_edges";
/// A run ends before the next one is due.
const RUN: Duration = Duration::from_secs(55 * 60);
/// Songs between two looks at what else the server does.
const BATCH: i64 = 24;
/// Songs at once while somebody plays something. Else as many as the analysis
/// takes, and [`background::turn`] lets fewer read when the machine is busy.
const GIVING_WAY: usize = 2;
/// Songs that somebody loves or plays, which a run looks at before all others.
const FIRST: i64 = 20_000;
/// Seconds of the beginning, and the least of the end: as much as the beats
/// need, and a little more for a length in the tags that is a little off.
const HEAD: u32 = beats::WINDOW;
const TAIL_MS: i64 = (beats::WINDOW as i64 + 5) * 1000;

/// The last run left no song that it can measure.
static THROUGH: AtomicBool = AtomicBool::new(false);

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
    let mut waiting: VecDeque<(Uuid, String)> = VecDeque::new();
    let mut running = FuturesUnordered::new();
    let (mut open, mut width) = (true, GIVING_WAY);
    loop {
        if open && waiting.is_empty() {
            if started.elapsed() >= RUN || analyzing(pool).await? {
                open = false;
            } else if first.is_empty() {
                let query = missing!(
                    "(SELECT * FROM sonic_analysis WHERE file_id>$3) s",
                    "s.file_id LIMIT $4"
                );
                waiting = sqlx::query_as(query)
                    .bind(edges::VERSION)
                    .bind(finder.then_some(beats::VERSION))
                    .bind(after)
                    .bind(BATCH)
                    .fetch_all(pool)
                    .await?
                    .into();
                match waiting.back() {
                    Some((last, _)) => after = *last,
                    None => {
                        THROUGH.store(true, Ordering::Relaxed);
                        open = false;
                    }
                }
            } else {
                waiting = first.drain(..first.len().min(BATCH as usize)).collect();
            }
            width = if crate::http::playing(pool, false).await? > 0 {
                GIVING_WAY
            } else {
                settings::load(pool).await?.sonic_tracks.max(GIVING_WAY)
            };
        }
        // The next song begins when one is through, and not when all of them are.
        while running.len() < width
            && let Some((file, stamp)) = waiting.pop_front()
        {
            running.push(async move {
                match measure(pool, file, &stamp).await {
                    Ok(saved) => saved,
                    Err(error) => {
                        tracing::debug!(%file, error=%format!("{error:#}"), "could not read the ends of a song");
                        false
                    }
                }
            });
        }
        match running.next().await {
            Some(saved) => done += i64::from(saved),
            None if open => {}
            None => break,
        }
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
/// songs read, by this neither.
async fn analyzing(pool: &PgPool) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM river_queue WHERE name='sonic' AND paused_at IS NOT NULL)
             OR EXISTS(SELECT FROM river_job
                 WHERE queue='sonic' AND state IN ('available','running'))",
    )
    .fetch_one(pool)
    .await
}

/// How far the beats of the songs are.
#[derive(Serialize, JsonSchema)]
#[schemars(rename = "BeatsProgress")]
pub(crate) struct Progress {
    /// Songs that can have beats: they can be read and take 90 seconds or longer.
    tracks: i64,
    /// Of these, the songs that were looked at.
    measured: i64,
    /// Of these, the songs with a steady beat at one end at least, which a DJ
    /// mix can use.
    steady: i64,
    /// The pace of the last hour. Null when nothing was measured in it.
    per_hour: Option<i64>,
    state: State,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "BeatsState")]
enum State {
    /// Songs without beats are looked at now.
    Running,
    /// The analysis of songs goes first, or the next hourly run begins soon.
    Waiting,
    /// Music analysis is paused.
    Paused,
    /// The task is switched off, or the model is missing.
    Off,
    /// No song is left that can be measured.
    Done,
}

/// The counts may be a minute old.
pub(crate) async fn progress(pool: &PgPool, installed: bool) -> Result<Progress> {
    let counts = super::tallies(pool).await?;
    let sum = |of: fn(&super::Tally) -> i64| counts.iter().map(of).sum::<i64>();
    let (tracks, measured) = (sum(|one| one.long), sum(|one| one.measured));
    let steady = sum(|one| one.steady);
    // Less than five minutes say little about an hour.
    let per_hour: Option<i64> = sqlx::query_scalar(
        "SELECT CASE WHEN count(*)>0 THEN (count(*)*3600
             /greatest(300,extract(epoch FROM now()-min(measured_at))))::bigint END
         FROM song_beats WHERE measured_at>now()-interval '1 hour'",
    )
    .fetch_one(pool)
    .await?;
    let (enabled, paused, running): (bool, bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT FROM config
                 WHERE account_id IS NULL AND key='edges_enabled' AND value='true'),
             EXISTS(SELECT FROM river_queue WHERE name='sonic' AND paused_at IS NOT NULL),
             EXISTS(SELECT FROM river_job
                 WHERE kind='maintenance' AND state='running' AND args->>'name'=$1)",
    )
    .bind(TASK)
    .fetch_one(pool)
    .await?;
    let state = if !enabled || !installed {
        State::Off
    } else if paused {
        State::Paused
    } else if measured >= tracks || THROUGH.load(Ordering::Relaxed) {
        State::Done
    } else if running && !analyzing(pool).await? {
        State::Running
    } else {
        State::Waiting
    };
    Ok(Progress {
        tracks,
        measured,
        steady,
        per_hour,
        state,
    })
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
    /// How the song begins and ends, as the shared mixer reads it.
    pub(crate) fn ramp(&self) -> Option<heya_audio::ramp::Ramp> {
        heya_audio::ramp::Ramp::new(&self.edges.as_ref()?.for_mixing())
    }

    /// Its beats, as the shared mixer reads them.
    pub(crate) fn mixing_beats(&self) -> Option<heya_audio::mix::Ends> {
        let beats = self.beats.as_ref()?.for_mixing();
        Some(heya_audio::mix::Ends::new(&beats))
    }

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
        if !lacking(&pool, file).await.unwrap_or(false) {
            // Nothing is missing.
        } else if let Err(error) = measure(&pool, file, &stamp).await {
            tracing::debug!(%file, error=%format!("{error:#}"), "could not read the ends of a song");
        }
        NOW.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&file);
    }));
}

/// Whether edges or beats are still to be found. A song without beats has a row
/// that says so.
async fn lacking(pool: &PgPool, file: Uuid) -> sqlx::Result<bool> {
    let finder = models::beats().await.is_some();
    sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM song_edges WHERE file_id=$1 AND version=$2)
             OR $3::smallint IS NOT NULL
                AND NOT EXISTS (SELECT FROM song_beats WHERE file_id=$1 AND version=$3)",
    )
    .bind(file)
    .bind(edges::VERSION)
    .bind(finder.then_some(beats::VERSION))
    .fetch_one(pool)
    .await
}

/// Right behind the analysis of a song, from the file that it has open. While
/// other songs wait for theirs, `run` does it later: the beats take longer. The
/// analysis is saved and stays good when this fails.
pub(super) async fn behind(
    pool: &PgPool,
    id: Uuid,
    source: &Source,
    file: &File,
    input: &MediaInput,
) -> Result<()> {
    let wanted: Option<(Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT f.duration_ms,f.container FROM library_files f
         JOIN sonic_analysis s ON s.file_id=f.id AND s.loudness_blocks IS NOT NULL
         WHERE f.id=$1 AND EXISTS (SELECT FROM config
             WHERE account_id IS NULL AND key='edges_enabled' AND value='true')
           AND NOT EXISTS (SELECT FROM river_job WHERE queue='sonic' AND state='available')",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    if let Some((length, container)) = wanted
        && lacking(pool, id).await?
    {
        keep(pool, id, source, file, input, length, container.as_deref()).await?;
    }
    Ok(())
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
    keep(
        pool,
        id,
        &source,
        &file,
        &input,
        length,
        container.as_deref(),
    )
    .await
}

/// Measure both ends and save them, if the file is still the same.
async fn keep(
    pool: &PgPool,
    id: Uuid,
    source: &Source,
    file: &File,
    input: &MediaInput,
    length: Option<i64>,
    container: Option<&str>,
) -> Result<bool> {
    let found = read(input, length, container)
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
    .bind(&source.stamp)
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
