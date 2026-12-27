use super::*;
use crate::scheduler::{self, window};
use riverqueue::{Client, database::begin_postgres};

mod work;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .merge(work::routes())
        .api_route(
            "/v1/admin/queues",
            get_with(list_queues, |op| {
                admin(op, "adminQueues")
                    .summary("Inspect River queue state and retained counts")
                    .response::<200, Json<Vec<Queue>>>()
            }),
        )
        .api_route(
            "/v1/admin/queues/{name}",
            put_with(pause, |op| {
                admin(op, "adminPauseQueue")
                    .summary("Pause or resume fetching jobs from one queue")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/work-windows",
            get_with(work_windows, |op| {
                admin(op, "adminWorkWindows")
                    .summary("Read the daily window and the state of each kind of work")
                    .response::<200, Json<WorkWindows>>()
            }),
        )
        .api_route(
            "/v1/admin/work-windows/{kind}",
            put_with(set_work_window, |op| {
                admin(op, "adminSetWorkWindow")
                    .summary("Limit one kind of background work to a daily window")
                    .response::<200, Json<WorkWindows>>()
            })
            .delete_with(clear_work_window, |op| {
                admin(op, "adminClearWorkWindow")
                    .summary("Let one kind of background work run at any time")
                    .response::<200, Json<WorkWindows>>()
            }),
        )
        .api_route(
            "/v1/admin/jobs",
            get_with(jobs, |op| {
                admin(op, "adminJobs")
                    .summary("List recent jobs without raw arguments or exception details")
                    .response_with::<200, Json<Vec<Job>>, _>(total_header)
            })
            .delete_with(remove_finished, |op| {
                admin(op, "adminRemoveFinishedJobs")
                    .summary("Remove completed, cancelled and failed jobs")
                    .response::<200, Json<Removed>>()
            }),
        )
        .api_route(
            "/v1/admin/jobs/waiting/{kind}",
            get_with(waiting, |op| {
                let op = admin(op, "adminWaitingJobs")
                    .summary("Count the waiting jobs of one kind and say what clearing them loses")
                    .response::<200, Json<Waiting>>();
                errors::<404>(op, &["not_found"])
            })
            .delete_with(clear_waiting, |op| {
                let op = admin(op, "adminClearWaitingJobs")
                    .summary("Remove the waiting jobs of one kind, never running ones")
                    .response::<200, Json<Removed>>();
                let op = errors::<404>(op, &["not_found"]);
                errors::<409>(op, &["not_clearable"])
            }),
        )
        .api_route(
            "/v1/admin/jobs/retries",
            post_with(retry_failed, |op| {
                admin(op, "adminRetryFailedJobs")
                    .summary("Retry all failed jobs")
                    .response::<200, Json<Retried>>()
            }),
        )
        .api_route(
            "/v1/admin/jobs/{id}",
            get_with(one_job, |op| {
                admin(op, "adminJob")
                    .summary("Read one retained job by ID")
                    .response::<200, Json<Job>>()
            })
            .post_with(job, |op| {
                let op = admin(op, "adminJobAction")
                    .summary("Cancel, retry, or free a job whose process is gone")
                    .response::<200, Json<Delivery>>();
                errors::<409>(
                    op,
                    &[
                        "job_finalized",
                        "job_held",
                        "not_retryable",
                        "not_running",
                        "run_schedule_again",
                    ],
                )
            }),
        )
        .api_route(
            "/v1/admin/schedules",
            get_with(schedules, |op| {
                admin(op, "adminSchedules")
                    .summary("Read UTC schedules and their last outcome")
                    .response::<200, Json<Vec<scheduler::Schedule>>>()
            }),
        )
        .api_route(
            "/v1/admin/schedules/{name}",
            put_with(set_schedule, |op| {
                admin(op, "adminSetSchedule")
                    .summary("Edit a UTC schedule or pause automatic dispatch")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/schedules/{name}/runs",
            post_with(run, |op| {
                admin(op, "adminRunTask")
                    .summary("Run a task once without changing its schedule")
                    .response::<202, Json<Delivery>>()
            }),
        )
        .api_route(
            "/v1/admin/runs",
            get_with(history, |op| {
                admin(op, "adminTaskHistory")
                    .summary("Read scheduled task history")
                    .response_with::<200, Json<Vec<Run>>, _>(total_header)
            }),
        )
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "QueueStatus")]
pub(super) struct Queue {
    name: String,
    paused: bool,
    #[sqlx(skip)]
    #[serde(flatten)]
    pause: work::Paused,
    registered: bool,
    waiting: i64,
    running: i64,
    completed: i64,
    discarded: i64,
    cancelled: i64,
    oldest_wait_seconds: Option<i64>,
}

pub(super) async fn queues(pool: &PgPool) -> Result<Vec<Queue>> {
    let mut queues: Vec<Queue> = sqlx::query_as("SELECT n.name,q.paused_at IS NOT NULL paused,q.name IS NOT NULL registered,
        count(*) FILTER(WHERE j.state IN ('available','scheduled','pending','retryable')) waiting,
        count(*) FILTER(WHERE j.state='running') running,count(*) FILTER(WHERE j.state='completed') completed,
        count(*) FILTER(WHERE j.state='discarded') discarded,count(*) FILTER(WHERE j.state='cancelled') cancelled,
        floor(extract(epoch FROM now()-min(j.scheduled_at) FILTER(WHERE j.state IN ('available','retryable','scheduled')
            AND j.scheduled_at<now())))::bigint oldest_wait_seconds
        FROM (VALUES ('default'),('library'),('library_processing'),('audio_preparation'),('video_preparation'),('artwork'),('maintenance'),('sonic'),('sonic_levels'),('sonic_now'),('on_screen'),('markers')) n(name)
        LEFT JOIN river_queue q USING(name) LEFT JOIN river_job j ON j.queue=n.name
        GROUP BY n.name,q.name,q.paused_at ORDER BY n.name").fetch_all(pool).await?;
    let mut paused = work::paused(pool).await?;
    for queue in &mut queues {
        queue.pause = paused.remove(&queue.name).unwrap_or_default();
    }
    Ok(queues)
}

/// The queues as the admin page lists them, for `queues list`.
pub(crate) async fn queue_states(pool: &PgPool) -> anyhow::Result<impl Serialize + use<>> {
    queues(pool)
        .await
        .map_err(|_| anyhow::anyhow!("cannot read the queues"))
}

async fn list_queues(_: Admin, State(pool): State<PgPool>) -> Result<Json<Vec<Queue>>> {
    Ok(Json(queues(&pool).await?))
}

#[derive(Deserialize, JsonSchema)]
struct Named {
    name: String,
}
#[derive(Deserialize, JsonSchema)]
struct Pause {
    paused: bool,
}

const QUEUES: [&str; 13] = [
    "default",
    "library",
    "library_processing",
    "maintenance",
    "sonic",
    "sonic_levels",
    "sonic_now",
    "on_screen",
    "markers",
    "audio_preparation",
    "video_preparation",
    "artwork",
    "beside",
];

#[derive(Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
struct QueueFilter {
    /// Limit the action to one queue. Omit for every queue.
    queue: Option<String>,
}

impl QueueFilter {
    fn check(self) -> Result<Option<String>> {
        if self
            .queue
            .as_deref()
            .is_some_and(|name| !QUEUES.contains(&name))
        {
            return Err(invalid());
        }
        Ok(self.queue)
    }
}

#[derive(Serialize, JsonSchema)]
struct Retried {
    retried: u32,
    /// Scheduled tasks, and jobs that an identical waiting or running job replaces.
    skipped: u32,
}

async fn retry_failed(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(input): Json<QueueFilter>,
) -> Result<Json<Retried>> {
    let queue = input.check()?;
    let jobs = client(&pool)?;
    // Failed is River's discarded state. A retryable job already has a next attempt.
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM river_job WHERE state='discarded' AND ($1::text IS NULL OR queue=$1)
         ORDER BY id",
    )
    .bind(&queue)
    .fetch_all(&pool)
    .await?;
    let mut result = Retried {
        retried: 0,
        skipped: 0,
    };
    // One transaction per job, so that one conflict does not undo the others.
    for id in ids {
        let mut tx = begin_postgres(&pool).await.map_err(ApiError::unavailable)?;
        let kind: Option<String> = sqlx::query_scalar(
            "SELECT kind FROM river_job WHERE id=$1 AND state='discarded' FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(kind) = kind else { continue };
        if kind == "maintenance" {
            result.skipped += 1;
            continue;
        }
        match jobs.jobs().retry(id).tx(&mut tx).await {
            // A person asked, so the retry does not wait for a window.
            Ok(_) => window::request(&mut *tx, id).await?,
            Err(riverqueue::Error::Database(sqlx::Error::Database(error)))
                if error.is_unique_violation() =>
            {
                result.skipped += 1;
                continue;
            }
            Err(error) => return Err(ApiError::unavailable(error)),
        }
        if kind == "library_scan" {
            release_scan_run(&mut tx, id).await?;
        }
        tx.commit().await.map_err(ApiError::unavailable)?;
        result.retried += 1;
    }
    let mut tx = pool.begin().await?;
    audit(&mut tx, &actor, "job.all_retried", result.retried).await?;
    tx.commit().await?;
    Ok(Json(result))
}

// River reuses the job ID. Only an explicit retry may release the previous
// attempt's key so redelivery alone cannot rerun a scan.
async fn release_scan_run(conn: &mut PgConnection, id: i64) -> Result<()> {
    sqlx::query(
        "UPDATE task_runs SET job_key=NULL,
            finished_at=coalesce(finished_at,clock_timestamp()),
            outcome=coalesce(outcome,'interrupted')
         WHERE task='library_scan' AND job_key=$1",
    )
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "RemovedJobs")]
struct Removed {
    removed: u64,
}

async fn remove_finished(
    actor: Admin,
    State(pool): State<PgPool>,
    Query(input): Query<QueueFilter>,
) -> Result<Json<Removed>> {
    let queue = input.check()?;
    let mut tx = pool.begin().await?;
    let ids: Vec<i64> = sqlx::query_scalar(
        "DELETE FROM river_job WHERE state IN ('completed','cancelled','discarded')
           AND ($1::text IS NULL OR queue=$1) RETURNING id",
    )
    .bind(&queue)
    .fetch_all(&mut *tx)
    .await?;
    // A run can outlive its worker. Close it while the outcome is still known.
    sqlx::query(
        "UPDATE task_runs SET finished_at=clock_timestamp(),outcome='interrupted'
         WHERE job_key=ANY($1) AND finished_at IS NULL",
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    let removed = ids.len() as u64;
    audit(&mut tx, &actor, "job.finished_removed", removed).await?;
    tx.commit().await?;
    Ok(Json(Removed { removed }))
}

#[derive(Clone, Copy, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Comeback {
    /// The server queues the work again within minutes.
    ByItself,
    /// The next scheduled or requested run does it.
    NextRun,
    /// Automatic jobs come back. Jobs that a person asked for do not.
    Partly,
    Lost,
    /// Clearing is refused: something would stay half done for good.
    Refused,
}

/// What becomes of a kind's work when its waiting jobs are removed.
fn comeback(kind: &str) -> Option<Comeback> {
    Some(match kind {
        // Found again from what the database still lacks.
        "track_loudness"
        | "track_fingerprint"
        | "video_keyframes"
        | "video_trickplay"
        | "library_process"
        | "library_identify"
        | "listenbrainz_scrobble"
        | "lastfm_scrobble" => Comeback::ByItself,
        "library_scan" | "sonic_analysis" | "maintenance" => Comeback::NextRun,
        "detect_markers" => Comeback::Partly,
        // Artwork is still fetched when somebody first looks at it.
        "artwork_warm" | "library_probe" | "reindex" | "probe" | "on_screen" => Comeback::Lost,
        // Nothing else finishes the removal of a library.
        "library_purge" => Comeback::Refused,
        _ => return None,
    })
}

#[derive(Deserialize, JsonSchema)]
struct JobKind {
    kind: String,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "WaitingJobs")]
struct Waiting {
    /// Jobs that have not started, or wait for another attempt.
    waiting: i64,
    comeback: Comeback,
}

async fn waiting(
    _: Admin,
    State(pool): State<PgPool>,
    Path(JobKind { kind }): Path<JobKind>,
) -> Result<Json<Waiting>> {
    let comeback = comeback(&kind).ok_or_else(hidden)?;
    let waiting = sqlx::query_scalar(
        "SELECT count(*) FROM river_job WHERE kind=$1
           AND state IN ('available','scheduled','retryable','pending')",
    )
    .bind(&kind)
    .fetch_one(&pool)
    .await?;
    Ok(Json(Waiting { waiting, comeback }))
}

async fn clear_waiting(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(JobKind { kind }): Path<JobKind>,
) -> Result<Json<Removed>> {
    if comeback(&kind).ok_or_else(hidden)? == Comeback::Refused {
        return Err(conflict("not_clearable"));
    }
    let mut tx = pool.begin().await?;
    // A job that a worker takes meanwhile is running and stays.
    let ids: Vec<i64> = sqlx::query_scalar(
        "DELETE FROM river_job WHERE kind=$1
           AND state IN ('available','scheduled','retryable','pending') RETURNING id",
    )
    .bind(&kind)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE task_runs SET finished_at=greatest(clock_timestamp(),started_at),outcome='cancelled'
         WHERE job_key=ANY($1) AND finished_at IS NULL",
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    let removed = ids.len() as u64;
    audit(
        &mut tx,
        &actor,
        "job.waiting_removed",
        format!("{kind}:{removed}"),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(Removed { removed }))
}

fn client(pool: &PgPool) -> Result<Client> {
    Client::builder(pool.clone())
        .build()
        .map_err(ApiError::unavailable)
}

async fn pause(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Named { name }): Path<Named>,
    Json(input): Json<Pause>,
) -> Result<StatusCode> {
    if !QUEUES.contains(&name.as_str()) {
        return Err(hidden());
    }
    let jobs = client(&pool)?;
    let mut tx = begin_postgres(&pool).await.map_err(ApiError::unavailable)?;
    sqlx::query("SELECT name FROM river_queue WHERE name=$1 FOR UPDATE")
        .bind(&name)
        .fetch_one(&mut *tx)
        .await?;
    let action = if input.paused {
        jobs.queues()
            .pause(&name)
            .tx(&mut tx)
            .await
            .map_err(ApiError::unavailable)?;
        "queue.paused"
    } else {
        jobs.queues()
            .resume(&name)
            .tx(&mut tx)
            .await
            .map_err(ApiError::unavailable)?;
        "queue.resumed"
    };
    audit(&mut tx, &actor, action, name).await?;
    tx.commit().await.map_err(ApiError::unavailable)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, JsonSchema)]
struct WorkWindows {
    /// The time of the answer.
    now: crate::Timestamp,
    /// The server's local time minus UTC, in minutes, at `now`.
    utc_offset_minutes: i32,
    kinds: Vec<WorkKind>,
}

#[derive(Serialize, JsonSchema)]
struct WorkKind {
    #[schemars(extend("enum" = ["library_scans","maintenance","music_analysis","skip_markers","audio_preparation","video_preparation","artwork","saving"]))]
    kind: &'static str,
    /// The River queue of this kind.
    queue: &'static str,
    /// Null when the work runs at any time.
    window: Option<DailyWindow>,
    /// True inside the window, and always without one.
    open: bool,
    /// The next opening. Null without a window.
    opens_at: Option<crate::Timestamp>,
    /// The next closing. Null without a window.
    closes_at: Option<crate::Timestamp>,
    /// True when an administrator paused the queue.
    paused: bool,
    #[serde(flatten)]
    pause: work::Paused,
    waiting: i64,
    running: i64,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DailyWindow {
    /// Server local time as `HH:MM`. Work can start from this time.
    start: String,
    /// Server local time as `HH:MM`. No work starts from this time. An earlier
    /// time than `start` crosses midnight.
    end: String,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "JobKindPath")]
struct Kind {
    kind: String,
}

async fn work_window_report(
    conn: &mut PgConnection,
    pauses: std::collections::HashMap<String, work::Paused>,
) -> Result<WorkWindows> {
    let now: crate::Timestamp = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    let local = now.with_timezone(&chrono::Local);
    let windows = window::load(&mut *conn).await?;
    let queues: Vec<(String, bool, i64, i64)> = sqlx::query_as(
        "SELECT n.name,
            EXISTS(SELECT FROM river_queue q WHERE q.name=n.name AND q.paused_at IS NOT NULL),
            (SELECT count(*) FROM river_job j WHERE j.queue=n.name
                AND j.state IN ('available','scheduled','pending','retryable')),
            (SELECT count(*) FROM river_job j WHERE j.queue=n.name AND j.state='running')
         FROM unnest($1::text[]) n(name)",
    )
    .bind(window::KINDS.map(|(_, queue)| queue).as_slice())
    .fetch_all(&mut *conn)
    .await?;
    let kinds = window::KINDS
        .into_iter()
        .map(|(kind, queue)| {
            let window = windows.iter().find(|(name, _)| *name == kind);
            let times = window.map(|(_, window)| window.at(local));
            let counts = queues.iter().find(|row| row.0 == queue);
            WorkKind {
                kind,
                queue,
                window: window.map(|(_, window)| DailyWindow {
                    start: window::clock(window.start),
                    end: window::clock(window.end),
                }),
                open: times.as_ref().is_none_or(|times| times.open),
                opens_at: times.as_ref().map(|times| times.opens_at),
                closes_at: times.as_ref().map(|times| times.closes_at),
                paused: counts.is_some_and(|row| row.1),
                pause: pauses.get(queue).cloned().unwrap_or_default(),
                waiting: counts.map_or(0, |row| row.2),
                running: counts.map_or(0, |row| row.3),
            }
        })
        .collect();
    Ok(WorkWindows {
        now,
        utc_offset_minutes: local.offset().local_minus_utc() / 60,
        kinds,
    })
}

async fn work_windows(_: Admin, State(pool): State<PgPool>) -> Result<Json<WorkWindows>> {
    let pauses = work::paused(&pool).await?;
    let mut conn = pool.acquire().await?;
    Ok(Json(work_window_report(&mut conn, pauses).await?))
}

async fn change_work_window(
    actor: Admin,
    pool: PgPool,
    kind: String,
    value: Option<window::Window>,
) -> Result<Json<WorkWindows>> {
    if !window::KINDS.iter().any(|(name, _)| *name == kind) {
        return Err(hidden());
    }
    let mut tx = pool.begin().await?;
    window::save(&mut tx, &kind, value)
        .await
        .map_err(ApiError::unavailable)?;
    let now = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    // A wider window releases its waiting jobs at once.
    window::wake(&mut tx, now).await?;
    let subject = match value {
        Some(value) => format!(
            "{kind} {}-{}",
            window::clock(value.start),
            window::clock(value.end)
        ),
        None => format!("{kind} any time"),
    };
    audit(&mut tx, &actor, "work_window.configured", subject).await?;
    let report = work_window_report(&mut tx, work::paused(&pool).await?).await?;
    tx.commit().await?;
    Ok(Json(report))
}

async fn set_work_window(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Kind { kind }): Path<Kind>,
    Json(data): Json<DailyWindow>,
) -> Result<Json<WorkWindows>> {
    let value = window::minutes(&data.start)
        .zip(window::minutes(&data.end))
        .and_then(|(start, end)| window::Window::new(start, end))
        .ok_or_else(invalid)?;
    change_work_window(actor, pool, kind, Some(value)).await
}

async fn clear_work_window(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Kind { kind }): Path<Kind>,
) -> Result<Json<WorkWindows>> {
    change_work_window(actor, pool, kind, None).await
}

#[derive(Default, Deserialize, JsonSchema)]
struct JobFilter {
    offset: Option<i64>,
    /// Include the filtered total in the X-Total-Count header.
    include_total: Option<bool>,
    queue: Option<String>,
    state: Option<String>,
    kind: Option<String>,
    before: Option<i64>,
    limit: Option<i64>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Job {
    id: i64,
    marker_processed: Option<i32>,
    marker_reused: Option<i32>,
    marker_failed: Option<i32>,
    /// Markers made on this server.
    marker_detected: Option<i32>,
    /// Markers that online services gave.
    marker_online: Option<i32>,
    queue: String,
    #[schemars(extend("enum" = ["probe","library_scan","library_identify","library_process","library_probe","maintenance","sonic_analysis","detect_markers","track_loudness","track_fingerprint","video_keyframes","video_trickplay","artwork_warm","on_screen","listenbrainz_scrobble","lastfm_scrobble","library_purge","reindex"]))]
    kind: String,
    #[schemars(extend("enum" = ["available","scheduled","running","completed","cancelled","discarded","pending","retryable"]))]
    state: String,
    attempt: i32,
    max_attempts: i32,
    created_at: crate::Timestamp,
    scheduled_at: crate::Timestamp,
    attempted_at: Option<crate::Timestamp>,
    finalized_at: Option<crate::Timestamp>,
    task: Option<String>,
    library_id: Option<Uuid>,
    /// The title, song or season that the job works on.
    about: Option<String>,
    /// What the last failed attempt of a media job reported.
    reason: Option<String>,
    /// The code of `reason` where it is one of the server's own. Null for what
    /// a media tool wrote.
    #[sqlx(rename = "reason", try_from = "Option<String>")]
    #[schemars(with = "Option<String>", extend("enum" = ["file_changed","timed_out","no_video","not_playable","audio_unreadable","audio_too_short",null]))]
    reason_code: OwnReason,
    #[schemars(extend("enum" = ["root_offline","empty_library","changed_during_scan","inspection_failed","database_error","io_error","scan_failed","source_unavailable","decode_failed","silent_audio","model_setup_failed","analysis_failed","job_failed",null]))]
    error_code: Option<String>,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
#[serde(transparent)]
struct OwnReason(Option<&'static str>);

impl From<Option<String>> for OwnReason {
    /// A reason is the job, " failed: " and the chain of causes, the deepest
    /// last.
    fn from(reason: Option<String>) -> Self {
        let Some(reason) = reason else {
            return Self(None);
        };
        let tool = reason.contains("media tool ") && !reason.contains("media tool timed out");
        Self(if tool {
            None
        } else if reason.contains("timed out") {
            Some("timed_out")
        } else if reason.contains("audio decode failed") {
            Some("audio_unreadable")
        } else {
            [
                ("file changed", "file_changed"),
                ("source changed", "file_changed"),
                ("no video", "no_video"),
                ("not_playable", "not_playable"),
                ("need at least half a second of audio", "audio_too_short"),
            ]
            .into_iter()
            .find(|(text, _)| reason.ends_with(text))
            .map(|(_, code)| code)
        })
    }
}

#[test]
fn own_reasons_of_jobs_have_codes() {
    let code = |text: &str| OwnReason::from(Some(text.to_owned())).0;
    for (text, wanted) in [
        ("track_loudness failed: file changed", Some("file_changed")),
        (
            "track_fingerprint failed: audio decode failed",
            Some("audio_unreadable"),
        ),
        (
            "video_keyframes failed: the file cannot be prepared: no video",
            Some("no_video"),
        ),
        (
            "video_trickplay failed: media tool timed out after 60 s: deadline has elapsed",
            Some("timed_out"),
        ),
        (
            "video_trickplay failed: media tool exit status: 1: connection timed out",
            None,
        ),
    ] {
        assert_eq!(code(text), wanted, "{text}");
    }
}

async fn jobs(
    _: Admin,
    State(pool): State<PgPool>,
    Query(q): Query<JobFilter>,
) -> Result<List<Job>> {
    let total = if q.include_total == Some(true) {
        Some(
            sqlx::query_scalar(
                "SELECT count(*) FROM river_job WHERE ($1::text IS NULL OR queue=$1) AND
         ($2::text IS NULL OR state::text=$2) AND ($3::text IS NULL OR kind=$3)",
            )
            .bind(&q.queue)
            .bind(&q.state)
            .bind(&q.kind)
            .fetch_one(&pool)
            .await?,
        )
    } else {
        None
    };
    Ok(page(find_jobs(&pool, q, None).await?, total))
}
async fn one_job(
    _: Admin,
    State(pool): State<PgPool>,
    Path(JobId { id }): Path<JobId>,
) -> Result<Json<Job>> {
    find_jobs(&pool, JobFilter::default(), Some(&[id]))
        .await?
        .pop()
        .map(Json)
        .ok_or_else(hidden)
}
/// Jobs by the filter, or only the named ones.
async fn find_jobs(pool: &PgPool, q: JobFilter, ids: Option<&[i64]>) -> Result<Vec<Job>> {
    Ok(sqlx::query_as("SELECT j.id,j.queue,j.kind,j.state::text,j.attempt::integer,j.max_attempts::integer,
        j.created_at,j.scheduled_at,j.attempted_at,j.finalized_at,
        t.task,l.id AS library_id,
        coalesce(
          (SELECT coalesce(p.title||' · ','')||e.title FROM entity_files s JOIN entities e ON e.id=s.entity_id
             LEFT JOIN entities p ON p.id=e.parent_id
             WHERE s.file_id=(CASE WHEN j.kind IN ('track_loudness','track_fingerprint','video_keyframes','video_trickplay','on_screen')
               THEN j.args->>'item_id' END)::uuid ORDER BY e.id LIMIT 1),
          (SELECT coalesce(p.title||' · ','')||e.title FROM entities e LEFT JOIN entities p ON p.id=e.parent_id
             WHERE e.id=(CASE j.kind WHEN 'artwork_warm' THEN j.args->>'item_id' WHEN 'detect_markers' THEN j.args->>'season' END)::uuid)
        ) AS about,
        CASE WHEN j.state IN ('discarded','retryable')
          AND j.kind IN ('track_loudness','track_fingerprint','video_keyframes','video_trickplay','on_screen')
          THEN j.errors[array_length(j.errors,1)]->>'error' END AS reason,
        CASE WHEN j.kind='detect_markers' THEN t.processed_count::integer END marker_processed,
        CASE WHEN j.kind='detect_markers' THEN t.reused_count::integer END marker_reused,
        CASE WHEN j.kind='detect_markers' THEN t.failed_count::integer END marker_failed,
        CASE WHEN j.kind='detect_markers' THEN t.detected_count::integer END marker_detected,
        CASE WHEN j.kind='detect_markers' THEN t.online_count::integer END marker_online,
        CASE WHEN j.state='discarded' OR t.outcome='failed' THEN 'job_failed' END AS error_code
        FROM (SELECT * FROM river_job j
            WHERE ($1::text IS NULL OR j.queue=$1) AND ($2::text IS NULL OR j.state::text=$2)
            AND ($3::text IS NULL OR j.kind=$3) AND ($4::bigint IS NULL OR j.id<$4)
            AND ($6::bigint[] IS NULL OR j.id=ANY($6))
            ORDER BY j.id DESC LIMIT $5 OFFSET $7) j
        LEFT JOIN task_runs t ON t.job_key=j.id
        LEFT JOIN libraries l ON l.removed_at IS NULL AND (l.id=t.library_id OR (
            j.kind IN ('library_scan','library_identify','library_process','library_probe','sonic_analysis','detect_markers','track_loudness','track_fingerprint','video_keyframes','video_trickplay','artwork_warm','on_screen')
            AND l.id::text=coalesce(j.args->>'library_id',j.args->>'id')))
        ORDER BY j.id DESC")
        .bind(q.queue).bind(q.state).bind(q.kind).bind(q.before).bind(limit(q.limit)).bind(ids).bind(offset(q.offset,q.before)?).fetch_all(pool).await?)
}

#[derive(Deserialize, JsonSchema)]
struct JobId {
    id: i64,
}
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[derive(PartialEq)]
#[schemars(rename = "JobOperation")]
enum Action {
    Cancel,
    Retry,
    /// Free a running job whose process is gone.
    Rescue,
}
#[derive(Deserialize, JsonSchema)]
struct JobAction {
    action: Action,
}
#[derive(Serialize, JsonSchema)]
struct Delivery {
    job_id: i64,
    #[schemars(extend("enum" = ["available","scheduled","running","completed","cancelled","discarded","pending","retryable"]))]
    state: String,
}

async fn job(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(JobId { id }): Path<JobId>,
    Json(input): Json<JobAction>,
) -> Result<Json<Delivery>> {
    if input.action == Action::Rescue {
        return rescue(actor, pool, id).await;
    }
    let jobs = client(&pool)?;
    let mut tx = begin_postgres(&pool).await.map_err(ApiError::unavailable)?;
    let (kind, state): (String, String) =
        sqlx::query_as("SELECT kind,state::text FROM river_job WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    let (row, action) = match input.action {
        Action::Rescue => unreachable!("handled above"),
        Action::Retry => {
            if kind == "maintenance" {
                return Err(conflict("run_schedule_again"));
            }
            if !matches!(state.as_str(), "discarded" | "cancelled" | "retryable") {
                return Err(conflict("not_retryable"));
            }
            let job = jobs
                .jobs()
                .retry(id)
                .tx(&mut tx)
                .await
                .map_err(ApiError::unavailable)?;
            if kind == "library_scan" {
                release_scan_run(&mut tx, id).await?;
            }
            window::request(&mut *tx, id).await?;
            (job, "job.retried")
        }
        Action::Cancel => {
            if matches!(state.as_str(), "discarded" | "completed" | "cancelled") {
                return Err(conflict("job_finalized"));
            }
            let job = jobs
                .jobs()
                .cancel(id)
                .tx(&mut tx)
                .await
                .map_err(ApiError::unavailable)?;
            if job.state.as_str() == "cancelled" {
                sqlx::query("UPDATE task_runs SET finished_at=clock_timestamp(),outcome='cancelled' WHERE job_key=$1 AND finished_at IS NULL")
                    .bind(id).execute(&mut *tx).await?;
            }
            (job, "job.cancel_requested")
        }
    };
    audit(&mut tx, &actor, action, id).await?;
    tx.commit().await.map_err(ApiError::unavailable)?;
    Ok(Json(Delivery {
        job_id: id,
        state: row.state.as_str().into(),
    }))
}

/// Free a running job whose process is gone, on the same proof as the
/// server's own pass. Takes about ten seconds.
async fn rescue(actor: Admin, pool: PgPool, id: i64) -> Result<Json<Delivery>> {
    let state: String = sqlx::query_scalar("SELECT state::text FROM river_job WHERE id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    if state != "running" {
        return Err(conflict("not_running"));
    }
    let freed = crate::jobs::abandoned::free(&pool, Some(id))
        .await
        .map_err(ApiError::unavailable)?;
    let Some((job_id, state)) = freed.into_iter().next() else {
        return Err(conflict("job_held"));
    };
    let mut tx = pool.begin().await?;
    audit(&mut tx, &actor, "job.rescued", id).await?;
    tx.commit().await?;
    Ok(Json(Delivery { job_id, state }))
}

async fn schedules(_: Admin, State(pool): State<PgPool>) -> Result<Json<Vec<scheduler::Schedule>>> {
    Ok(Json(scheduler::schedules(&pool).await?))
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "ScheduleSettings")]
struct Schedule {
    /// Omit to keep the current pause state when changing the expression.
    enabled: Option<bool>,
    expression: Option<String>,
}
async fn set_schedule(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Named { name }): Path<Named>,
    Json(data): Json<Schedule>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    if data.expression.is_none() && data.enabled.is_none() {
        return Err(invalid());
    }
    if let Some(spec) = data.expression.as_deref() {
        scheduler::next(spec, chrono::Utc::now().timestamp()).map_err(|_| invalid())?;
    }
    scheduler::configure(&mut tx, &name, data.expression.as_deref(), data.enabled).await?;
    audit(&mut tx, &actor, "schedule.configured", name).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn run(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Named { name }): Path<Named>,
) -> Result<(StatusCode, Json<Delivery>)> {
    let mut tx = begin_postgres(&pool).await?;
    if !scheduler::known(&name) {
        return Err(hidden());
    }
    let job_id = scheduler::tick_in(&mut tx, &client(&pool)?, Some(&name))
        .await
        .map_err(ApiError::unavailable)?
        .into_iter()
        .next()
        .ok_or_else(|| conflict("task_active"))?;
    let state = sqlx::query_scalar("SELECT state::text FROM river_job WHERE id=$1")
        .bind(job_id)
        .fetch_one(&mut *tx)
        .await?;
    audit(&mut tx, &actor, "task.requested", job_id).await?;
    tx.commit().await?;
    Ok((StatusCode::ACCEPTED, Json(Delivery { job_id, state })))
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Run {
    job_id: i64,
    name: String,
    queued_at: crate::Timestamp,
    started_at: Option<crate::Timestamp>,
    finished_at: Option<crate::Timestamp>,
    #[schemars(extend("enum" = ["available","scheduled","running","completed","cancelled","discarded","pending","retryable","interrupted","failed"]))]
    state: String,
    affected: Option<i64>,
}
async fn history(_: Admin, State(pool): State<PgPool>, Query(p): Query<Page>) -> Result<List<Run>> {
    let total = if p.include_total == Some(true) {
        Some(
            sqlx::query_scalar(
                "SELECT count(*) FROM task_runs WHERE library_id IS NULL AND job_key IS NOT NULL",
            )
            .fetch_one(&pool)
            .await?,
        )
    } else {
        None
    };
    Ok(page(sqlx::query_as("SELECT r.job_key AS job_id,r.task AS name,r.queued_at,r.started_at,r.finished_at,
        coalesce(r.outcome,j.state::text,'interrupted') state,
        CASE WHEN r.finished_at IS NOT NULL THEN r.changed_count END AS affected
        FROM task_runs r LEFT JOIN river_job j ON j.id=r.job_key
        WHERE r.library_id IS NULL AND r.job_key IS NOT NULL AND ($1::bigint IS NULL OR r.job_key<$1)
        ORDER BY r.job_key DESC LIMIT $2 OFFSET $3")
        .bind(p.before).bind(limit(p.limit)).bind(offset(p.offset,p.before)?).fetch_all(&pool).await?,total))
}
