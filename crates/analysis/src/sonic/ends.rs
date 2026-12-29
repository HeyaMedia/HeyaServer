//! The steps that read a little more than the first and the last minute of a
//! file: how songs begin and end, and the beats at both ends. New songs get them
//! with their analysis, from the same reading. A pass does them for all others.
use super::{
    beats, edges, inference, mix, models,
    steps::{self, ALL, BEATS, Due, EDGES, Sound, State as Ended, Step},
};
use crate::{
    background,
    library::{
        inventory::Source,
        volume::{self, File, MediaInput, Purpose},
    },
    settings,
};
use anyhow::{Context, Result, ensure};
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
use tokio::sync::Notify;
use uuid::Uuid;

/// The scheduled task. It looks for new songs once all others are through.
pub const TASK: &str = "song_edges";
/// The time between two looks at what else the server does.
const LOOK: Duration = Duration::from_secs(20);
/// Songs in one question for what they lack.
const PAGE: usize = 1000;
/// Songs in a row whose storage is away until a pass leaves their library out.
const AWAY: usize = 5;
/// Songs at once while somebody plays something. Else as many as the analysis
/// takes, and [`background::turn`] lets fewer read when the machine is busy.
const GIVING_WAY: usize = 2;
/// Songs that somebody loves or plays, which a pass looks at before all others.
const FIRST: i64 = 20_000;
/// Seconds of the beginning, and the least of the end: as much as the beats
/// need, and a little more for a length in the tags that is a little off.
const HEAD: u32 = beats::WINDOW;
const TAIL_MS: i64 = (beats::WINDOW as i64 + 5) * 1000;

/// No song is left that can be measured.
static THROUGH: AtomicBool = AtomicBool::new(false);
/// The scheduled task looks for new songs with it.
static WAKE: Notify = Notify::const_new();

/// Songs that somebody loves, and then those that are played most.
async fn wanted(pool: &PgPool) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "WITH songs AS MATERIALIZED (
             SELECT entity_id,sum(rank) AS rank FROM (
                 SELECT li.entity_id,1000000 AS rank FROM lists l
                     JOIN list_items li ON l.origin='saved' AND li.origin='saved' AND li.list_id=l.id WHERE l.type IN ('loved','liked')
                 UNION ALL
                 SELECT entity_id,count(*) FROM play_events WHERE kind='track' GROUP BY entity_id
             ) x GROUP BY entity_id
         )
         SELECT ef.file_id FROM songs JOIN entity_files ef ON ef.entity_id=songs.entity_id
         GROUP BY ef.file_id ORDER BY max(songs.rank) DESC,ef.file_id LIMIT $1",
    )
    .bind(FIRST)
    .fetch_all(pool)
    .await
}

/// The steps that read only the ends of a song and that are switched on.
async fn switched_on(pool: &PgPool) -> Result<Vec<&'static Step>> {
    let enabled: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM config
             WHERE account_id IS NULL AND key='edges_enabled' AND value='true')",
    )
    .fetch_one(pool)
    .await?;
    Ok(if enabled {
        measurable().await
    } else {
        Vec::new()
    })
}

/// Without its model there are no beats to look for.
async fn measurable() -> Vec<&'static Step> {
    let finder = models::beats().await.is_some();
    let ends = ALL.into_iter().filter(|step| step.sound == Sound::Ends);
    ends.filter(|step| finder || !step.is(&BEATS)).collect()
}

/// Look for new songs now.
pub fn wake() {
    WAKE.notify_one();
}

/// Do for each song what the list says that it lacks, for as long as the server
/// runs. The analysis does all steps of a song from one reading, so this is for
/// songs from before a step, and reads only their ends.
pub async fn maintain(pool: &PgPool) -> Result<()> {
    /// The pause while something else goes first, or the storage is away.
    const HELD: Duration = Duration::from_secs(30);
    // A pass that something held up goes on where it was.
    let mut from = Uuid::nil();
    loop {
        let run = async {
            steps::fill(pool).await?;
            pass(pool, &mut from).await
        };
        let through = run.await.unwrap_or_else(|error| {
            tracing::warn!(target: "heya::sonic::ends", error=%format!("{error:#}"), "could not go on with the steps of songs");
            false
        });
        if through {
            from = Uuid::nil();
            WAKE.notified().await;
            THROUGH.store(false, Ordering::Relaxed);
        } else {
            tokio::time::sleep(crate::runtime::pass_interval(HELD)).await;
        }
    }
}

/// The songs of a pass: first those that people love or play, and then all.
struct Line {
    first: VecDeque<Uuid>,
    after: Uuid,
}

impl Line {
    /// The next songs that lack a step. None behind the last song. A page is
    /// small, so that no question reads all songs.
    async fn next(&mut self, pool: &PgPool, steps: &[&Step]) -> Result<Option<Vec<Due>>> {
        let files: Vec<Uuid> = if self.first.is_empty() {
            let page: Vec<Uuid> = sqlx::query_scalar(
                "SELECT id FROM library_files WHERE class='primary' AND status<>'missing' AND id>$1
                 ORDER BY id LIMIT $2",
            )
            .bind(self.after)
            .bind(PAGE as i64)
            .fetch_all(pool)
            .await?;
            let Some(last) = page.last() else {
                return Ok(None);
            };
            self.after = *last;
            page
        } else {
            self.first.drain(..self.first.len().min(PAGE)).collect()
        };
        Ok(Some(steps::due(pool, &files, steps).await?))
    }
}

/// Measure songs until none is left, which is true, or until something else
/// goes first.
async fn pass(pool: &PgPool, from: &mut Uuid) -> Result<bool> {
    let lock = PgAdvisoryLock::new("heya:song-edges");
    let Some(_guard) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok(false);
    };
    let steps = switched_on(pool).await?;
    if steps.is_empty() || analyzing(pool).await? {
        return Ok(false);
    }
    let started = Instant::now();
    let mut done = 0;
    // How many songs in a row failed for each library whose storage is away.
    let mut away: HashMap<Uuid, usize> = HashMap::new();
    let mut line = Line {
        first: wanted(pool).await?.into(),
        after: *from,
    };
    let mut waiting: VecDeque<Due> = VecDeque::new();
    let mut running = FuturesUnordered::new();
    let (mut open, mut through, mut width) = (true, false, GIVING_WAY);
    let mut looked: Option<Instant> = None;
    loop {
        if open && looked.is_none_or(|at| at.elapsed() >= LOOK) {
            looked = Some(Instant::now());
            open = !analyzing(pool).await? && !switched_on(pool).await?.is_empty();
            width = if heya_server_media::http::playing(pool, false).await? > 0 {
                GIVING_WAY
            } else {
                settings::load(pool).await?.sonic_tracks.max(GIVING_WAY)
            };
        }
        if open && waiting.is_empty() {
            *from = line.after;
            match line.next(pool, &steps).await? {
                Some(files) => waiting = files.into(),
                None => (open, through) = (false, true),
            }
        }
        // The next song begins when one is through, and not when all of them are.
        while open
            && running.len() < width
            && let Some(song) = waiting.pop_front()
        {
            // Storage that is away would fail for every song.
            if away.get(&song.library).is_none_or(|songs| *songs < AWAY) {
                let library = song.library;
                running
                    .push(async move { (library, measured(pool, song.file, &song.stamp).await) });
            }
        }
        match running.next().await {
            Some((library, Some(saved))) => {
                away.remove(&library);
                done += i64::from(saved);
            }
            Some((library, None)) => *away.entry(library).or_default() += 1,
            None if open => {}
            None => break,
        }
    }
    if done > 0 {
        let seconds = started.elapsed().as_secs();
        tracing::info!(target: "heya::sonic::ends", songs = done, seconds, "measured how songs begin and end");
    }
    if through {
        THROUGH.store(away.is_empty(), Ordering::Relaxed);
    }
    Ok(through)
}

/// Whether a song was saved. None when its storage is away. A failure of the
/// song itself is noted, and it gets its next try later.
async fn measured(pool: &PgPool, file: Uuid, stamp: &str) -> Option<bool> {
    let error = match measure(pool, file, stamp).await {
        Ok(saved) => return Some(saved),
        Err(error) => error,
    };
    tracing::debug!(target: "heya::sonic::ends", %file, error=%format!("{error:#}"), "could not read the ends of a song");
    if volume::unreachable(&error) {
        return None;
    }
    let steps = measurable().await;
    if let Err(error) = steps::failed(pool, file, stamp, &steps, &error).await {
        tracing::warn!(target: "heya::sonic::ends", %error, "could not note a song that failed");
    }
    Some(false)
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
pub struct Progress {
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
    /// The analysis of songs goes first.
    Waiting,
    /// Music analysis is paused.
    Paused,
    /// The task is switched off, or the model is missing.
    Off,
    /// No song is left that can be measured.
    Done,
}

/// The counts may be a minute old.
pub async fn progress(pool: &PgPool, installed: bool) -> Result<Progress> {
    let count = steps::counts::sum(&steps::counts::all(pool).await?, &BEATS);
    let (enabled, paused, working): (bool, bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT FROM config
                 WHERE account_id IS NULL AND key='edges_enabled' AND value='true'),
             EXISTS(SELECT FROM river_queue WHERE name='sonic' AND paused_at IS NOT NULL),
             EXISTS(SELECT FROM file_steps WHERE done_at>now()-interval '2 minutes' AND step=$1)",
    )
    .bind(BEATS.name)
    .fetch_one(pool)
    .await?;
    let state = if !enabled || !installed {
        State::Off
    } else if paused {
        State::Paused
    } else if count.missing + count.old + count.unknown == 0 || THROUGH.load(Ordering::Relaxed) {
        State::Done
    } else if working {
        State::Running
    } else {
        State::Waiting
    };
    Ok(Progress {
        tracks: count.able(),
        measured: count.measured(),
        steady: count.done,
        per_hour: steps::counts::pace(pool, &BEATS).await?,
        state,
    })
}

/// What is known of the ends of a song.
#[derive(Clone, Debug, Default, Serialize, JsonSchema)]
pub struct Ends {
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
    pub fn ramp(&self) -> Option<heya_audio::ramp::Ramp> {
        heya_audio::ramp::Ramp::new(&self.edges.as_ref()?.for_mixing())
    }

    /// Its beats, as the shared mixer reads them.
    pub fn mixing_beats(&self) -> Option<heya_audio::mix::Ends> {
        let beats = self.beats.as_ref()?.for_mixing();
        Some(heya_audio::mix::Ends::new(&beats))
    }

    /// Also true for a song without a beat. [`soon`] looks once more.
    pub fn missing(&self) -> bool {
        self.edges.is_none() || self.beats.is_none()
    }
}

/// What is known of these files. The caller has checked who may play them.
pub async fn known(pool: &PgPool, files: &[Uuid]) -> sqlx::Result<HashMap<Uuid, Ends>> {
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
pub async fn known_or_soon(pool: &PgPool, file: Uuid, stamp: &str) -> sqlx::Result<Ends> {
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
pub fn soon(pool: &PgPool, file: Uuid, stamp: &str) {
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
        let lacks = steps::due(&pool, &[file], &measurable().await).await;
        if lacks.is_ok_and(|found| !found.is_empty()) {
            measured(&pool, file, &stamp).await;
        }
        NOW.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&file);
    }));
}

/// With the analysis of a song, from the file that it has open. The analysis is
/// saved and stays good when this fails.
pub(super) async fn behind(
    pool: &PgPool,
    id: Uuid,
    source: &Source,
    file: &File,
    input: &MediaInput,
) -> Result<()> {
    let steps = switched_on(pool).await?;
    if steps::due(pool, &[id], &steps).await?.is_empty() {
        return Ok(());
    }
    let Some((length, container)) = about(pool, id, &source.stamp).await? else {
        return Ok(());
    };
    let saved = keep(pool, id, source, file, input, length, container.as_deref()).await;
    if let Err(error) = &saved {
        steps::failed(pool, id, &source.stamp, &steps, error).await?;
    }
    saved.map(|_| ())
}

/// The length and the container of a file that is still the same.
async fn about(
    pool: &PgPool,
    id: Uuid,
    stamp: &str,
) -> sqlx::Result<Option<(Option<i64>, Option<String>)>> {
    sqlx::query_as(
        "SELECT duration_ms,container FROM library_files WHERE id=$1 AND content_stamp=$2",
    )
    .bind(id)
    .bind(stamp)
    .fetch_optional(pool)
    .await
}

/// False when the file is no longer the one that was asked for.
async fn measure(pool: &PgPool, id: Uuid, stamp: &str) -> Result<bool> {
    let Some((length, container)) = about(pool, id, stamp).await? else {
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
    let mut ended = vec![(&EDGES, Ended::Done)];
    if let Some(beats) = beats {
        beats::save(&beats, &mut tx, id).await?;
        let state = if beats.start.is_some() || beats.end.is_some() {
            Ended::Done
        } else if found.edges.length_ms < beats::SHORTEST_MS {
            Ended::Unfit
        } else {
            Ended::Nothing
        };
        ended.push((&BEATS, state));
    }
    steps::note(&mut tx, id, &ended).await?;
    tx.commit().await?;
    Ok(true)
}

/// The beats of both ends. A song that has none gets an empty answer.
async fn count(
    dir: PathBuf,
    edges: &edges::Edges,
    first: beats::Sound,
    last: beats::Sound,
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
pub async fn read(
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
