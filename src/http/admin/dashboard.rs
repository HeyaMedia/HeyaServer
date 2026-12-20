use super::*;
use crate::diagnostics::{self, ResourceSample, SupportReport};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/diagnostics",
            get_with(diagnostics_report, |op| {
                admin(op, "adminDiagnostics")
                    .summary("Export aggregate service and dependency health without personal data")
                    .response::<200, Json<SupportReport>>()
            }),
        )
        .api_route(
            "/v1/admin/resources",
            get_with(resources, |op| {
                admin(op, "adminResources")
                    .summary("Read the last hour of live process samples")
                    .response::<200, Json<Vec<ResourceSample>>>()
            }),
        )
        .api_route(
            "/v1/admin/overview",
            get_with(overview, |op| {
                admin(op, "adminOverview")
                    .summary(
                        "Inspect processes, database, queues, scans and metadata synchronization",
                    )
                    .response::<200, Json<Overview>>()
            }),
        )
        .api_route(
            "/v1/admin/activity",
            get_with(activity, |op| {
                admin(op, "adminActivity")
                    .summary(
                        "Read recent server actions, scheduled jobs and scans in reverse order",
                    )
                    .response_with::<200, Json<Vec<Event>>, _>(total_header)
            }),
        )
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Process {
    id: Uuid,
    version: String,
    http: bool,
    worker: bool,
    cron: bool,
    metadata_configured: bool,
    started_at: crate::Timestamp,
    last_seen_seconds: i64,
    online: bool,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Database {
    postgres_version: String,
    size_bytes: i64,
    migration: i64,
    connections: i64,
    idle: i64,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Synchronization {
    connected_before: bool,
    completed_cursor: i64,
    catalog_cursor: i64,
    next_poll: crate::Timestamp,
    last_sync_at: Option<crate::Timestamp>,
    last_activity_at: Option<crate::Timestamp>,
    last_error_at: Option<crate::Timestamp>,
    #[schemars(with = "Option<crate::metadata::Report>")]
    last_activity: Option<Value>,
    pending_snapshots: i64,
    failed_snapshots: i64,
    #[schemars(with = "std::collections::BTreeMap<String,i64>")]
    lookup_counts: Value,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Counts {
    users: i64,
    sessions: i64,
    running_scans: i64,
    failed_scans_24h: i64,
}

#[derive(Serialize, JsonSchema)]
struct Overview {
    observed_at: crate::Timestamp,
    /// Counters for the HTTP process serving this request.
    traffic: crate::http::traffic::Traffic,
    stats: crate::stats::Stats,
    processes: Vec<Process>,
    database: Database,
    counts: Counts,
    queues: Vec<operations::Queue>,
    metadata: Synchronization,
    activity: Vec<Event>,
}

async fn overview(_: Admin, State(pool): State<PgPool>) -> Result<Json<Overview>> {
    let observed_at = sqlx::query_scalar("SELECT now()").fetch_one(&pool).await?;
    let processes = sqlx::query_as(
        "SELECT id,version,http,worker,cron,metadata_configured,started_at,
        floor(extract(epoch FROM now()-seen_at))::bigint last_seen_seconds,
        seen_at>=now()-interval '20 seconds' AS online FROM service_instance
        WHERE seen_at>now()-interval '1 day' ORDER BY seen_at DESC LIMIT 100",
    )
    .fetch_all(&pool)
    .await?;
    let database = sqlx::query_as(
        "SELECT current_setting('server_version') postgres_version,
        pg_database_size(current_database()) size_bytes, max(version) migration,
        $1::bigint connections, $2::bigint idle FROM _sqlx_migrations WHERE success",
    )
    .bind(i64::from(pool.size()))
    .bind(pool.num_idle() as i64)
    .fetch_one(&pool)
    .await?;
    let counts=sqlx::query_as("SELECT (SELECT count(*) FROM account) users,
        (SELECT count(*) FROM login_session WHERE expires_at>now()) sessions,
        (SELECT count(*) FROM scan_run r WHERE finished_at IS NULL
          AND EXISTS(SELECT FROM pg_stat_activity WHERE pid=r.backend_pid AND backend_start<=r.started_at)) running_scans,
        (SELECT count(*) FROM scan_run WHERE stage='failed' AND finished_at>now()-interval '1 day') failed_scans_24h")
        .fetch_one(&pool).await?;
    let metadata=sqlx::query_as("SELECT origin IS NOT NULL connected_before, private_after completed_cursor,
        catalog_after catalog_cursor, next_poll,last_sync_at,last_activity_at,last_error_at,last_activity,
        (SELECT count(*) FROM metadata_snapshot WHERE wanted) pending_snapshots,
        (SELECT count(*) FROM metadata_snapshot WHERE error_code IS NOT NULL) failed_snapshots,
        coalesce((SELECT jsonb_object_agg(state,n) FROM (SELECT state,count(*) n FROM metadata_item GROUP BY state) m),'{}') lookup_counts
        FROM metadata_sync").fetch_one(&pool).await?;
    Ok(Json(Overview {
        observed_at,
        traffic: crate::http::traffic::snapshot(),
        stats: crate::stats::read(&pool).await?,
        processes,
        database,
        counts,
        queues: operations::queues(&pool).await?,
        metadata,
        activity: recent(&pool, None, 15, 0).await?,
    }))
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Event {
    id: i64,
    occurred_at: crate::Timestamp,
    actor_id: Option<Uuid>,
    username: Option<String>,
    #[schemars(extend("enum" = ["scan.started","scan.requested","scan.completed","scan.failed","scan.cancelled","scan.interrupted","task.queued","task.requested","task.completed","task.cancelled","task.interrupted","task.failed","library.created","library.configured","library.relocated","library.deleted","library.markers","user.created","user.deleted","user.password","user.grants","user.status","user.role","session.revoked","sonic.requested","queue.paused","queue.resumed","job.retried","job.cancel_requested","metadata.refreshed","library.refreshed","metadata.retried","metadata.selected","schedule.configured","playback.stopped"]))]
    action: String,
    subject: String,
    subject_name: Option<String>,
}

async fn recent(pool: &PgPool, before: Option<i64>, size: i64, skip: i64) -> Result<Vec<Event>> {
    Ok(sqlx::query_as(
        "SELECT e.id,e.occurred_at,e.actor_id,a.username,e.action,e.subject,e.subject_name
        FROM admin_event e LEFT JOIN account a ON a.id=e.actor_id
        WHERE ($1::bigint IS NULL OR e.id<$1) ORDER BY e.id DESC LIMIT $2 OFFSET $3",
    )
    .bind(before)
    .bind(size)
    .bind(skip)
    .fetch_all(pool)
    .await?)
}

async fn activity(
    _: Admin,
    State(pool): State<PgPool>,
    Query(p): Query<Page>,
) -> Result<List<Event>> {
    let skip = offset(p.offset, p.before)?;
    let total = if p.include_total == Some(true) {
        Some(
            sqlx::query_scalar("SELECT count(*) FROM admin_event")
                .fetch_one(&pool)
                .await?,
        )
    } else {
        None
    };
    Ok(page(
        recent(&pool, p.before, limit(p.limit), skip).await?,
        total,
    ))
}

async fn diagnostics_report(_: Admin, State(pool): State<PgPool>) -> Result<Json<SupportReport>> {
    Ok(Json(diagnostics::report(&pool).await?))
}
async fn resources(_: Admin, State(pool): State<PgPool>) -> Result<Json<Vec<ResourceSample>>> {
    Ok(Json(diagnostics::resources(&pool).await?))
}
