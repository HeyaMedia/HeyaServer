//! Database statistics for the connected Heya role and database only.
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(super) struct DatabaseReport {
    version: String,
    started_at: crate::Timestamp,
    connections: i64,
    active: i64,
    waiting_on_lock: i64,
    vector_version: Option<String>,
    statements_version: Option<String>,
    #[sqlx(skip)]
    tracking: Tracking,
    #[sqlx(skip)]
    reset_at: Option<crate::Timestamp>,
    #[sqlx(skip)]
    slowest: Vec<StatementStats>,
    #[sqlx(skip)]
    most_time: Vec<StatementStats>,
}

#[derive(Default, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "StatementTracking")]
enum Tracking {
    #[default]
    Unavailable,
    Disabled,
    Active,
    Unreadable,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct StatementStats {
    /// PostgreSQL query identifier. Keep all 64 bits in JavaScript.
    query_id: String,
    /// Fixed operation and relation labels only. No raw SQL or parameter values.
    label: String,
    calls: i64,
    rows: i64,
    total_ms: f64,
    mean_ms: f64,
    max_ms: f64,
    temp_bytes_written: i64,
    #[serde(skip)]
    by_total: bool,
}

pub(super) async fn report(pool: &PgPool) -> sqlx::Result<DatabaseReport> {
    let mut report: DatabaseReport = sqlx::query_as(
        "SELECT split_part(current_setting('server_version'),' ',1) AS version,
                pg_postmaster_start_time() AS started_at,
                count(*) AS connections, count(*) FILTER (WHERE state='active') AS active,
                count(*) FILTER (WHERE wait_event_type='Lock') AS waiting_on_lock,
                (SELECT extversion FROM pg_extension WHERE extname='vector') AS vector_version,
                (SELECT extversion FROM pg_extension WHERE extname='pg_stat_statements') AS statements_version
         FROM pg_stat_activity WHERE datname=current_database() AND backend_type='client backend'",
    )
    .fetch_one(pool)
    .await?;
    if report.statements_version.is_none() {
        return Ok(report);
    }
    let enabled: bool = sqlx::query_scalar(
        "SELECT coalesce(current_setting('pg_stat_statements.track',true),'none') <> 'none'
            AND current_setting('compute_query_id',true) IS DISTINCT FROM 'off'",
    )
    .fetch_one(pool)
    .await?;
    if !enabled {
        report.tracking = Tracking::Disabled;
        return Ok(report);
    }
    match statements(pool).await {
        Ok(stats) => {
            report.tracking = Tracking::Active;
            (report.most_time, report.slowest) = stats.into_iter().partition(|s| s.by_total);
            report.reset_at =
                sqlx::query_scalar("SELECT stats_reset FROM public.pg_stat_statements_info")
                    .fetch_one(pool)
                    .await
                    .ok();
        }
        Err(_) => report.tracking = Tracking::Unreadable,
    }
    Ok(report)
}

async fn statements(pool: &PgPool) -> sqlx::Result<Vec<StatementStats>> {
    // Limit both rankings independently. A one-off stall can be invisible in
    // the total-time ranking. Only fixed labels may leave PostgreSQL.
    sqlx::query_as(
        "WITH measured AS MATERIALIZED (
            SELECT queryid, calls, rows, total_exec_time, mean_exec_time, max_exec_time,
                   temp_blks_written, lower(left(query,4096)) AS sql
            FROM public.pg_stat_statements
            WHERE dbid=(SELECT oid FROM pg_database WHERE datname=current_database())
              AND userid=(SELECT oid FROM pg_roles WHERE rolname=current_user)
              AND toplevel AND calls>0 AND queryid IS NOT NULL
         ), ranked AS (
            (SELECT false AS by_total,* FROM measured ORDER BY max_exec_time DESC,queryid LIMIT 10)
            UNION ALL
            (SELECT true AS by_total,* FROM measured ORDER BY total_exec_time DESC,queryid LIMIT 10)
         )
         SELECT by_total, queryid::text AS query_id, calls, rows,
                total_exec_time AS total_ms, mean_exec_time AS mean_ms, max_exec_time AS max_ms,
                temp_blks_written * current_setting('block_size')::bigint AS temp_bytes_written,
                CASE
                  WHEN sql LIKE '%river_job%skip locked%' THEN 'Claim queue jobs'
                  WHEN sql LIKE '%content_stamp%object_key%library_files%' THEN 'Read file inventory'
                  WHEN sql LIKE '%inspection_pending%entity_files%file_companions%' THEN 'Find unpublished videos'
                  WHEN sql LIKE '%count(*)%entity_metadata%next_retry_at%' THEN 'Count metadata work'
                  WHEN sql LIKE '%pg_stat_statements%' THEN 'Database diagnostics'
                  ELSE coalesce(upper(substring(ltrim(sql) from '^(select|insert|delete|update|with|fetch|copy|merge)')), 'Query')
                    || coalesce(' · ' || (SELECT string_agg(name, ', ' ORDER BY pos) FROM (
                         SELECT name, strpos(sql,name) AS pos FROM unnest(ARRAY[
                            'file_details','library_files','entity_fields','entity_files',
                            'entities','entity_metadata','libraries','library_paths','scan_checkpoints',
                            'river_job','river_queue','task_runs','service_status','sonic_analysis',
                            'entity_specs','item_credits','segments','file_companions','file_stream_facts',
                            'account_items','playbacks','library_deltas','work','steps','passes','file_mix'
                         ]) AS names(name) WHERE sql ~ ('\\m' || name || '\\M') ORDER BY pos LIMIT 2
                    ) matched), '')
                END AS label
         FROM ranked ORDER BY by_total,
            CASE WHEN by_total THEN total_exec_time ELSE max_exec_time END DESC, queryid",
    )
    .fetch_all(pool)
    .await
}
