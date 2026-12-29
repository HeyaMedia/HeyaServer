//! The index that finds the songs nearest to a text. The server builds it by
//! itself while it runs: over a large library that takes minutes, and an update
//! must not wait for it.
use anyhow::Result;
use sqlx::{PgConnection, PgPool};

// Version 0.8 goes on with a search when a filter leaves too few.
const ABLE: &str = "SELECT EXISTS (SELECT FROM pg_extension
    WHERE extname='vector' AND split_part(extversion,'.',1)::int*1000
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
    if !able || ready(&mut conn).await? {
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
    let start = std::time::Instant::now();
    // One process: a container has little memory that several can share.
    for statement in [
        "SET statement_timeout=0",
        "SET max_parallel_maintenance_workers=0",
        "DROP INDEX CONCURRENTLY IF EXISTS sonic_analysis_sound",
        "CREATE INDEX CONCURRENTLY sonic_analysis_sound ON sonic_analysis
             USING hnsw ((clap_embedding::halfvec(512)) halfvec_cosine_ops)
             WHERE clap_embedding IS NOT NULL",
    ] {
        sqlx::raw_sql(statement).execute(&mut conn).await?;
    }
    tracing::info!(target: "heya::sonic::index", took = ?start.elapsed(), "songs are found by their sound with an index");
    Ok(())
}
