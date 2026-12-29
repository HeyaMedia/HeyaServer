use riverqueue::{Client, InsertOpts, database::begin_postgres};

use super::*;

const TABLES: i64 = 25;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/database",
            get_with(report, |op| {
                admin(op, "adminDatabase")
                    .summary("Inspect the largest tables, the cache hit rate and the last vacuum")
                    .response::<200, Json<Database>>()
            }),
        )
        .api_route(
            "/v1/admin/database/vacuum",
            post_with(vacuum, |op| {
                admin(op, "adminVacuumDatabase")
                    .summary("Run VACUUM (ANALYZE) as one background job")
                    .response::<202, Json<VacuumQueued>>()
            }),
        )
        .api_route(
            "/v1/admin/database/indexes",
            get_with(indexes, |op| {
                admin(op, "adminDatabaseIndexes")
                    .summary("List the indexes with their size and the last rebuild")
                    .response::<200, Json<Indexes>>()
            }),
        )
        .api_route(
            "/v1/admin/database/reindex",
            post_with(reindex, |op| {
                let op = admin(op, "adminReindexDatabase")
                    .summary("Rebuild one index in the background without blocking writes")
                    .response::<202, Json<ReindexQueued>>();
                errors::<404>(errors::<409>(op, &["reindex_running"]), &["not_found"])
            }),
        )
        .api_route(
            "/v1/admin/database/statements/reset",
            post_with(reset_statements, |op| {
                let op = admin(op, "adminResetStatements")
                    .summary("Reset the statement statistics of the media server")
                    .response::<204, ()>();
                errors::<409>(op, &["statistics_unavailable"])
            }),
        )
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "DatabaseIndex")]
struct Index {
    name: String,
    #[sqlx(rename = "table_name")]
    table: String,
    bytes: i64,
    /// False after a rebuild that did not finish.
    valid: bool,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "DatabaseReindex")]
struct LastReindex {
    job_id: i64,
    index: String,
    #[schemars(extend("enum" = ["available","scheduled","running","completed","cancelled","discarded","pending","retryable"]))]
    state: String,
    queued_at: crate::Timestamp,
    started_at: Option<crate::Timestamp>,
    finished_at: Option<crate::Timestamp>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "DatabaseIndexes")]
struct Indexes {
    /// Largest first.
    indexes: Vec<Index>,
    /// The most recent rebuild that the job history still holds.
    reindex: Option<LastReindex>,
}

async fn indexes(_: Admin, State(pool): State<PgPool>) -> Result<Json<Indexes>> {
    let indexes = sqlx::query_as(crate::scheduler::INDEXES)
        .bind(None::<String>)
        .fetch_all(&pool)
        .await?;
    let reindex = sqlx::query_as(
        "SELECT id AS job_id,args->>'index' AS index,state::text AS state,
             created_at AS queued_at,attempted_at AS started_at,finalized_at AS finished_at
         FROM river_job WHERE kind='reindex' ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(&pool)
    .await?;
    Ok(Json(Indexes { indexes, reindex }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReindexRequest {
    /// A name from `GET /v1/admin/database/indexes`.
    index: String,
}

#[derive(Serialize, JsonSchema)]
struct ReindexQueued {
    job_id: i64,
}

async fn reindex(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(data): Json<ReindexRequest>,
) -> Result<(StatusCode, Json<ReindexQueued>)> {
    let jobs = Client::builder(pool.clone())
        .build()
        .map_err(ApiError::unavailable)?;
    let mut tx = begin_postgres(&pool).await.map_err(ApiError::unavailable)?;
    // Two requests must not both see an empty queue.
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('heya.database.reindex.request',0))",
    )
    .execute(&mut *tx)
    .await?;
    let known: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS(SELECT FROM ({}) found)",
        crate::scheduler::INDEXES
    )))
    .bind(&data.index)
    .fetch_one(&mut *tx)
    .await?;
    if !known {
        return Err(hidden());
    }
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM river_job WHERE kind='reindex'
           AND state IN ('available','pending','scheduled','retryable','running'))",
    )
    .fetch_one(&mut *tx)
    .await?;
    if active {
        return Err(conflict("reindex_running"));
    }
    let job_id = jobs
        .insert(crate::scheduler::Reindex {
            index: data.index.clone(),
        })
        .opts(
            InsertOpts::default()
                .with_queue("default")
                .with_max_attempts(1),
        )
        .tx(&mut tx)
        .await
        .map_err(ApiError::unavailable)?
        .id();
    audit(&mut tx, &actor, "database.reindex_requested", &data.index).await?;
    tx.commit().await.map_err(ApiError::unavailable)?;
    Ok((StatusCode::ACCEPTED, Json(ReindexQueued { job_id })))
}

/// Only the statements of this role in this database. The reset time in the
/// diagnostics covers the whole server and does not change.
async fn reset_statements(actor: Admin, State(pool): State<PgPool>) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "SELECT public.pg_stat_statements_reset(
             (SELECT oid FROM pg_roles WHERE rolname=current_user),
             (SELECT oid FROM pg_database WHERE datname=current_database()),0)",
    )
    .execute(&mut *tx)
    .await
    .map_err(|error| {
        // The extension is missing, or the role may not reset it.
        match error.as_database_error().and_then(|e| e.code()).as_deref() {
            Some("42883" | "42501" | "55000") => conflict("statistics_unavailable"),
            _ => error.into(),
        }
    })?;
    audit(&mut tx, &actor, "database.statements_reset", "statements").await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "AdminDatabase")]
pub struct Database {
    size_bytes: i64,
    /// Share of block reads that the PostgreSQL cache served, from 0 to 1.
    /// Null before the first read.
    cache_hit_rate: Option<f64>,
    /// The whole size by what it is for: catalog, metadata, music, activity,
    /// jobs and other, largest first.
    groups: Vec<Group>,
    /// The largest tables by total size.
    tables: Vec<Table>,
    /// The most recent vacuum that this server queued.
    vacuum: Option<Vacuum>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "DatabaseGroup")]
struct Group {
    name: String,
    bytes: i64,
}

/// Tables with their indexes. What no group names, and the database itself,
/// is in `other`.
const GROUPS: &str = r"WITH named AS (
    SELECT CASE
        WHEN relname LIKE 'river\_%' THEN 'jobs'
        WHEN relname LIKE 'music\_%' OR relname LIKE 'sonic\_%' OR relname LIKE 'radio\_%'
            THEN 'music'
        WHEN relname IN ('entity_metadata','passes','artist_credit_reads','artist_credits',
            'album_editions','steps','work','rating_ages','age_due')
            THEN 'metadata'
        WHEN relname IN ('audit_log','task_runs','server_history','server_job_hours','play_events',
            'playbacks','account_items','service_status') THEN 'activity'
        WHEN relname LIKE 'library%' OR relname LIKE 'libraries%' OR relname LIKE 'entit%'
            OR relname LIKE 'file\_%' OR relname LIKE 'tv\_%'
            OR relname IN ('item_credits','segments','people','scan_checkpoints','scan_missing') THEN 'catalog'
        END AS name, pg_total_relation_size(relid) AS bytes
    FROM pg_stat_user_tables WHERE schemaname=current_schema()),
 grouped AS (SELECT name,sum(bytes)::bigint AS bytes FROM named WHERE name IS NOT NULL GROUP BY name)
 SELECT name,bytes FROM grouped
 UNION ALL
 SELECT 'other',$1-coalesce(sum(bytes),0)::bigint FROM grouped
 ORDER BY bytes DESC";

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "DatabaseTable")]
struct Table {
    name: String,
    /// Null until the table is analyzed.
    rows_estimate: Option<i64>,
    table_bytes: i64,
    index_bytes: i64,
    dead_rows: i64,
    /// Manual or automatic.
    last_vacuum: Option<crate::Timestamp>,
    /// Manual or automatic.
    last_analyze: Option<crate::Timestamp>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "DatabaseVacuum")]
struct Vacuum {
    job_id: i64,
    #[schemars(extend("enum" = ["available","scheduled","running","completed","cancelled","discarded","pending","retryable","interrupted","failed"]))]
    state: String,
    queued_at: crate::Timestamp,
    started_at: Option<crate::Timestamp>,
    finished_at: Option<crate::Timestamp>,
}

pub async fn report(_: Admin, State(pool): State<PgPool>) -> Result<Json<Database>> {
    let (size_bytes, cache_hit_rate): (i64, Option<f64>) = sqlx::query_as(
        "SELECT pg_database_size(current_database()),
            blks_hit::double precision/nullif(blks_hit+blks_read,0)
         FROM pg_stat_database WHERE datname=current_database()",
    )
    .fetch_one(&pool)
    .await?;
    let groups = sqlx::query_as(GROUPS)
        .bind(size_bytes)
        .fetch_all(&pool)
        .await?;
    let tables = sqlx::query_as(
        "SELECT s.relname::text AS name,
            CASE WHEN c.reltuples>=0 THEN c.reltuples::bigint END AS rows_estimate,
            pg_table_size(s.relid) AS table_bytes,pg_indexes_size(s.relid) AS index_bytes,
            s.n_dead_tup AS dead_rows,
            greatest(s.last_vacuum,s.last_autovacuum) AS last_vacuum,
            greatest(s.last_analyze,s.last_autoanalyze) AS last_analyze
         FROM pg_stat_user_tables s JOIN pg_class c ON c.oid=s.relid
         WHERE s.schemaname=current_schema()
         ORDER BY pg_total_relation_size(s.relid) DESC,s.relname LIMIT $1",
    )
    .bind(TABLES)
    .fetch_all(&pool)
    .await?;
    let vacuum = sqlx::query_as(
        "SELECT r.job_key AS job_id,coalesce(r.outcome,j.state::text,'interrupted') AS state,
            r.queued_at,r.started_at,r.finished_at
         FROM task_runs r LEFT JOIN river_job j ON j.id=r.job_key
         WHERE r.record_type='task' AND r.task='vacuum' AND r.library_id IS NULL AND r.job_key IS NOT NULL
         ORDER BY r.job_key DESC LIMIT 1",
    )
    .fetch_optional(&pool)
    .await?;
    Ok(Json(Database {
        size_bytes,
        cache_hit_rate,
        groups,
        tables,
        vacuum,
    }))
}

#[derive(Serialize, JsonSchema)]
struct VacuumQueued {
    job_id: i64,
}

async fn vacuum(
    actor: Admin,
    State(pool): State<PgPool>,
) -> Result<(StatusCode, Json<VacuumQueued>)> {
    let jobs = Client::builder(pool.clone())
        .build()
        .map_err(ApiError::unavailable)?;
    let mut tx = begin_postgres(&pool).await.map_err(ApiError::unavailable)?;
    let job_id = crate::scheduler::request_vacuum(&mut tx, &jobs)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(|| conflict("vacuum_running"))?;
    audit(&mut tx, &actor, "database.vacuum_requested", job_id).await?;
    tx.commit().await.map_err(ApiError::unavailable)?;
    Ok((StatusCode::ACCEPTED, Json(VacuumQueued { job_id })))
}
