//! Analysis of the songs that somebody plays or is about to play. Two queues
//! of their own, so that the loudness of a song never waits for a model.
use super::{
    queue::Analyze,
    steps::{self, CLAP, LEVELS as LEVELS_STEP, LOUDNESS, STYLES, Step},
};
use anyhow::Result;
use riverqueue::{Client, InsertOpts, jiff::Timestamp};
use sqlx::PgPool;
use uuid::Uuid;

/// Loudness, the audible part, tempo, key and the seek bar's shape.
pub(crate) const LEVELS: &str = "sonic_levels";
/// EffNet, moods, styles and CLAP.
pub(crate) const MODELS: &str = "sonic_now";

pub(crate) struct Wanted {
    pub file_id: Uuid,
    pub stamp: String,
    /// The song that plays now goes first.
    pub playing: bool,
    /// A song with a loudness tag can wait behind those with nothing.
    pub tagged: bool,
}

#[derive(sqlx::FromRow)]
struct Lacks {
    file_id: Uuid,
    stamp: String,
    library_id: Uuid,
    /// The steps that it lacks.
    lacks: Vec<String>,
    loudness_queued: bool,
    levels_queued: bool,
    /// A job ended without them: this file cannot be measured.
    loudness_hopeless: bool,
    levels_hopeless: bool,
    models_queued: bool,
}

impl Lacks {
    fn step(&self, step: &Step) -> bool {
        self.lacks.iter().any(|name| name == step.name)
    }
}

/// River takes the lowest priority first, and then the earliest time. A time
/// that moves back as the clock moves on puts the newest request first, with no
/// change to a waiting job.
fn newest_first(place: usize) -> Timestamp {
    const MIDDLE: i64 = 1_577_836_800_000;
    let now = Timestamp::now();
    let millis = 2 * MIDDLE - now.as_millisecond() + place as i64;
    Timestamp::from_millisecond(millis).unwrap_or(now)
}

/// Queue what the files lack, in their order. A file that is queued already
/// is not queued again. Returns the files that now wait for levels.
pub(crate) async fn want(pool: &PgPool, wanted: &[Wanted]) -> Result<Vec<Uuid>> {
    queue(pool, wanted, None).await
}

/// As `want`, for the steps that follow a job: they keep its place in the
/// order, which is the time it was queued for.
pub(super) async fn follow(pool: &PgPool, wanted: Wanted, at: Timestamp) -> Result<()> {
    queue(pool, &[wanted], Some(at)).await?;
    Ok(())
}

async fn queue(pool: &PgPool, wanted: &[Wanted], at: Option<Timestamp>) -> Result<Vec<Uuid>> {
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let files: Vec<_> = wanted.iter().map(|w| w.file_id).collect();
    let playing: Vec<_> = wanted
        .iter()
        .filter(|w| w.playing)
        .map(|w| w.file_id)
        .collect();
    steps::learn(pool, &files).await?;
    let (names, versions) = steps::wanted(&[&LOUDNESS, &LEVELS_STEP, &STYLES, &CLAP]);
    let mut tx = pool.begin().await?;
    // Not the dispatch lock: filling the background queue can read a whole
    // library, and a song that starts must not wait for that.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('heya.sonic.now'))")
        .execute(&mut *tx)
        .await?;
    let found: Vec<Lacks> = sqlx::query_as(
        "SELECT f.id AS file_id, f.content_stamp AS stamp, f.library_id,
             ARRAY(SELECT w.step FROM unnest($2::text[],$3::text[]) w(step,version)
                 WHERE NOT EXISTS (SELECT FROM file_steps d WHERE d.file_id=f.id
                     AND d.step=w.step AND d.version=w.version AND d.stamp=f.content_stamp
                     AND d.state<>'failed')) AS lacks,
             EXISTS (SELECT FROM river_job j WHERE j.kind = 'sonic_analysis' AND j.queue = $4
                 AND j.state IN ('available', 'scheduled', 'running', 'retryable', 'pending')
                 AND j.args @> jsonb_build_object('target',
                     jsonb_build_object('scope', 'loudness', 'file_id', f.id))
                 AND j.args#>>'{target,stamp}' = f.content_stamp) AS loudness_queued,
             EXISTS (SELECT FROM river_job j WHERE j.kind = 'sonic_analysis' AND j.queue = $4
                 AND j.state IN ('available', 'scheduled', 'running', 'retryable', 'pending')
                 AND j.args @> jsonb_build_object('target',
                     jsonb_build_object('scope', 'levels', 'file_id', f.id))
                 AND j.args#>>'{target,stamp}' = f.content_stamp) AS levels_queued,
             EXISTS (SELECT FROM river_job j WHERE j.kind = 'sonic_analysis' AND j.queue = $4
                 AND j.state IN ('completed', 'discarded')
                 AND j.args @> jsonb_build_object('target',
                     jsonb_build_object('scope', 'loudness', 'file_id', f.id))
                 AND j.args#>>'{target,stamp}' = f.content_stamp) AS loudness_hopeless,
             EXISTS (SELECT FROM river_job j WHERE j.kind = 'sonic_analysis' AND j.queue = $4
                 AND j.state IN ('completed', 'discarded')
                 AND j.args @> jsonb_build_object('target',
                     jsonb_build_object('scope', 'levels', 'file_id', f.id))
                 AND j.args#>>'{target,stamp}' = f.content_stamp) AS levels_hopeless,
             EXISTS (SELECT FROM river_job j WHERE j.kind = 'sonic_analysis' AND j.queue = $5
                 AND j.state IN ('available', 'scheduled', 'running', 'retryable', 'pending',
                     'discarded')
                 AND j.args @> jsonb_build_object('target', jsonb_build_object('file_id', f.id))
                 AND j.args#>>'{target,stamp}' = f.content_stamp) AS models_queued
         FROM library_files f JOIN libraries l ON l.id = f.library_id
         WHERE f.id = ANY($1) AND l.kind = 'music' AND l.removed_at IS NULL
           AND f.class = 'primary' AND f.status = 'ok' AND NOT f.rescan_needed
           AND f.probed_at IS NOT NULL",
    )
    .bind(&files)
    .bind(names)
    .bind(versions)
    .bind(LEVELS)
    .bind(MODELS)
    .fetch_all(&mut *tx)
    .await?;
    // A song that starts now moves to the front, in one statement.
    if !playing.is_empty() {
        sqlx::query(
            "UPDATE river_job SET priority =
                 CASE WHEN args#>>'{target,scope}' = 'loudness' THEN 1 ELSE 3 END
             WHERE kind = 'sonic_analysis' AND queue IN ($2, $3)
               AND state IN ('available', 'scheduled', 'retryable', 'pending')
               AND args#>>'{target,file_id}' = ANY($1::uuid[]::text[])
               AND priority > CASE WHEN args#>>'{target,scope}' = 'loudness' THEN 1 ELSE 3 END",
        )
        .bind(&playing)
        .bind(LEVELS)
        .bind(MODELS)
        .execute(&mut *tx)
        .await?;
    }
    let client = Client::builder(pool.clone()).build()?;
    let mut waiting = Vec::new();
    for (place, wanted) in wanted.iter().enumerate() {
        let Some(found) = found
            .iter()
            .find(|f| f.file_id == wanted.file_id && f.stamp == wanted.stamp)
        else {
            continue;
        };
        let needs_loudness = found.step(&LOUDNESS) && !found.loudness_hopeless;
        let needs_levels = found.step(&LEVELS_STEP) && !found.levels_hopeless;
        if needs_loudness || needs_levels {
            waiting.push(found.file_id);
        }
        // Loudness of every song comes before the other steps of any song.
        let loudness = match (wanted.playing, wanted.tagged) {
            (true, _) => 1,
            (false, false) => 2,
            (false, true) => 3,
        };
        let jobs = [
            (
                needs_loudness && !found.loudness_queued,
                LEVELS,
                loudness,
                Analyze::loudness(found.library_id, found.file_id, found.stamp.clone()),
            ),
            (
                needs_levels && !found.levels_queued,
                LEVELS,
                if wanted.playing { 3 } else { 4 },
                Analyze::levels(found.library_id, found.file_id, found.stamp.clone()),
            ),
            (
                // The models start from what the levels job stores, and it
                // queues them when it is done.
                !needs_levels && (found.step(&STYLES) || found.step(&CLAP)) && !found.models_queued,
                MODELS,
                if wanted.playing { 3 } else { 4 },
                Analyze::now(found.library_id, found.file_id, found.stamp.clone()),
            ),
        ];
        for (needed, queue, priority, job) in jobs {
            if needed {
                client
                    .insert(job)
                    .opts(
                        InsertOpts::default()
                            .with_queue(queue)
                            .with_priority(priority)
                            .with_scheduled_at(at.unwrap_or_else(|| newest_first(place)))
                            .with_max_attempts(3),
                    )
                    .tx(&mut tx)
                    .await?;
            }
        }
    }
    // A job with a time of its own, which gives the order, is stored as
    // scheduled and would wait for the scheduler, up to five seconds.
    sqlx::query(
        "UPDATE river_job SET state = 'available'
         WHERE kind = 'sonic_analysis' AND queue IN ($1, $2)
           AND state = 'scheduled' AND scheduled_at <= now()",
    )
    .bind(LEVELS)
    .bind(MODELS)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(waiting)
}

/// The files among these that still have a job for their levels.
pub(crate) async fn still_waiting(pool: &PgPool, files: &[Uuid]) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT x.id FROM unnest($1::uuid[]) x(id) WHERE EXISTS (
             SELECT FROM river_job j WHERE j.kind = 'sonic_analysis' AND j.queue = $2
                 AND j.state IN ('available', 'scheduled', 'running', 'retryable', 'pending')
                 AND j.args @> jsonb_build_object('target', jsonb_build_object('file_id', x.id)))",
    )
    .bind(files)
    .bind(LEVELS)
    .fetch_all(pool)
    .await
}
