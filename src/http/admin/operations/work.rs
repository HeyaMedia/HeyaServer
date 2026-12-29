//! Background work: everything one page needs in a single answer, who paused
//! what, and pausing or resuming several queues together.

use std::collections::HashMap;

use super::*;
use crate::jobs::settings::{self, MOST_SONIC_TRACKS, default_sonic_tracks};

/// The running jobs that the answer lists.
const RUNNING: i64 = 50;
const SONIC_QUEUE: &str = "sonic";

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/work",
            get_with(work, |op| {
                admin(op, "adminWork")
                    .summary("Read all queues, schedules, windows and running jobs at once")
                    .response::<200, Json<Work>>()
            }),
        )
        .api_route(
            "/v1/admin/queues",
            put_with(pause_several, |op| {
                let op = admin(op, "adminPauseQueues")
                    .summary("Pause or resume the named queues, all of them or none");
                let op = errors::<400>(op, &["invalid_input", "confirmation_required"]);
                errors::<404>(op, &["not_found"]).response::<200, Json<Changed>>()
            }),
        )
}

/// Why a queue stands still. All empty for a queue that is not paused.
#[derive(Clone, Default, Serialize, JsonSchema, sqlx::FromRow)]
pub(super) struct Paused {
    paused_since: Option<crate::Timestamp>,
    /// The account that paused it. Null when the server's log no longer says.
    paused_by: Option<String>,
    /// It was paused together with the others, by "pause all".
    paused_with_all: bool,
}

/// The paused queues by name. The latest pause in the log says who and how.
pub(super) async fn paused(pool: &PgPool) -> sqlx::Result<HashMap<String, Paused>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        name: String,
        #[sqlx(flatten)]
        paused: Paused,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT q.name,q.paused_at AS paused_since,a.username AS paused_by,
            coalesce(e.object_type='queue_all',false) AS paused_with_all
         FROM river_queue q
         LEFT JOIN LATERAL (
             SELECT account_id,object_type FROM audit_log
             WHERE created_at>=q.paused_at-interval '1 second' AND action='queue.paused'
               AND object_key=q.name
             ORDER BY created_at DESC LIMIT 1
         ) e ON true
         LEFT JOIN accounts a ON a.id=e.account_id
         WHERE q.paused_at IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|row| (row.name, row.paused)).collect())
}

#[derive(Serialize, JsonSchema)]
struct Work {
    /// The time of the answer.
    now: crate::Timestamp,
    /// The server's local time minus UTC, in minutes, at `now`.
    utc_offset_minutes: i32,
    queues: Vec<WorkQueue>,
    schedules: Vec<scheduler::Schedule>,
    /// The running jobs, newest first, at most 50. Each queue counts them all.
    jobs: Vec<Job>,
    /// The unfinished library scans, as `/v1/admin/scans` reports them.
    scans: Vec<crate::http::admin::libraries::Attempt>,
    matching: Matching,
}

#[derive(Serialize, JsonSchema)]
struct WorkQueue {
    queue: &'static str,
    paused: bool,
    #[serde(flatten)]
    pause: Paused,
    waiting: i64,
    running: i64,
    /// Failed jobs that are still kept.
    failed: i64,
    oldest_wait_seconds: Option<i64>,
    /// Jobs that each worker process runs at once.
    workers: usize,
    default_workers: usize,
    max_workers: usize,
    /// The kind that `/v1/admin/work-windows/{kind}` takes. Null for a queue
    /// without a window.
    window_kind: Option<&'static str>,
    /// Null when the work runs at any time.
    window: Option<DailyWindow>,
    /// True inside the window, and always without one.
    open: bool,
    opens_at: Option<crate::Timestamp>,
    closes_at: Option<crate::Timestamp>,
}

/// Matching titles with the metadata service. It has no queue of its own.
#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Matching {
    /// Titles that wait for an answer.
    pending: i64,
    failed: i64,
    last_sync_at: Option<crate::Timestamp>,
    next_poll: Option<crate::Timestamp>,
}

#[derive(sqlx::FromRow)]
struct Counts {
    queue: String,
    waiting: i64,
    running: i64,
    failed: i64,
    oldest_wait_seconds: Option<i64>,
}

async fn work(_: Admin, State(pool): State<PgPool>) -> Result<Json<Work>> {
    // Finished jobs are left out, so the index on the state does the counting.
    let counts = sqlx::query_as::<_, Counts>(
        "SELECT queue,
            count(*) FILTER(WHERE state IN ('available','scheduled','pending','retryable')) waiting,
            count(*) FILTER(WHERE state='running') running,
            count(*) FILTER(WHERE state='discarded') failed,
            floor(extract(epoch FROM now()-min(scheduled_at) FILTER(
                WHERE state IN ('available','retryable','scheduled') AND scheduled_at<now())))::bigint
                oldest_wait_seconds
         FROM river_job
         WHERE state IN ('available','scheduled','pending','retryable','running','discarded')
         GROUP BY queue",
    )
    .fetch_all(&pool);
    let matching = sqlx::query_as::<_, Matching>(
        "SELECT
            (SELECT count(*) FROM entity_metadata m WHERE match_state IN ('queued','pending')
                AND (SELECT e.available FROM entities e WHERE e.id=m.entity_id)) pending,
            (SELECT count(*) FROM entity_metadata WHERE match_state='failed') failed,
            (SELECT max(last_sync_at) FROM passes WHERE pass_type='feed') last_sync_at,
            (SELECT next_retry_at FROM entity_metadata m
                WHERE next_retry_at IS NOT NULL AND (SELECT e.available FROM entities e WHERE e.id=m.entity_id)
                ORDER BY next_retry_at LIMIT 1) next_poll",
    )
    .fetch_one(&pool);
    // Found through the index on the state; the list below compares it as text.
    let running = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM river_job WHERE state='running' ORDER BY id DESC LIMIT $1",
    )
    .bind(RUNNING)
    .fetch_all(&pool);
    let now =
        sqlx::query_scalar::<_, crate::Timestamp>("SELECT clock_timestamp()").fetch_one(&pool);
    let scans = crate::http::admin::libraries::unfinished(&pool);
    let (now, scans, running, counts, matching, paused, windows, schedules, config) = tokio::try_join!(
        now,
        scans,
        running,
        counts,
        matching,
        paused(&pool),
        window::load(&pool),
        scheduler::schedules(&pool),
        async {
            settings::load(&pool)
                .await
                .map_err(|_| sqlx::Error::Protocol("engine settings".into()))
        },
    )?;
    let jobs = if running.is_empty() {
        Vec::new()
    } else {
        find_jobs(&pool, JobFilter::default(), Some(&running)).await?
    };
    let local = now.with_timezone(&chrono::Local);
    let queues = QUEUES
        .into_iter()
        .map(|queue| {
            let count = counts.iter().find(|row| row.queue == queue);
            let (workers, default_workers, max_workers) = if queue == SONIC_QUEUE {
                (
                    config.sonic_tracks,
                    default_sonic_tracks(),
                    MOST_SONIC_TRACKS,
                )
            } else {
                settings::QUEUES
                    .iter()
                    .zip(config.workers)
                    .find(|(known, _)| known.name == queue)
                    .map_or((0, 0, 0), |(known, now)| (now, known.default, known.max))
            };
            let kind = window::KINDS.iter().find(|(_, held)| *held == queue);
            let kind = kind.map(|(kind, _)| *kind);
            let window = windows.iter().find(|(name, _)| Some(*name) == kind);
            let times = window.map(|(_, window)| window.at(local));
            let pause = paused.get(queue);
            WorkQueue {
                queue,
                paused: pause.is_some(),
                pause: pause.cloned().unwrap_or_default(),
                waiting: count.map_or(0, |row| row.waiting),
                running: count.map_or(0, |row| row.running),
                failed: count.map_or(0, |row| row.failed),
                oldest_wait_seconds: count.and_then(|row| row.oldest_wait_seconds),
                workers,
                default_workers,
                max_workers,
                window_kind: kind,
                window: window.map(|(_, window)| DailyWindow {
                    start: window::clock(window.start),
                    end: window::clock(window.end),
                }),
                open: times.as_ref().is_none_or(|times| times.open),
                opens_at: times.as_ref().map(|times| times.opens_at),
                closes_at: times.as_ref().map(|times| times.closes_at),
            }
        })
        .collect();
    Ok(Json(Work {
        now,
        utc_offset_minutes: local.offset().local_minus_utc() / 60,
        queues,
        schedules,
        jobs,
        scans,
        matching,
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "QueueChanges")]
struct Several {
    /// The queues by name. There is no value for "all of them".
    #[schemars(length(min = 1))]
    queues: Vec<String>,
    paused: bool,
    /// Must be true to resume.
    #[serde(default)]
    confirm_resume: bool,
    /// This pause is "pause all": each queue it stops carries the mark.
    #[serde(default)]
    all: bool,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "QueuesChanged")]
struct Changed {
    /// The queues that changed. One that already was so is left alone.
    queues: Vec<String>,
}

async fn pause_several(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(mut input): Json<Several>,
) -> Result<Json<Changed>> {
    input.queues.sort();
    input.queues.dedup();
    if input.queues.is_empty() {
        return Err(invalid());
    }
    if input
        .queues
        .iter()
        .any(|name| !QUEUES.contains(&name.as_str()))
    {
        return Err(hidden());
    }
    if !input.paused && !input.confirm_resume {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "confirmation_required",
        ));
    }
    let jobs = client(&pool)?;
    let mut tx = begin_postgres(&pool).await.map_err(ApiError::unavailable)?;
    let found: Vec<(String, bool)> = sqlx::query_as(
        "SELECT name,paused_at IS NOT NULL FROM river_queue WHERE name=ANY($1)
         ORDER BY name FOR UPDATE",
    )
    .bind(&input.queues)
    .fetch_all(&mut *tx)
    .await?;
    if found.len() != input.queues.len() {
        return Err(hidden());
    }
    let mut changed = Vec::new();
    for (name, paused) in found {
        // A queue that somebody paused before keeps its own mark.
        if paused == input.paused {
            continue;
        }
        let action = if input.paused {
            jobs.queues().pause(&name).tx(&mut tx).await
        } else {
            jobs.queues().resume(&name).tx(&mut tx).await
        };
        action.map_err(ApiError::unavailable)?;
        sqlx::query(
            "INSERT INTO audit_log(account_id,action,object_type,object_key) VALUES($1,$2,$3,$4)",
        )
        .bind(actor.0.user)
        .bind(if input.paused {
            "queue.paused"
        } else {
            "queue.resumed"
        })
        .bind(if input.paused && input.all {
            "queue_all"
        } else {
            "queue"
        })
        .bind(&name)
        .execute(&mut *tx)
        .await?;
        changed.push(name);
    }
    tx.commit().await.map_err(ApiError::unavailable)?;
    Ok(Json(Changed { queues: changed }))
}
