use super::*;
use crate::diagnostics::{self, ResourceSample, SupportReport};

pub fn routes() -> ApiRouter<PgPool> {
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
                    .summary("Read the latest resource sample from each live process")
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
    next_poll: Option<crate::Timestamp>,
    last_sync_at: Option<crate::Timestamp>,
    last_activity_at: Option<crate::Timestamp>,
    last_error_at: Option<crate::Timestamp>,
    pending_snapshots: i64,
    failed_snapshots: i64,
    #[schemars(with = "std::collections::BTreeMap<String,i64>")]
    lookup_counts: Value,
    /// Automatic fingerprint lookups for unmatched tracks.
    #[sqlx(skip)]
    fingerprints: crate::metadata::FingerprintSummary,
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
    /// When the certificate for HTTPS runs out, if that is within 14 days or
    /// has happened already.
    certificate_ends: Option<crate::Timestamp>,
    backup: system::Backup,
    queues: Vec<operations::Queue>,
    metadata: Synchronization,
    activity: Vec<Event>,
    /// Imports of listening history that run now.
    imports: Vec<RunningImport>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct RunningImport {
    username: String,
    #[schemars(extend("enum" = ["listenbrainz","lastfm","plex_lists","plex_plays"]))]
    source: String,
    /// Listens the service reports, or the lists of a Plex list import. Null
    /// until it is known.
    total: Option<i64>,
    read: i64,
    added: i64,
    started_at: crate::Timestamp,
}

async fn overview(_: Admin, State(pool): State<PgPool>) -> Result<Json<Overview>> {
    let observed_at = sqlx::query_scalar("SELECT now()").fetch_one(&pool).await?;
    let processes = sqlx::query_as(
        "SELECT id,version,'http'=ANY(roles) AS http,'worker'=ANY(roles) AS worker,
                'cron'=ANY(roles) AS cron,metadata_configured,started_at,
                floor(extract(epoch FROM now()-last_heartbeat_at))::bigint last_seen_seconds,
                last_heartbeat_at>=now()-interval '20 seconds' AS online
         FROM (SELECT *,string_to_array(role,'+') AS roles FROM service_status) p
         ORDER BY last_heartbeat_at DESC LIMIT 100",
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
    let counts = sqlx::query_as(
        "SELECT (SELECT count(*) FROM accounts) users,
                (SELECT count(*) FROM account_sessions WHERE NOT api_token AND revoked_at IS NULL AND expires_at>now()) sessions,
                (SELECT count(*) FROM river_job WHERE kind='library_scan' AND state='running') running_scans,
                (SELECT count(*) FROM task_runs WHERE record_type='task' AND task='library_scan' AND outcome='failed'
                   AND finished_at>now()-interval '1 day') failed_scans_24h",
    )
    .fetch_one(&pool)
    .await?;
    let statement = sqlx::query_as::<_, Synchronization>(
        // A title without files keeps its place, but nobody asks for it. The
        // items to choose for are those that the review list asks about.
        sqlx::AssertSqlSafe(format!("WITH states AS (
            SELECT match_state,count(*) AS n FROM entity_metadata
            WHERE match_state NOT IN ('queued','pending','needs_review') GROUP BY match_state
            UNION ALL
            SELECT 'needs_review',count(*) FROM (SELECT entity_id FROM entity_metadata
                WHERE match_state='needs_review'
                    AND coalesce(dismissed_fingerprint,'undone')='undone' OFFSET 0) m
            CROSS JOIN LATERAL (SELECT id,parent_id,kind FROM entities
                WHERE id=m.entity_id AND available OFFSET 0) e
            WHERE ({}) IS NULL
            HAVING count(*)>0
            UNION ALL
            SELECT m.match_state,count(*) FROM entity_metadata m
            WHERE m.match_state IN ('queued','pending')
              AND (SELECT e.available FROM entities e WHERE e.id=m.entity_id)
            GROUP BY m.match_state)
         SELECT max(last_sync_at) IS NOT NULL AS connected_before,
                coalesce(max(cursor) FILTER (WHERE feed_key='completed'),0) AS completed_cursor,
                coalesce(max(cursor) FILTER (WHERE feed_key='catalog'),0) AS catalog_cursor,
                (SELECT next_retry_at FROM entity_metadata m
                 WHERE next_retry_at IS NOT NULL AND (SELECT e.available FROM entities e WHERE e.id=m.entity_id)
                 ORDER BY next_retry_at LIMIT 1) AS next_poll,
                max(last_sync_at) AS last_sync_at,
                (SELECT max(refreshed_at) FROM entity_metadata) AS last_activity_at,
                (SELECT max(finished_at) FROM task_runs
                 WHERE record_type='task' AND task='metadata_refresh' AND outcome='failed') AS last_error_at,
                (SELECT coalesce(sum(n),0)::bigint FROM states
                 WHERE match_state IN ('queued','pending')) AS pending_snapshots,
                (SELECT coalesce(sum(n),0)::bigint FROM states WHERE match_state='failed') AS failed_snapshots,
                (SELECT coalesce(json_object_agg(match_state,n),'{{}}') FROM states) AS lookup_counts
         FROM passes WHERE pass_type='feed'",
            super::metadata::settles("e.id", "e.parent_id", "e.kind", "true")
        )),
    )
    ;
    // Compiling this first takes longer than running it.
    let synchronization = async {
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL jit=off").execute(&mut *tx).await?;
        let row = statement.fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(row)
    };
    // Each of these reads much of a large table, so they run side by side.
    let sums = async {
        tokio::try_join!(
            synchronization,
            crate::metadata::fingerprint_summary(&pool),
            crate::stats::read(&pool),
        )
    };
    let (sums, queues) = tokio::join!(sums, operations::queues(&pool));
    let (mut metadata, fingerprints, stats) = sums?;
    metadata.fingerprints = fingerprints;
    let imports = sqlx::query_as(
        "SELECT a.username,i.source,(i.counts->>'total')::bigint AS total,
                coalesce((i.counts->>'read')::bigint,0) AS read,
                coalesce((i.counts->>'added')::bigint,0) AS added,i.started_at
         FROM account_imports i JOIN accounts a ON a.id=i.account_id
         WHERE i.state='running' ORDER BY i.started_at",
    )
    .fetch_all(&pool)
    .await?;
    Ok(Json(Overview {
        imports,
        observed_at,
        traffic: crate::http::traffic::snapshot(),
        stats,
        processes,
        database,
        counts,
        certificate_ends: crate::http::certificate::ending(&pool).await?,
        backup: system::backup(&pool).await?,
        queues: queues?,
        metadata,
        activity: recent(&pool, None, 15, 0).await?,
    }))
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Event {
    id: Uuid,
    occurred_at: crate::Timestamp,
    actor_id: Option<Uuid>,
    username: Option<String>,
    #[schemars(extend("enum" = ["scan.started","scan.requested","scan.completed","scan.failed","scan.cancelled","scan.interrupted","task.queued","task.requested","task.completed","task.cancelled","task.interrupted","task.failed","library.created","library.configured","library.relocated","library.path_added","library.path_updated","library.path_deleted","library.deleted","library.markers","probe.requested","user.created","user.deleted","user.password","user.grants","user.status","user.role","user.limits","user.permissions","session.revoked","sonic.requested","queue.paused","queue.resumed","job.retried","job.cancel_requested","metadata.refreshed","library.refreshed","metadata.retried","metadata.selected","metadata.kept","metadata.fix_started","metadata.rejected","metadata.reopened","metadata.undone","metadata.title_edited","metadata.title_reset","metadata.rematched","metadata.original_requested","metadata.acoustid_requested","metadata.acoustid_removed","metadata.season_order","metadata.absolute_order","metadata.episode_order","schedule.configured","logging.configured","server.restart","playback.stopped","account.password_changed","account.password_refused","account.sessions_revoked","account.sign_in_failed","account.two_step_on","account.two_step_off","account.two_step_wrong_code","account.recovery_codes_made","account.recovery_code_used","user.two_step_off","account.username_changed","user.username_changed"]))]
    action: String,
    subject: String,
    subject_name: Option<String>,
}

async fn recent(pool: &PgPool, before: Option<Uuid>, size: i64, skip: i64) -> Result<Vec<Event>> {
    Ok(sqlx::query_as(
        // The object keeps its ID in the log. Its name is read as it is now.
        "SELECT e.id,e.created_at AS occurred_at,e.account_id AS actor_id,a.username,
                e.action,e.object_key AS subject,coalesce(e.summary,
                  (SELECT coalesce(s.title||' · '||i.title,i.title) FROM entities i
                     LEFT JOIN entities s ON s.id=i.parent_id WHERE i.id=e.object_id),
                  (SELECT name FROM libraries WHERE id=e.object_id),
                  (SELECT l.name||' · '||regexp_replace(p.path,'^.*/','') FROM library_paths p
                     JOIN libraries l ON l.id=p.library_id WHERE p.id=e.object_id),
                  (SELECT regexp_replace(path,'^.*/','') FROM library_files WHERE id=e.object_id),
                  (SELECT username FROM accounts WHERE id=e.object_id)) AS subject_name
         FROM (SELECT *,CASE WHEN object_key ~ '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$'
                 THEN object_key::uuid END AS object_id FROM audit_log
               WHERE ($1::uuid IS NULL OR id<$1) ORDER BY id DESC LIMIT $2 OFFSET $3) e
         LEFT JOIN accounts a ON a.id=e.account_id ORDER BY e.id DESC",
    )
    .bind(before)
    .bind(size)
    .bind(skip)
    .fetch_all(pool)
    .await?)
}

#[derive(Deserialize, JsonSchema)]
struct ActivityPage {
    /// Return actions older than this audit event.
    before: Option<Uuid>,
    offset: Option<i64>,
    include_total: Option<bool>,
    limit: Option<i64>,
}

async fn activity(
    _: Admin,
    State(pool): State<PgPool>,
    Query(p): Query<ActivityPage>,
) -> Result<List<Event>> {
    let skip = p.offset.unwrap_or_default();
    if skip < 0 || (skip != 0 && p.before.is_some()) {
        return Err(invalid());
    }
    let total = if p.include_total == Some(true) {
        Some(
            sqlx::query_scalar("SELECT count(*) FROM audit_log")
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
