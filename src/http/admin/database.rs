use riverqueue::{Client, database::begin_postgres};

use super::*;

const TABLES: i64 = 25;

pub(super) fn routes() -> ApiRouter<PgPool> {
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
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "AdminDatabase")]
pub(super) struct Database {
    size_bytes: i64,
    /// Share of block reads that the PostgreSQL cache served, from 0 to 1.
    /// Null before the first read.
    cache_hit_rate: Option<f64>,
    /// The largest tables by total size.
    tables: Vec<Table>,
    /// The most recent vacuum that this server queued.
    vacuum: Option<Vacuum>,
}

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

pub(super) async fn report(_: Admin, State(pool): State<PgPool>) -> Result<Json<Database>> {
    let (size_bytes, cache_hit_rate): (i64, Option<f64>) = sqlx::query_as(
        "SELECT pg_database_size(current_database()),
            blks_hit::double precision/nullif(blks_hit+blks_read,0)
         FROM pg_stat_database WHERE datname=current_database()",
    )
    .fetch_one(&pool)
    .await?;
    let tables = sqlx::query_as(
        "SELECT s.relname::text AS name,
            CASE WHEN c.reltuples>=0 THEN c.reltuples::bigint END AS rows_estimate,
            pg_table_size(s.relid) AS table_bytes,pg_indexes_size(s.relid) AS index_bytes,
            s.n_dead_tup AS dead_rows,
            greatest(s.last_vacuum,s.last_autovacuum) AS last_vacuum,
            greatest(s.last_analyze,s.last_autoanalyze) AS last_analyze
         FROM pg_stat_user_tables s JOIN pg_class c ON c.oid=s.relid
         ORDER BY pg_total_relation_size(s.relid) DESC,s.relname LIMIT $1",
    )
    .bind(TABLES)
    .fetch_all(&pool)
    .await?;
    let vacuum = sqlx::query_as(
        "SELECT r.job_key AS job_id,coalesce(r.outcome,j.state::text,'interrupted') AS state,
            r.queued_at,r.started_at,r.finished_at
         FROM task_runs r LEFT JOIN river_job j ON j.id=r.job_key
         WHERE r.task='vacuum' AND r.library_id IS NULL AND r.job_key IS NOT NULL
         ORDER BY r.job_key DESC LIMIT 1",
    )
    .fetch_optional(&pool)
    .await?;
    Ok(Json(Database {
        size_bytes,
        cache_hit_rate,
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
