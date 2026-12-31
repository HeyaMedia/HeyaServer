//! Bounded background preparation. River owns retries, individual tasks own
//! their results. Neither a scan nor a playback request waits for the queue.
pub(super) mod artwork;

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use riverqueue::{
    Client, InsertOpts, Job, JobArgs, JobState, UniqueOpts, WorkContext, WorkOutcome, Worker,
    WorkerTimeout, Workers, jiff::Timestamp,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{http, sonic::basics};

#[derive(Clone, Copy, Debug, clap::ValueEnum, PartialEq, Eq)]
pub enum Task {
    Keyframes,
    Trickplay,
    Loudness,
    Fingerprint,
    Artwork,
    OnScreen,
}

#[derive(Clone, Debug, Serialize, Deserialize, sqlx::FromRow)]
struct Target {
    library_id: Uuid,
    item_id: Uuid,
    stamp: String,
}

struct Runner(PgPool);

macro_rules! worker {
    ($args:ident, $name:literal, $task:ident) => {
        #[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
        #[river(kind = $name)]
        struct $args {
            #[serde(flatten)]
            target: Target,
        }

        impl Worker<$args> for Runner {
            type Error = anyhow::Error;

            fn timeout(&self, _: &Job<$args>) -> WorkerTimeout {
                // Video indexes read whole files. The task sets its own
                // limit by size; this one only catches a stuck job.
                crate::jobs::settings::timeout($name)
            }

            async fn work(&self, ctx: WorkContext, job: Job<$args>) -> Result<WorkOutcome> {
                let last = job.row.attempt >= job.row.max_attempts;
                if let Some(wait) =
                    crate::scheduler::window::hold(&self.0, Some(&job.row.queue), job.id()).await?
                {
                    return Ok(WorkOutcome::Snooze(wait));
                }
                let target = &job.args.target;
                let outcome = tokio::select! {
                    _ = ctx.cancellation_token().cancelled() => return Err(crate::library::interrupted()),
                    result = crate::background::job(crate::library::volume::pulse::guarded(Task::$task.perform(&self.0, target))) => result,
                };
                match outcome {
                    Ok(count) => {
                        ctx.record_output(&serde_json::json!({"prepared":count}))?;
                        Ok(WorkOutcome::Complete)
                    }
                    // A stopped tool is no failed attempt. Run the job again.
                    Err(error) if error.is::<crate::library::probe::Stopped>() => {
                        Ok(WorkOutcome::Snooze(Duration::from_secs(60)))
                    }
                    // Neither is storage that went away.
                    Err(error) if crate::library::volume::unreachable(&error) => {
                        Ok(WorkOutcome::Snooze(Duration::from_secs(60)))
                    }
                    Err(error) => {
                        if last && error.is::<http::prepared::Unfit>() {
                            let preview = Task::$task == Task::Trickplay;
                            let (file, stamp) = (target.item_id, &target.stamp);
                            http::prepared::note(&self.0, file, stamp, preview, "failed").await?;
                        }
                        let cause = cause(&error);
                        tracing::warn!(job = $name, file_id = %target.item_id, %cause, "job failed");
                        anyhow::bail!("{} failed: {cause}", $name)
                    }
                }
            }
        }
    };
}

pub use heya_server_media::settings::cause;

worker!(IndexVideo, "video_keyframes", Keyframes);
worker!(ScrubVideo, "video_trickplay", Trickplay);
worker!(MeterTrack, "track_loudness", Loudness);
worker!(PrintTrack, "track_fingerprint", Fingerprint);
worker!(LookWho, "on_screen", OnScreen);

pub(super) fn register(workers: &mut Workers, pool: &PgPool) -> Result<()> {
    workers.add::<IndexVideo, _>(Runner(pool.clone()))?;
    workers.add::<ScrubVideo, _>(Runner(pool.clone()))?;
    workers.add::<MeterTrack, _>(Runner(pool.clone()))?;
    workers.add::<PrintTrack, _>(Runner(pool.clone()))?;
    workers.add::<artwork::WarmImages, _>(Runner(pool.clone()))?;
    workers.add::<LookWho, _>(Runner(pool.clone()))?;
    Ok(())
}

impl Task {
    fn queue(self) -> &'static str {
        match self {
            Self::Keyframes | Self::Trickplay => "video_preparation",
            Self::Loudness | Self::Fingerprint => "audio_preparation",
            Self::Artwork => "artwork",
            Self::OnScreen => "on_screen",
        }
    }

    async fn perform(self, pool: &PgPool, target: &Target) -> Result<usize> {
        let id = target.item_id;
        let stamp = &target.stamp;
        if self == Self::Artwork {
            return http::warm_artwork(pool, target.library_id, id).await;
        }
        if self == Self::OnScreen {
            http::on_screen::look(pool, id, stamp).await?;
            // Only while somebody watches, so this never runs through a show.
            look_ahead(pool, id).await?;
            return Ok(1);
        }
        let video = matches!(self, Self::Keyframes | Self::Trickplay);
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM library_files f JOIN libraries l ON l.id=f.library_id
             WHERE f.id=$1 AND f.library_id=$2 AND l.removed_at IS NULL AND f.content_stamp=$3
               AND f.status='ok' AND f.class='primary' AND f.probed_at IS NOT NULL
               AND NOT f.rescan_needed AND CASE WHEN $4 THEN l.kind IN ('movies','tv','anime')
                   ELSE l.kind='music' END)",
        )
        .bind(id)
        .bind(target.library_id)
        .bind(stamp)
        .bind(video)
        .fetch_one(pool)
        .await?;
        if !live {
            return Ok(0);
        }
        if video {
            http::prepared::prepare(pool, id, stamp, self == Self::Trickplay).await?;
        } else {
            let task = if self == Self::Loudness {
                basics::Task::Loudness
            } else {
                basics::Task::Fingerprint
            };
            basics::prepare(pool, id, stamp, task).await?;
        }
        Ok(1)
    }

    async fn enqueue(self, client: &Client, target: Target) -> Result<i64> {
        self.enqueue_at(client, target, 2).await
    }

    async fn enqueue_at(self, client: &Client, target: Target, priority: i16) -> Result<i64> {
        let opts = InsertOpts::default()
            .with_queue(self.queue())
            .with_priority(priority)
            .with_max_attempts(3)
            .with_unique(UniqueOpts::new().with_by_args(true).with_by_state([
                JobState::Available,
                JobState::Pending,
                JobState::Running,
                JobState::Scheduled,
                JobState::Retryable,
                JobState::Completed,
                JobState::Discarded,
                JobState::Cancelled,
            ]));
        // Let the start of the title go first.
        let opts = if self == Self::OnScreen {
            opts.with_scheduled_at(
                Timestamp::now() + riverqueue::jiff::SignedDuration::from_secs(8),
            )
        } else {
            opts
        };
        macro_rules! insert {
            ($args:ident) => {
                client.insert($args { target }).opts(opts).await?.id()
            };
        }
        Ok(match self {
            Self::Keyframes => insert!(IndexVideo),
            Self::Trickplay => insert!(ScrubVideo),
            Self::Loudness => insert!(MeterTrack),
            Self::Fingerprint => insert!(PrintTrack),
            Self::Artwork => {
                let one = artwork::WarmImages::of(std::iter::once(target));
                let one = one.context("no title")?;
                client.insert(one).opts(opts).await?.id()
            }
            Self::OnScreen => insert!(LookWho),
        })
    }

    async fn page(self, pool: &PgPool, selection: Selection, limit: i64) -> Result<Vec<Target>> {
        let Selection {
            library,
            after,
            item,
        } = selection;
        let after = after.unwrap_or_default();
        if self == Self::Artwork {
            return Ok(sqlx::query_as(
                "SELECT e.library_id,e.id item_id,coalesce(m.document_key,e.changed_at::text) stamp
                 FROM entities e JOIN libraries l ON l.id=e.library_id
                 LEFT JOIN entity_metadata m ON m.entity_id=e.id AND m.refreshed_at>=e.changed_at
                 WHERE l.removed_at IS NULL AND e.available AND e.id>$1
                   AND ($2::uuid IS NULL OR e.library_id=$2) AND ($3::uuid IS NULL OR e.id=$3)
                   AND (e.kind IN ('movie','series','album','artist','book','audiobook','season')
                     OR (e.kind='episode' AND ($2 IS NOT NULL OR EXISTS (SELECT FROM entity_fields d
                         WHERE d.field_type='detail' AND d.entity_id=e.id AND d.key='artwork_still'))))
                 ORDER BY e.id LIMIT $4",
            ).bind(after).bind(library).bind(item).bind(limit).fetch_all(pool).await?);
        }
        let video = matches!(self, Self::Keyframes | Self::Trickplay | Self::OnScreen);
        // One choice for all libraries, wherever their files are.
        if video && library.is_none() && !super::settings::prepare_all() {
            return Ok(Vec::new());
        }
        let step = if self == Self::Loudness {
            &crate::sonic::steps::LOUDNESS
        } else {
            &crate::sonic::steps::FINGERPRINT
        };
        if !video && !crate::sonic::steps::ready(pool).await? {
            return Ok(Vec::new());
        }
        if !video && library.is_none() && item.is_none() && after.is_nil() {
            // The first page of the regular walk is usually empty. Compare
            // the ready index with the finished steps in one pass. The two
            // offsets keep the planner from looking up a step, a probe and
            // streams for every file. Later pages still seek from the cursor.
            return Ok(sqlx::query_as(
                "SELECT missing.* FROM (
                   SELECT f.library_id,f.id item_id,f.content_stamp stamp
                   FROM libraries l JOIN libraries_config c ON c.library_id=l.id
                     AND c.key='share_type' AND c.library_path_id IS NOT NULL
                   JOIN library_files f ON f.library_id=l.id AND f.library_path_id=c.library_path_id
                   WHERE l.removed_at IS NULL AND l.kind='music'
                     AND f.id>$1 AND f.status='ok' AND f.class='primary'
                     AND NOT f.rescan_needed AND NOT f.inspection_pending AND NOT f.verification_needed
                     AND NOT EXISTS (
                       SELECT FROM (SELECT file_id,stamp FROM file_steps
                         WHERE step=$2 AND version=$3 AND state<>'failed' OFFSET 0) d
                       WHERE d.file_id=f.id AND d.stamp=f.content_stamp)
                   OFFSET 0
                 ) missing
                 JOIN library_files p ON p.id=missing.item_id AND p.probed_at IS NOT NULL
                 WHERE EXISTS (SELECT FROM file_streams s WHERE s.file_id=missing.item_id
                   AND s.source='embedded' AND s.kind='audio')
                 ORDER BY missing.item_id LIMIT $4",
            )
            .bind(after)
            .bind(step.name)
            .bind(step.version())
            .bind(limit)
            .fetch_all(pool)
            .await?);
        }
        let mut tx = pool.begin().await?;
        // The planner expects few files and would sort every unfinished one.
        // Walk them in ID order and stop at the limit. A read of all of them
        // is left to the planner.
        if limit < i64::MAX {
            sqlx::query(
                "SELECT set_config('enable_sort','off',true),
                        set_config('enable_hashjoin','off',true),
                        set_config('enable_bitmapscan','off',true)",
            )
            .execute(&mut *tx)
            .await?;
        }
        let page = sqlx::query_as(
            "SELECT candidate.* FROM libraries l JOIN libraries_config c ON c.library_id=l.id
               AND c.key='share_type' AND c.library_path_id IS NOT NULL
             CROSS JOIN LATERAL (
               SELECT f.library_id,f.id item_id,f.content_stamp stamp
               FROM library_files f
               WHERE f.library_id=l.id AND f.library_path_id=c.library_path_id AND f.id>$1
                 AND ($3::uuid IS NULL OR f.id=$3) AND f.status='ok' AND f.class='primary'
                 AND f.probed_at IS NOT NULL AND NOT f.rescan_needed
                 AND NOT f.inspection_pending AND NOT f.verification_needed
                 AND CASE WHEN $5 THEN f.duration_ms>0
                     ELSE NOT EXISTS (SELECT FROM file_steps d WHERE d.file_id=f.id AND d.step=$6
                       AND d.version=$7 AND d.stamp=f.content_stamp AND (d.state='unfit'
                         OR $2::uuid IS NULL AND d.state<>'failed')) END
                 AND EXISTS (SELECT FROM file_streams s WHERE s.file_id=f.id AND s.source='embedded'
                       AND s.kind=CASE WHEN $5 THEN 'video' ELSE 'audio' END)
               ORDER BY f.id LIMIT $4
             ) candidate
             WHERE l.removed_at IS NULL AND ($2 IS NULL OR l.id=$2)
               AND CASE WHEN $5 THEN l.kind IN ('movies','tv','anime') ELSE l.kind='music' END
             ORDER BY candidate.item_id LIMIT $4",
        )
        .bind(after)
        .bind(library)
        .bind(item)
        .bind(limit)
        .bind(video)
        .bind(step.name)
        .bind(step.version())
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(page)
    }
}

/// Fingerprint the files that matching waits for. Each entry is a library, a
/// file and its content stamp.
pub async fn queue_fingerprints(pool: &PgPool, files: Vec<(Uuid, Uuid, String)>) -> Result<()> {
    let client = Client::builder(pool.clone()).build()?;
    for (library_id, item_id, stamp) in files {
        let target = Target {
            library_id,
            item_id,
            stamp,
        };
        Task::Fingerprint.enqueue(&client, target).await?;
    }
    Ok(())
}

/// Look who is on screen in the episode after one that somebody watches.
async fn look_ahead(pool: &PgPool, watched: Uuid) -> Result<()> {
    let Some((library_id, item_id, stamp)) = http::on_screen::following(pool, watched).await?
    else {
        return Ok(());
    };
    if http::on_screen::wanted(pool, item_id, &stamp).await? {
        let client = Client::builder(pool.clone()).build()?;
        let target = Target {
            library_id,
            item_id,
            stamp,
        };
        Task::OnScreen.enqueue(&client, target).await?;
    }
    Ok(())
}

/// A played file gets both indexes, whatever is prepared ahead. Hand the work
/// to River after the ticket commits without delaying the response.
pub fn played(pool: &PgPool, id: Uuid, stamp: &str) {
    // A server without a worker reads the engine settings from here on.
    super::settings::follow(pool);
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let Ok(slot) = SLOTS.try_acquire() else {
        tracing::info!(file_id=%id, "playback indexes not queued: others are being queued");
        return;
    };
    let (pool, stamp) = (pool.clone(), stamp.to_owned());
    tokio::spawn(async move {
        let _slot = slot;
        let result: Result<()> = async {
            let library = sqlx::query_scalar::<_, Uuid>(
                "SELECT f.library_id FROM library_files f JOIN libraries l ON l.id=f.library_id
                 WHERE f.id=$1 AND f.content_stamp=$2 AND f.status='ok' AND f.class='primary'
                   AND l.removed_at IS NULL AND l.kind IN ('movies','tv','anime')",
            )
            .bind(id)
            .bind(&stamp)
            .fetch_optional(&pool)
            .await?;
            if let Some(library_id) = library {
                let target = Target {
                    library_id,
                    item_id: id,
                    stamp,
                };
                let client = Client::builder(pool.clone()).build()?;
                if http::on_screen::wanted(&pool, id, &target.stamp).await? {
                    Task::OnScreen.enqueue(&client, target.clone()).await?;
                } else {
                    look_ahead(&pool, id).await?;
                }
                let first = Task::Trickplay.enqueue(&client, target.clone()).await?;
                let second = Task::Keyframes.enqueue(&client, target).await?;
                for job in [first, second] {
                    crate::scheduler::window::request(&pool, job).await?;
                }
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            tracing::warn!(file_id=%id, "could not queue playback indexes");
        }
    });
}

/// Trickplay pictures of one video library. A file with sheets beside it and
/// others that Heya made counts as `beside`.
#[derive(Default, sqlx::FromRow)]
pub struct Previews {
    #[sqlx(try_from = "i64")]
    pub eligible: u64,
    /// Sheets lie beside the video.
    #[sqlx(try_from = "i64")]
    pub beside: u64,
    /// Heya made them and has them now.
    #[sqlx(try_from = "i64")]
    pub made: u64,
    /// Made once, and since then dropped by the cache.
    #[sqlx(try_from = "i64")]
    pub dropped: u64,
    /// The file itself could not be prepared.
    #[sqlx(try_from = "i64")]
    pub failed: u64,
    /// Files whose picture name is still to be worked out, in no other number.
    #[sqlx(default, try_from = "i64")]
    pub uncounted: u64,
}

/// The files that the trickplay task accepts, without those that playback
/// cannot plan. Read from the kept names, so no file is planned here.
///
/// The scan gives each sheet its video, by the same names that playback goes
/// by, so its rows say which videos have sheets. Nobody has looked into most of
/// them. A set that was judged at a play and does not fit counts as none.
const PREVIEWS: &str = "
    WITH sheets AS MATERIALIZED (
        SELECT DISTINCT primary_file_id AS id FROM library_files
        WHERE class='sidecar' AND status='ok' AND path LIKE '%.trickplay/%/0.jpg'
          AND primary_file_id IS NOT NULL
    ), found AS (
        SELECT f.library_id,f.id AS item_id,f.content_stamp AS stamp,m.outcome,
               s.id IS NOT NULL AND t.pictures IS DISTINCT FROM 0 AS beside,
               p.name IN (SELECT unnest($2::text[])) AS made
        FROM library_files f
        JOIN preview_names p ON p.file_id=f.id AND p.stamp=f.content_stamp
        LEFT JOIN sheets s ON s.id=f.id
        LEFT JOIN trickplay_sets t ON t.file_id=f.id AND t.video_stamp=f.content_stamp
        LEFT JOIN steps m ON m.family='video' AND m.file_id=f.id AND m.step='trickplay'
          AND m.stamp=$3||':'||f.content_stamp
        WHERE f.library_id=ANY($1) AND f.status='ok' AND f.class='primary'
          AND f.probed_at IS NOT NULL AND NOT f.rescan_needed AND NOT f.inspection_pending
          AND NOT f.verification_needed AND f.duration_ms>0 AND p.name IS NOT NULL
          AND EXISTS (SELECT FROM libraries l WHERE l.id=f.library_id AND l.removed_at IS NULL
                      AND l.kind IN ('movies','tv','anime'))
          AND EXISTS (SELECT FROM libraries_config c WHERE c.library_id=f.library_id
                      AND c.library_path_id=f.library_path_id AND c.key='share_type')
          AND NOT EXISTS (SELECT FROM work d WHERE d.queue='previews' AND d.file_id=f.id)
    )";

/// Work out up to two batches of the picture names that are due, unless
/// somebody else is at it.
pub async fn name_some_previews(pool: &PgPool) -> Result<()> {
    http::prepared::mark_old_names(pool).await?;
    for _ in 0..2 {
        if !http::prepared::name_due(pool, false).await? {
            break;
        }
    }
    Ok(())
}

/// These statements read every video. The planner expects a handful and would
/// look up one by one what it can read at once.
async fn read_all(pool: &PgPool) -> Result<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('enable_nestloop','off',true)")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// Count the pictures of these video libraries. A file whose name is still due
/// is in no number but `uncounted`.
pub async fn previews(pool: &PgPool, libraries: &[Uuid]) -> Result<HashMap<Uuid, Previews>> {
    let names: Vec<_> = http::prepared::preview_names().await?.into_iter().collect();
    let mut tx = read_all(pool).await?;
    let counted: Vec<Counted> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{PREVIEWS} SELECT library_id,count(*) AS eligible,
             count(*) FILTER (WHERE beside) AS beside,
             count(*) FILTER (WHERE made AND NOT beside) AS made,
             count(*) FILTER (WHERE NOT made AND NOT beside AND outcome='made') AS dropped,
             count(*) FILTER (WHERE NOT made AND NOT beside AND outcome='failed') AS failed
         FROM found GROUP BY library_id"
    )))
    .bind(libraries)
    .bind(names)
    .bind(http::prepared::FORMAT)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let uncounted: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT l.id,count(*)
         FROM work d
         JOIN library_files f ON f.id=d.file_id
         JOIN libraries l ON l.id=f.library_id
         JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id=f.library_path_id
           AND c.key='share_type'
         WHERE d.queue='previews' AND l.id=ANY($1) AND l.removed_at IS NULL AND l.kind IN ('movies','tv','anime')
           AND f.status='ok' AND f.class='primary' AND f.probed_at IS NOT NULL
           AND NOT f.rescan_needed AND NOT f.inspection_pending
           AND NOT f.verification_needed AND f.duration_ms>0 GROUP BY l.id",
    )
    .bind(libraries)
    .fetch_all(pool)
    .await?;
    let mut found: HashMap<_, _> = counted
        .into_iter()
        .map(|row| (row.library_id, row.previews))
        .collect();
    for (library, files) in uncounted {
        found.entry(library).or_default().uncounted = files as u64;
    }
    Ok(found)
}

#[derive(sqlx::FromRow)]
struct Counted {
    library_id: Uuid,
    #[sqlx(flatten)]
    previews: Previews,
}

/// The videos of a library that have no pictures of any kind.
async fn without_previews(pool: &PgPool, library: Uuid) -> Result<Vec<Target>> {
    let names: Vec<_> = http::prepared::preview_names().await?.into_iter().collect();
    let mut tx = read_all(pool).await?;
    let missing = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{PREVIEWS} SELECT library_id,item_id,stamp FROM found
         WHERE NOT beside AND NOT made ORDER BY item_id"
    )))
    .bind([library])
    .bind(names)
    .bind(http::prepared::FORMAT)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(missing)
}

#[derive(Debug, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct QueuedPreviews {
    /// Jobs added by this request.
    pub queued: u64,
    /// Missing files that already had a job waiting or running.
    pub already_queued: u64,
}

/// Queue pictures for every file that lacks them. These jobs take the lowest
/// priority, so files that someone plays stay first.
pub async fn queue_previews(pool: &PgPool, library: Uuid) -> Result<QueuedPreviews> {
    http::prepared::mark_old_names(pool).await?;
    // Every file is queued, so every name is needed first.
    while http::prepared::name_due(pool, true).await? {}
    let missing = without_previews(pool, library).await?;
    let outstanding: std::collections::HashSet<(String, String)> = sqlx::query_as(
        "SELECT args->>'item_id',args->>'stamp' FROM river_job
         WHERE kind='video_trickplay' AND args->>'library_id'=$1
           AND state IN ('available','running','scheduled','retryable','pending')",
    )
    .bind(library.to_string())
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let total = missing.len() as u64;
    let new: Vec<_> = missing
        .into_iter()
        .filter(|t| !outstanding.contains(&(t.item_id.to_string(), t.stamp.clone())))
        .collect();
    let queued = new.len() as u64;
    let client = Client::builder(pool.clone()).build()?;
    for batch in new.chunks(500) {
        // No unique key: a finished job must not hide a file whose pictures
        // left the cache.
        let jobs = batch.iter().map(|target| {
            (
                ScrubVideo {
                    target: target.clone(),
                },
                InsertOpts::default()
                    .with_queue(Task::Trickplay.queue())
                    .with_max_attempts(3)
                    .with_priority(4),
            )
        });
        client.insert_many(jobs).await?;
    }
    // An administrator asked for these, waiting ones included.
    crate::scheduler::window::request_previews(pool, library).await?;
    Ok(QueuedPreviews {
        queued,
        already_queued: total - queued,
    })
}

#[derive(Default, Clone, Copy)]
struct Selection {
    library: Option<Uuid>,
    after: Option<Uuid>,
    item: Option<Uuid>,
}

#[derive(clap::Args)]
pub struct Options {
    #[arg(value_enum)]
    task: Task,
    /// A file UUID, or an entity UUID for artwork.
    #[arg(long, conflicts_with = "after")]
    item: Option<Uuid>,
    #[arg(long)]
    after: Option<Uuid>,
    #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(i64).range(1..=128))]
    limit: i64,
    /// Prepare one item now, even if the queue is paused.
    #[arg(long, requires = "item")]
    now: bool,
}

pub async fn command(pool: &PgPool, library: Uuid, options: Options) -> Result<()> {
    ensure!(
        options.task != Task::OnScreen || options.item.is_some(),
        "name one file: nothing is looked at ahead"
    );
    let selection = Selection {
        library: Some(library),
        item: options.item,
        after: options.after,
    };
    let page = options.task.page(pool, selection, options.limit).await?;
    ensure!(
        options.item.is_none() || !page.is_empty(),
        "no eligible item in library"
    );
    let mut ids = Vec::new();
    let mut count = 0;
    let client = Client::builder(pool.clone()).build()?;
    for target in &page {
        if options.now {
            count += options.task.perform(pool, target).await?;
        } else {
            let id = options.task.enqueue(&client, target.clone()).await?;
            crate::scheduler::window::request(pool, id).await?;
            ids.push(id);
        }
    }
    let after = page.last().map(|t| t.item_id);
    crate::cli::json(&serde_json::json!({"job_ids":ids,"prepared":count,"after":after}))
}

struct Cursor {
    task: Task,
    after: Option<Uuid>,
    next: Instant,
    /// The first walk since the start, which passes what is done already.
    first: bool,
}

impl Cursor {
    /// Queue what the next page needs. True when the first walk found nothing
    /// new on it and may go on at once.
    async fn fill(&mut self, pool: &PgPool, client: &Client) -> Result<bool> {
        if self.next > Instant::now() {
            return Ok(false);
        }
        let outstanding: i64 = sqlx::query_scalar(
            "SELECT CASE WHEN EXISTS (SELECT FROM river_queue WHERE name=$1 AND paused_at IS NOT NULL)
                THEN 32 ELSE (SELECT count(*) FROM (SELECT FROM river_job WHERE queue=$1 AND state IN
               ('available','running','scheduled','retryable','pending') LIMIT 32) jobs) END",
        )
        .bind(self.task.queue())
        .fetch_one(pool)
        .await?;
        let limit = (32 - outstanding).min(8);
        if limit == 0 {
            return Ok(false);
        }
        let selection = Selection {
            after: self.after,
            ..Selection::default()
        };
        // Video indexes live on disk. Skip versions River has already seen in
        // bounded pages so a worker restart needn't reinsert every old video.
        let video_kind = match self.task {
            Task::Keyframes => Some("video_keyframes"),
            Task::Trickplay => Some("video_trickplay"),
            _ => None,
        };
        if video_kind.is_some() && !crate::operations::preparation_space().await {
            return Ok(false);
        }
        // Pictures made ahead must not push out the ones made before.
        if self.task == Task::Trickplay && !http::prepared::room_ahead().await? {
            self.next = Instant::now() + Duration::from_secs(300);
            return Ok(false);
        }
        let window = if video_kind.is_some() { 128 } else { limit };
        let page = self.task.page(pool, selection, window).await?;
        let end = page.len() < window as usize;
        let mut known = std::collections::HashSet::new();
        if let Some(kind) = video_kind.filter(|_| !page.is_empty()) {
            let ids: Vec<_> = page.iter().map(|t| t.item_id).collect();
            let stamps: Vec<_> = page.iter().map(|t| &t.stamp).collect();
            // River forgets a finished job after a day; the video step does not.
            // Read the jobs once for the whole page: a lookup per file went
            // through all jobs of the kind each time.
            let seen = sqlx::query_scalar::<_, Uuid>(
                "SELECT p.id FROM unnest($1::uuid[], $2::text[]) p(id,stamp)
                 WHERE EXISTS (SELECT FROM steps m WHERE m.family='video' AND m.file_id=p.id AND m.step=$4
                    AND m.stamp=$5||':'||p.stamp)
                    OR (p.id::text,p.stamp) IN (SELECT j.args->>'item_id',j.args->>'stamp'
                    FROM river_job j WHERE j.kind=$3)",
            )
            .bind(ids)
            .bind(stamps)
            .bind(kind)
            .bind(http::prepared::kind_of(self.task == Task::Trickplay))
            .bind(http::prepared::FORMAT)
            .fetch_all(pool)
            .await?;
            known.extend(seen);
        }
        let mut added = 0;
        for target in page {
            let next = target.item_id;
            if !known.contains(&next) {
                if added == limit {
                    return Ok(false);
                }
                // Unmatched tracks take priority over this walk in ID order.
                let priority = if self.task == Task::Fingerprint { 3 } else { 2 };
                self.task.enqueue_at(client, target, priority).await?;
                added += 1;
            }
            self.after = Some(next);
        }
        if end {
            self.after = None;
            self.next = Instant::now() + Duration::from_secs(300);
            self.first = false;
        }
        Ok(self.first && added == 0)
    }
}

pub(super) async fn maintain(pool: &PgPool) -> Result<()> {
    use Task::*;
    let client = Client::builder(pool.clone()).build()?;
    let mut cursors = [Loudness, Fingerprint, Keyframes, Trickplay].map(|task| Cursor {
        task,
        after: None,
        next: Instant::now(),
        first: true,
    });
    let mut timer = tokio::time::interval(Duration::from_secs(15));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut prepare_all = super::settings::prepare_all();
    let mut albums = Instant::now();
    loop {
        timer.tick().await;
        if prepare_all != super::settings::prepare_all() {
            prepare_all = !prepare_all;
            // Start over so a wider scope does not wait for the next pass.
            for cursor in &mut cursors {
                cursor.after = None;
                cursor.next = Instant::now();
            }
        }
        for cursor in &mut cursors {
            // A start must not wait a tick for each page of finished videos.
            for _ in 0..64 {
                match cursor.fill(pool, &client).await {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => {
                        tracing::warn!(task=?cursor.task,%error,"could not queue media preparation");
                        break;
                    }
                }
            }
        }
        cursors.rotate_left(1);
        // The previews page counts from kept names. Catch them up here, so
        // that it has little left to do.
        for _ in 0..8 {
            match http::prepared::name_due(pool, false).await {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => {
                    tracing::warn!(%error, "could not name preview pictures");
                    break;
                }
            }
        }
        // Albums whose files changed. Reads stored measurements, no media.
        if albums <= Instant::now() {
            albums = Instant::now() + Duration::from_secs(600);
            if let Err(error) = crate::sonic::album::sweep(pool).await {
                tracing::warn!(%error, "could not update album loudness");
            }
        }
    }
}
