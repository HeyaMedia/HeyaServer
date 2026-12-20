use std::{env, time::Duration};

use anyhow::{Context, Result, ensure};
use riverqueue::migrate::PostgresMigrator;
use sqlx::{PgPool, migrate::Migrator, postgres::PgPoolOptions};

static MIGRATIONS: Migrator = sqlx::migrate!("./migrations");

pub async fn connect() -> Result<PgPool> {
    let url = env::var("HEYA_DATABASE_URL")
        .context("set HEYA_DATABASE_URL to a dedicated PostgreSQL database")?;
    PgPoolOptions::new()
        .max_connections(12)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&url)
        .await
        .context("connect to PostgreSQL")
}

pub async fn migrate(pool: &PgPool) -> Result<()> {
    // SQLx checks migration checksums before River touches a different service's database.
    MIGRATIONS.run(pool).await?;
    PostgresMigrator::new(pool.clone()).migrate_up().await?;
    ready(pool).await
}

pub async fn ready(pool: &PgPool) -> Result<()> {
    let owner: String = sqlx::query_scalar("SELECT service FROM service_identity")
        .fetch_one(pool)
        .await?;
    ensure!(owner == crate::NAME, "wrong service database");
    let installed: Vec<(i64, Vec<u8>, bool)> =
        sqlx::query_as("SELECT version, checksum, success FROM _sqlx_migrations ORDER BY version")
            .fetch_all(pool)
            .await?;
    ensure!(
        MIGRATIONS
            .iter()
            .map(|m| (m.version, m.checksum.as_ref(), true))
            .eq(installed
                .iter()
                .map(|(id, hash, ok)| (*id, hash.as_slice(), *ok))),
        "database migrations differ from this binary"
    );
    let river = PostgresMigrator::new(pool.clone()).validate(None).await?;
    ensure!(river.is_valid(), "River migrations pending");
    Ok(())
}
