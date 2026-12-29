//! How many songs have which step, for the pages. One question counts them all.
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::Result;
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use super::{ALL, Place, State, Step, find};

/// The songs of one library, and of one step in it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Count {
    /// Songs with the wanted version, by how it ended.
    pub done: i64,
    pub nothing: i64,
    pub unfit: i64,
    pub failed: i64,
    pub waiting: i64,
    /// Songs with another version.
    pub old: i64,
    /// Songs without the step.
    pub missing: i64,
    /// Songs that the list does not have yet, while it is filled for the first
    /// time.
    pub unknown: i64,
}

impl Count {
    fn add(&mut self, other: &Self) {
        self.done += other.done;
        self.nothing += other.nothing;
        self.unfit += other.unfit;
        self.failed += other.failed;
        self.waiting += other.waiting;
        self.old += other.old;
        self.missing += other.missing;
        self.unknown += other.unknown;
    }

    /// Songs that were looked at and can be.
    pub fn measured(&self) -> i64 {
        self.done + self.nothing
    }

    /// Songs that can have the step.
    pub fn able(&self) -> i64 {
        self.measured() + self.failed + self.waiting + self.old + self.missing + self.unknown
    }
}

#[derive(Clone, Debug, Default)]
pub struct Library {
    pub id: Uuid,
    failed_songs: i64,
    steps: BTreeMap<&'static str, Count>,
    /// The mean time of an analysis, and the file that was analyzed last.
    pub mean_ms: Option<f64>,
    pub latest: Option<Uuid>,
}

impl Library {
    pub fn of(&self, step: &Step) -> Count {
        self.steps.get(step.name).copied().unwrap_or_default()
    }

    /// Songs that have both models.
    pub fn analyzed(&self) -> i64 {
        self.of(&super::STYLES)
            .measured()
            .min(self.of(&super::CLAP).measured())
    }
}

pub fn sum(libraries: &[Library], step: &Step) -> Count {
    let mut all = Count::default();
    for library in libraries {
        all.add(&library.of(step));
    }
    all
}

async fn count(pool: &PgPool) -> Result<Vec<Library>> {
    let filled = super::filled_to(pool).await?;
    let (names, versions) = super::wanted(&ALL);
    let mut tx = super::super::whole_library(pool).await?;
    // `beyond` is a song that the first filling has not reached.
    let songs: Vec<(Uuid, bool, i64)> = sqlx::query_as(concat!(
        "SELECT f.library_id,f.file_id>$1 AS beyond,count(*) FROM (",
        eligible_files!(),
        ") f GROUP BY 1,2",
    ))
    .bind(filled)
    .fetch_all(&mut *tx)
    .await?;
    // There are only a few groups per library. Hash them instead of sorting
    // a row for every measurement of every song on disk.
    sqlx::query("SET LOCAL enable_sort = off")
        .execute(&mut *tx)
        .await?;
    // Collect only failures while counting. One song can fail several measurements.
    type Totals = (Uuid, bool, String, String, bool, i64, Option<Vec<Uuid>>);
    let rows: Vec<Totals> = sqlx::query_as(concat!(
        "SELECT f.library_id,f.file_id>$1 AS beyond,d.step,d.state,d.version<>w.version AS old,
             count(*), array_agg(f.file_id) FILTER (WHERE d.state='failed' AND d.version=w.version)
         FROM (",
        eligible_files!(),
        ") f JOIN file_steps d ON d.file_id=f.file_id AND d.stamp=f.content_stamp
         JOIN unnest($2::text[],$3::text[]) w(step,version) ON w.step=d.step
         GROUP BY 1,2,3,4,5",
    ))
    .bind(filled)
    .bind(names)
    .bind(versions)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query("SET LOCAL enable_sort = DEFAULT")
        .execute(&mut *tx)
        .await?;
    let times: Vec<(Uuid, Option<f64>, Option<Uuid>)> = sqlx::query_as(
        "SELECT f.library_id,avg(p.elapsed_ms)::float8,
             (array_agg(p.file_id ORDER BY p.analyzed_at DESC,p.file_id))[1]
         FROM (SELECT file_id,elapsed_ms,analyzed_at FROM sonic_analysis
             WHERE elapsed_ms IS NOT NULL OFFSET 0) p
         JOIN library_files f ON f.id=p.file_id AND f.status='ok' GROUP BY 1",
    )
    .fetch_all(&mut *tx)
    .await?;
    drop(tx);
    let mut found: BTreeMap<Uuid, Library> = BTreeMap::new();
    for (id, beyond, songs) in songs {
        let library = found.entry(id).or_default();
        library.id = id;
        for step in ALL {
            let count = library.steps.entry(step.name).or_default();
            if beyond {
                count.unknown += songs;
            } else {
                count.missing += songs;
            }
        }
    }
    let mut failed = std::collections::HashSet::new();
    for (id, beyond, step, state, old, songs, files) in rows {
        let (Some(library), Some(step)) = (found.get_mut(&id), find(&step)) else {
            continue;
        };
        if let Some(files) = files {
            library.failed_songs += files
                .into_iter()
                .filter(|file| failed.insert(*file))
                .count() as i64;
        }
        let count = library.steps.entry(step.name).or_default();
        if beyond {
            count.unknown -= songs;
        } else {
            count.missing -= songs;
        }
        *match (old, state.as_str()) {
            (true, _) => &mut count.old,
            (_, "done") => &mut count.done,
            (_, "nothing") => &mut count.nothing,
            (_, "unfit") => &mut count.unfit,
            (_, "waiting") => &mut count.waiting,
            _ => &mut count.failed,
        } += songs;
    }
    for (id, mean_ms, latest) in times {
        if let Some(library) = found.get_mut(&id) {
            (library.mean_ms, library.latest) = (mean_ms, latest);
        }
    }
    let found: Vec<_> = found.into_values().collect();
    for step in ALL.iter().filter(|step| step.compared) {
        let all = sum(&found, step);
        super::take_over(pool, step, all.able(), all.measured()).await?;
    }
    Ok(found)
}

/// The counts of all music libraries. Where counting is quick they are of now.
/// In a large library they are up to a minute old, and after a pause the last
/// ones are given while new ones are counted for the next look.
pub async fn all(pool: &PgPool) -> Result<Arc<Vec<Library>>> {
    type Known = Option<(Instant, Arc<Vec<Library>>)>;
    const QUICK: Duration = Duration::from_millis(100);
    const FRESH: Duration = Duration::from_secs(60);
    const OLD: Duration = Duration::from_secs(3600);
    static KNOWN: Mutex<Known> = Mutex::new(None);
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    async fn renew(pool: &PgPool) -> Result<Arc<Vec<Library>>> {
        let started = Instant::now();
        let counts = Arc::new(count(pool).await?);
        let kept = (started.elapsed() > QUICK).then(|| (Instant::now(), counts.clone()));
        *KNOWN.lock().unwrap_or_else(PoisonError::into_inner) = kept;
        Ok(counts)
    }
    if cfg!(test) {
        // Unit tests share this process, and each has a database of its own.
        return Ok(Arc::new(count(pool).await?));
    }
    let known = || KNOWN.lock().unwrap_or_else(PoisonError::into_inner).clone();
    if let Some((at, counts)) = known().filter(|(at, _)| at.elapsed() < OLD) {
        if at.elapsed() > FRESH
            && let Ok(one) = ONE.try_lock()
        {
            let pool = pool.clone();
            tokio::spawn(async move {
                let _one = one;
                if let Err(error) = renew(&pool).await {
                    tracing::warn!(target: "heya::sonic::steps::counts", %error, "could not count the analyzed songs");
                }
            });
        }
        return Ok(counts);
    }
    let _one = ONE.lock().await;
    // Another look may have counted meanwhile.
    match known().filter(|(at, _)| at.elapsed() < FRESH) {
        Some((_, counts)) => Ok(counts),
        None => renew(pool).await,
    }
}

/// How far one step is with the songs of all music libraries. The counts may be
/// a minute old.
#[derive(Clone, Debug, Serialize, JsonSchema)]
#[schemars(rename = "MusicStep")]
pub struct Progress {
    /// `loudness`, `levels`, `fingerprint`, `styles`, `clap`, `edges`, `beats`
    /// or `acoustid`. A later server can have more.
    name: &'static str,
    /// The name for people, in English. For a step that the client has no name
    /// for.
    title: &'static str,
    place: Place,
    /// Every song needs it. The others are for some songs only, so `missing`
    /// is null.
    every_song: bool,
    /// Songs that were looked at with the wanted version.
    done: i64,
    /// Of these, the songs where there was nothing to find, such as no steady
    /// beat.
    nothing: i64,
    /// Songs that were not looked at yet.
    missing: Option<i64>,
    /// Songs of which it is not known yet, while the list is made for the first
    /// time.
    unknown: Option<i64>,
    /// Songs that were looked at with another version only.
    old: i64,
    /// Songs that are too short, silent or damaged for it.
    unfit: i64,
    /// Songs where it failed. It is tried again.
    failed: i64,
    /// Songs that wait for the answer of another server.
    waiting: i64,
    /// The pace of the last hour. Null when nothing was done in it.
    per_hour: Option<i64>,
    /// The time for the missing and old songs at this pace.
    remaining_seconds: Option<i64>,
    /// The version that new songs get.
    version: String,
    /// The version whose results are in use. Another one than `version` while
    /// that is on its way through the songs.
    version_in_use: String,
}

pub async fn progress(pool: &PgPool) -> Result<(Vec<Progress>, i64)> {
    let counts = all(pool).await?;
    let paces: BTreeMap<String, i64> = paces(pool).await?.into_iter().collect();
    let mut steps = Vec::with_capacity(ALL.len());
    for step in ALL {
        let count = sum(&counts, step);
        let per_hour = paces.get(step.name).copied();
        let left = count.missing + count.old;
        steps.push(Progress {
            name: step.name,
            title: step.title,
            place: step.place,
            every_song: step.every,
            done: count.measured(),
            nothing: count.nothing,
            missing: step.every.then_some(count.missing),
            unknown: step.every.then_some(count.unknown),
            old: count.old,
            unfit: count.unfit,
            failed: count.failed,
            waiting: count.waiting,
            per_hour,
            remaining_seconds: per_hour
                .filter(|pace| step.every && *pace > 0 && left > 0)
                .map(|pace| left * 3600 / pace),
            version: step.version(),
            version_in_use: super::in_use(pool, step).await?,
        });
    }
    Ok((steps, counts.iter().map(|l| l.failed_songs).sum()))
}

/// Songs in an hour, for each step that was at work in the last one. Less than
/// five minutes say little about an hour.
async fn paces(pool: &PgPool) -> sqlx::Result<Vec<(String, i64)>> {
    sqlx::query_as(
        "SELECT step,(count(*)*3600
             /greatest(300,extract(epoch FROM now()-min(done_at))))::bigint
         FROM file_steps WHERE done_at>now()-interval '1 hour' AND state IN ('done','nothing')
         GROUP BY step",
    )
    .fetch_all(pool)
    .await
}

pub async fn pace(pool: &PgPool, step: &Step) -> sqlx::Result<Option<i64>> {
    let found = paces(pool).await?;
    Ok(found
        .into_iter()
        .find_map(|(name, pace)| (name == step.name).then_some(pace)))
}

/// Each row covers an hour. One song can finish several steps in that hour.
#[derive(Clone, Serialize, JsonSchema)]
#[schemars(rename = "MusicHour")]
pub struct Hour {
    at: crate::Timestamp,
    pub(super) songs: i64,
    pub(super) steps: BTreeMap<String, i64>,
}

/// Read only the indexed day. Never join these rows to the whole library.
pub async fn hours(pool: &PgPool) -> sqlx::Result<(Vec<Hour>, i64)> {
    // A first import or an unsummarized BRIN range can cover the whole library.
    // Share that slow reading for one minute, including simultaneous requests.
    type Reading = (
        std::sync::Weak<sqlx::postgres::PgConnectOptions>,
        Instant,
        (Vec<Hour>, i64),
    );
    static READING: tokio::sync::Mutex<Option<Reading>> = tokio::sync::Mutex::const_new(None);
    let mut reading = READING.lock().await;
    let database = Arc::downgrade(&pool.connect_options());
    if let Some((source, when, hours)) = &*reading
        && database.ptr_eq(source)
        && when.elapsed() < Duration::from_secs(60)
    {
        return Ok(hours.clone());
    }
    let started = Instant::now();
    type Row = (
        crate::Timestamp,
        i64,
        sqlx::types::Json<BTreeMap<String, i64>>,
        i64,
    );
    // A busy day can span every BRIN range. Let workers sort their share
    // before the distinct counts, while a quiet day can still use the index.
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL parallel_tuple_cost = 0.01")
        .execute(&mut *tx)
        .await?;
    let rows: Vec<Row> = sqlx::query_as(
        "WITH counts AS (
             SELECT floor(extract(epoch FROM now()-done_at)/3600)::int AS age,
                 step, count(DISTINCT file_id) AS songs
             FROM file_steps
             WHERE done_at > now()-interval '24 hours' AND done_at <= now()
               AND state IN ('done','nothing')
             GROUP BY GROUPING SETS ((1,step),(1),())
         )
         SELECT now()-make_interval(hours=>h.age+1) AS at,
             coalesce(max(songs) FILTER (WHERE step IS NULL),0),
             coalesce(jsonb_object_agg(step,songs) FILTER (WHERE step IS NOT NULL),'{}'),
             (SELECT songs FROM counts WHERE age IS NULL)
         FROM generate_series(23,0,-1) AS h(age) LEFT JOIN counts c USING(age)
         GROUP BY h.age ORDER BY h.age DESC",
    )
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let day = rows.first().map_or(0, |row| row.3);
    let hours: Vec<_> = rows
        .into_iter()
        .map(|(at, songs, sqlx::types::Json(steps), _)| Hour { at, songs, steps })
        .collect();
    let hours = (hours, day);
    *reading = (started.elapsed() > Duration::from_millis(100))
        .then(|| (database, Instant::now(), hours.clone()));
    Ok(hours)
}

/// Count the current batch without counting a dispatcher or model download.
#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "MusicBatch")]
pub struct Batch {
    songs: i64,
    paused: bool,
}

pub async fn batch(pool: &PgPool) -> sqlx::Result<Batch> {
    sqlx::query_as(
        "SELECT count(DISTINCT args#>>'{target,file_id}') AS songs,
             EXISTS(SELECT FROM river_queue WHERE name='sonic' AND paused_at IS NOT NULL) AS paused
         FROM river_job WHERE state='running' AND kind='sonic_analysis'",
    )
    .fetch_one(pool)
    .await
}

/// Which songs of a step to list.
#[derive(Clone, Copy, Debug, serde::Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "MusicStepState")]
pub enum Which {
    /// The songs with a result.
    Done,
    Nothing,
    Missing,
    Old,
    Unfit,
    Failed,
    Waiting,
}

/// A song behind a number of a step.
#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "MusicStepSong")]
pub struct Song {
    id: Option<Uuid>,
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    album_id: Option<Uuid>,
    file_id: Uuid,
    library_id: Uuid,
    /// The place of the file in its library folder.
    path: String,
    duration_ms: Option<i64>,
    /// The version that the song has. Null when it lacks the step.
    version: Option<String>,
    /// When it was looked at last. Null when it lacks the step, or when that is
    /// not known.
    done_at: Option<crate::Timestamp>,
    /// Attempts that failed.
    tries: i32,
    /// When a failed step is tried again.
    retry_at: Option<crate::Timestamp>,
    /// Why it failed, in English.
    reason: Option<String>,
}

/// Up to `limit` songs from `offset` on, in a fixed order.
pub async fn songs(
    pool: &PgPool,
    step: &Step,
    which: Which,
    library: Option<Uuid>,
    (offset, limit): (i64, i64),
) -> Result<Vec<Song>> {
    macro_rules! page {
        ($join:literal, $condition:literal) => {
            concat!(
                "WITH page AS MATERIALIZED (
                     SELECT f.file_id,f.library_id,d.version,d.done_at,d.tries,d.retry_at,d.reason
                     FROM (",
                eligible_files!(),
                ") f ",
                $join,
                " JOIN file_steps d ON d.file_id=f.file_id AND d.step=$1 AND d.stamp=f.content_stamp
                     WHERE ($3::uuid IS NULL OR f.library_id=$3) AND ",
                $condition,
                " ORDER BY f.file_id OFFSET $4 LIMIT $5)
                 SELECT t.id,t.title,t.artist,t.album,t.album_id,p.file_id,p.library_id,f.path,
                     f.duration_ms,p.version,p.done_at,coalesce(p.tries,0) AS tries,p.retry_at,
                     p.reason
                 FROM page p JOIN library_files f ON f.id=p.file_id
                 LEFT JOIN LATERAL (
                     SELECT e.id,coalesce(e.display_title,e.title) AS title,
                         coalesce(g.display_title,g.title) AS artist,
                         coalesce(a.display_title,a.title) AS album,a.id AS album_id
                     FROM entity_files x JOIN entities e ON e.id=x.entity_id AND e.kind='track'
                     LEFT JOIN entities a ON a.id=e.parent_id
                     LEFT JOIN entities g ON g.id=a.parent_id
                     WHERE x.file_id=p.file_id ORDER BY e.id LIMIT 1) t ON true
                 ORDER BY p.file_id"
            )
        };
    }
    let state = match which {
        // Without a row it is missing only where the list is complete.
        Which::Missing => {
            return Ok(
                sqlx::query_as(page!("LEFT", "d.file_id IS NULL AND f.file_id<=$2"))
                    .bind(step.name)
                    .bind(super::filled_to(pool).await?)
                    .bind(library)
                    .bind(offset)
                    .bind(limit)
                    .fetch_all(pool)
                    .await?,
            );
        }
        Which::Old => {
            return Ok(sqlx::query_as(page!("", "d.version<>$2"))
                .bind(step.name)
                .bind(step.version())
                .bind(library)
                .bind(offset)
                .bind(limit)
                .fetch_all(pool)
                .await?);
        }
        Which::Done => State::Done,
        Which::Nothing => State::Nothing,
        Which::Unfit => State::Unfit,
        Which::Failed => State::Failed,
        Which::Waiting => State::Waiting,
    };
    Ok(sqlx::query_as(page!("", "d.state=$2 AND d.version=$6"))
        .bind(step.name)
        .bind(state.name())
        .bind(library)
        .bind(offset)
        .bind(limit)
        .bind(step.version())
        .fetch_all(pool)
        .await?)
}
