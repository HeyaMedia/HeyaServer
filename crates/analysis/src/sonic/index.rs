//! The two distance indexes for text and similar songs. The server builds them by
//! itself while it runs: over a large library that takes minutes, and an update
//! must not wait for it.
use anyhow::Result;
use sqlx::{PgConnection, PgPool};

// Version 0.8 goes on with a search when a filter leaves too few.
const ABLE: &str = "SELECT EXISTS (SELECT FROM pg_extension
    WHERE extname='vector' AND extnamespace='public'::regnamespace AND split_part(extversion,'.',1)::int*1000
        +split_part(extversion,'.',2)::int>=8)";

/// Whether the index can be asked.
pub async fn ready(conn: &mut PgConnection) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM pg_index WHERE indexrelid=to_regclass('sonic_analysis_sound')
             AND indrelid='sonic_analysis'::regclass AND indisvalid)",
    )
    .fetch_one(conn)
    .await
}

/// Builds the index where it is missing. A database without pgvector has none.
pub async fn keep(pool: PgPool) {
    if let Err(error) = build(&pool).await {
        tracing::warn!(target: "heya::sonic::index", %error, "the index of songs by their sound was not built");
    }
}

async fn build(pool: &PgPool) -> Result<()> {
    // This cannot run in a transaction. The settings and the lock end with the
    // connection.
    let mut conn = pool.acquire().await?.detach();
    let able: bool = sqlx::query_scalar(ABLE).fetch_one(&mut conn).await?;
    if !able {
        return Ok(());
    }
    // Vacuum and this would wait for each other.
    let locked: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_lock(hashtextextended('heya.database.vacuum',0))",
    )
    .fetch_one(&mut conn)
    .await?;
    if !locked {
        // The next start builds it.
        return Ok(());
    }
    // Build the smaller text index first. PostgreSQL allows only one
    // concurrent build on a table. Keep the operator's maintenance memory.
    sqlx::raw_sql("SET statement_timeout=0; SET max_parallel_maintenance_workers=0")
        .execute(&mut conn)
        .await?;
    for (name, create) in [
        (
            "sonic_analysis_sound",
            "CREATE INDEX CONCURRENTLY sonic_analysis_sound ON heya_server.sonic_analysis
             USING hnsw ((clap_embedding::public.halfvec(512)) public.halfvec_cosine_ops)
             WHERE clap_embedding IS NOT NULL",
        ),
        (
            "sonic_analysis_neighbors",
            "CREATE INDEX CONCURRENTLY sonic_analysis_neighbors ON heya_server.sonic_analysis
             USING hnsw ((embedding::public.halfvec(1280)) public.halfvec_cosine_ops)
             WHERE embedding IS NOT NULL AND cardinality(embedding)=1280",
        ),
    ] {
        let valid: Option<bool> = sqlx::query_scalar(
            "SELECT indisvalid FROM pg_index WHERE indexrelid=to_regclass($1)
             AND indrelid='heya_server.sonic_analysis'::regclass",
        )
        .bind(format!("heya_server.{name}"))
        .fetch_optional(&mut conn)
        .await?;
        if valid == Some(true) {
            continue;
        }
        let start = std::time::Instant::now();
        if valid == Some(false) {
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "DROP INDEX CONCURRENTLY heya_server.{name}"
            )))
            .execute(&mut conn)
            .await?;
        }
        sqlx::raw_sql(create).execute(&mut conn).await?;
        tracing::info!(target:"heya::sonic::index", name, took=?start.elapsed(), "music distance index ready");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn distance_indexes_follow_startup_and_repair_only_the_interrupted_one() -> Result<()> {
    let postgres = crate::test_postgres::Postgres::start().await;
    let (_, pool) = postgres.database("late_indexes").await;
    crate::db::migrate(&pool).await?;
    let available: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM pg_available_extensions WHERE name='vector')",
    )
    .fetch_one(&pool)
    .await?;
    if available {
        sqlx::query("CREATE EXTENSION IF NOT EXISTS vector WITH SCHEMA public")
            .execute(&pool)
            .await?;
    }
    let ids = || {
        sqlx::query_as::<_, (Option<i64>, Option<i64>)>(
            "SELECT to_regclass('heya_server.sonic_analysis_sound')::oid::bigint,
                    to_regclass('heya_server.sonic_analysis_neighbors')::oid::bigint",
        )
        .fetch_one(&pool)
    };
    assert_eq!(ids().await?, (None, None));
    build(&pool).await?;
    let (sound, neighbors) = ids().await?;
    assert_eq!(sound.is_some(), available);
    assert_eq!(neighbors.is_some(), available);
    if available {
        sqlx::query(
            "UPDATE pg_index SET indisvalid=false
                     WHERE indexrelid='heya_server.sonic_analysis_neighbors'::regclass",
        )
        .execute(&pool)
        .await?;
        build(&pool).await?;
        let (kept, repaired) = ids().await?;
        assert_eq!(kept, sound);
        assert!(repaired.is_some() && repaired != neighbors);
        let valid: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_index
            WHERE indexrelid IN ('heya_server.sonic_analysis_neighbors'::regclass,
                                 'heya_server.sonic_analysis_sound'::regclass)
              AND indisvalid",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(valid, 2);
    }
    Ok(())
}
