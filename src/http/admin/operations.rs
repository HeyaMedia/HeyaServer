use super::*;
use crate::scheduler::{self, window};
use riverqueue::{Client, database::begin_postgres};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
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
            "/v1/admin/work-hours",
            get_with(work_hours, |op| {
                admin(op, "adminWorkHours")
                    .summary("Read the work hours and the queues that they hold")
                    .response::<200, Json<WorkHours>>()
            })
            .put_with(set_work_hours, |op| {
                admin(op, "adminSetWorkHours")
                    .summary("Choose when heavy background work runs")
                    .response::<200, Json<WorkHours>>()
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
                admin(op, "adminJobAction")
                    .summary("Cancel work or retry a failed or cancelled job")
                    .response::<200, Json<Delivery>>()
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
    registered: bool,
    waiting: i64,
    running: i64,
    completed: i64,
    discarded: i64,
    cancelled: i64,
    oldest_wait_seconds: Option<i64>,
}

pub(super) async fn queues(pool: &PgPool) -> Result<Vec<Queue>> {
    Ok(sqlx::query_as("SELECT n.name,q.paused_at IS NOT NULL paused,q.name IS NOT NULL registered,
        count(*) FILTER(WHERE j.state IN ('available','scheduled','pending','retryable')) waiting,
        count(*) FILTER(WHERE j.state='running') running,count(*) FILTER(WHERE j.state='completed') completed,
        count(*) FILTER(WHERE j.state='discarded') discarded,count(*) FILTER(WHERE j.state='cancelled') cancelled,
        floor(extract(epoch FROM now()-min(j.scheduled_at) FILTER(WHERE j.state IN ('available','retryable','scheduled')
            AND j.scheduled_at<now())))::bigint oldest_wait_seconds
        FROM (VALUES ('default'),('library'),('library_processing'),('audio_preparation'),('video_preparation'),('artwork'),('maintenance'),('sonic'),('markers')) n(name)
        LEFT JOIN river_queue q USING(name) LEFT JOIN river_job j ON j.queue=n.name
        GROUP BY n.name,q.name,q.paused_at ORDER BY n.name").fetch_all(pool).await?)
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

const QUEUES: [&str; 9] = [
    "default",
    "library",
    "library_processing",
    "maintenance",
    "sonic",
    "markers",
    "audio_preparation",
    "video_preparation",
    "artwork",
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
            Ok(_) => {}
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
    // Work hours must not resume or forget what an administrator chose.
    window::release(&mut tx, &name)
        .await
        .map_err(ApiError::unavailable)?;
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
struct WorkHours {
    enabled: bool,
    /// Minutes after midnight UTC, from 0 to 1439. Work starts at this time.
    start: u16,
    /// Minutes after midnight UTC, from 0 to 1439. Work stops at this time.
    end: u16,
    /// The queues that the server holds outside the work hours.
    #[schemars(extend("items" = {"type":"string","enum":["sonic","markers","audio_preparation","video_preparation"]}))]
    queues: Vec<String>,
    /// True inside the work hours, and always while they are off.
    open: bool,
    /// The queues that work hours paused and will resume.
    held: Vec<String>,
    /// The next time the window opens or closes. Null while off.
    next_change: Option<crate::Timestamp>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetWorkHours {
    enabled: bool,
    /// Minutes after midnight UTC, from 0 to 1439.
    start: i64,
    /// Minutes after midnight UTC, from 0 to 1439. Not equal to `start`. An
    /// earlier time than `start` crosses midnight.
    end: i64,
    /// At least one of `sonic`, `markers`, `audio_preparation` and
    /// `video_preparation`.
    queues: Vec<String>,
}

async fn work_hours_report(conn: &mut PgConnection) -> Result<WorkHours> {
    let now = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    let state = window::state(conn, now).await?;
    let owned = |names: Vec<&str>| names.into_iter().map(str::to_owned).collect();
    Ok(WorkHours {
        enabled: state.settings.enabled,
        start: state.settings.start,
        end: state.settings.end,
        queues: owned(state.settings.queues),
        open: state.open,
        held: owned(state.held),
        next_change: state.next_change,
    })
}

async fn work_hours(_: Admin, State(pool): State<PgPool>) -> Result<Json<WorkHours>> {
    let mut conn = pool.acquire().await?;
    Ok(Json(work_hours_report(&mut conn).await?))
}

async fn set_work_hours(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(data): Json<SetWorkHours>,
) -> Result<Json<WorkHours>> {
    let minute = |value: i64| {
        u16::try_from(value)
            .ok()
            .filter(|minute| *minute < 1440)
            .ok_or_else(invalid)
    };
    let (start, end) = (minute(data.start)?, minute(data.end)?);
    let known = |name: &String| window::QUEUES.contains(&name.as_str());
    if start == end || data.queues.is_empty() || !data.queues.iter().all(known) {
        return Err(invalid());
    }
    let settings = window::Settings {
        enabled: data.enabled,
        start,
        end,
        queues: window::QUEUES
            .into_iter()
            .filter(|queue| data.queues.iter().any(|name| name == queue))
            .collect(),
    };
    let jobs = client(&pool)?;
    let mut tx = begin_postgres(&pool).await.map_err(ApiError::unavailable)?;
    window::save(&mut tx, &settings)
        .await
        .map_err(ApiError::unavailable)?;
    let now = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    window::apply(&mut tx, &jobs, now)
        .await
        .map_err(ApiError::unavailable)?;
    let subject = format!(
        "enabled={} start={start} end={end} queues={}",
        settings.enabled,
        settings.queues.join(",")
    );
    audit(&mut tx, &actor, "work_hours.configured", subject).await?;
    let report = work_hours_report(&mut tx).await?;
    tx.commit().await.map_err(ApiError::unavailable)?;
    Ok(Json(report))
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
    marker_detected: Option<i32>,
    queue: String,
    #[schemars(extend("enum" = ["probe","library_scan","library_identify","library_process","library_probe","maintenance","sonic_analysis","detect_markers","track_loudness","track_fingerprint","video_keyframes","video_trickplay","artwork_warm","listenbrainz_scrobble"]))]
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
    #[schemars(extend("enum" = ["root_offline","empty_library","changed_during_scan","inspection_failed","database_error","io_error","scan_failed","source_unavailable","decode_failed","silent_audio","model_setup_failed","analysis_failed","job_failed",null]))]
    error_code: Option<String>,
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
    find_jobs(&pool, JobFilter::default(), Some(id))
        .await?
        .pop()
        .map(Json)
        .ok_or_else(hidden)
}
async fn find_jobs(pool: &PgPool, q: JobFilter, id: Option<i64>) -> Result<Vec<Job>> {
    Ok(sqlx::query_as("SELECT j.id,j.queue,j.kind,j.state::text,j.attempt::integer,j.max_attempts::integer,
        j.created_at,j.scheduled_at,j.attempted_at,j.finalized_at,
        t.task,l.id AS library_id,
        CASE WHEN j.kind='detect_markers' THEN t.processed_count::integer END marker_processed,
        CASE WHEN j.kind='detect_markers' THEN t.reused_count::integer END marker_reused,
        CASE WHEN j.kind='detect_markers' THEN t.failed_count::integer END marker_failed,
        CASE WHEN j.kind='detect_markers' THEN t.detected_count::integer END marker_detected,
        CASE WHEN j.state='discarded' OR t.outcome='failed' THEN 'job_failed' END AS error_code
        FROM river_job j LEFT JOIN task_runs t ON t.job_key=j.id
        LEFT JOIN libraries l ON l.removed_at IS NULL AND (l.id=t.library_id OR (
            j.kind IN ('library_scan','library_identify','library_process','library_probe','sonic_analysis','detect_markers','track_loudness','track_fingerprint','video_keyframes','video_trickplay','artwork_warm')
            AND l.id::text=coalesce(j.args->>'library_id',j.args->>'id')))
        WHERE ($1::text IS NULL OR j.queue=$1) AND ($2::text IS NULL OR j.state::text=$2)
        AND ($3::text IS NULL OR j.kind=$3) AND ($4::bigint IS NULL OR j.id<$4)
        AND ($6::bigint IS NULL OR j.id=$6)
        ORDER BY j.id DESC LIMIT $5 OFFSET $7")
        .bind(q.queue).bind(q.state).bind(q.kind).bind(q.before).bind(limit(q.limit)).bind(id).bind(offset(q.offset,q.before)?).fetch_all(pool).await?)
}

#[derive(Deserialize, JsonSchema)]
struct JobId {
    id: i64,
}
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "JobOperation")]
enum Action {
    Cancel,
    Retry,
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
    let jobs = client(&pool)?;
    let mut tx = begin_postgres(&pool).await.map_err(ApiError::unavailable)?;
    let (kind, state): (String, String) =
        sqlx::query_as("SELECT kind,state::text FROM river_job WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    let (row, action) = match input.action {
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
