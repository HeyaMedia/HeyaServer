use std::{env, time::Duration};

use anyhow::{Context, Result, ensure};
use riverqueue::migrate::PostgresMigrator;
use sqlx::{
    PgConnection, PgPool, Transaction,
    migrate::Migrator,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use uuid::Uuid;

static MIGRATIONS: Migrator = sqlx::migrate!("./migrations");

pub async fn connect() -> Result<PgPool> {
    connect_up_to(limit("HEYA_DB_MAX_CONNS", 56)?, 0, 100).await
}

/// Connections for pages alone. Matching can use all of the others at once,
/// and a page would wait for seconds until one is free.
pub async fn connect_for_pages() -> Result<PgPool> {
    connect_up_to(limit("HEYA_DB_PAGE_CONNS", 24)?, 4, 400).await
}

/// The most connections of one pool, from the environment. Background work
/// holds several at once, so a very small pool would stall it.
fn limit(variable: &str, default: u32) -> Result<u32> {
    let Ok(text) = env::var(variable) else {
        return Ok(default);
    };
    text.trim()
        .parse()
        .ok()
        .filter(|most| (8..=200).contains(most))
        .with_context(|| format!("{variable} must be a number from 8 to 200"))
}

async fn connect_up_to(most: u32, open: u32, statements: usize) -> Result<PgPool> {
    let url = env::var("HEYA_DATABASE_URL")
        .context("set HEYA_DATABASE_URL to a dedicated PostgreSQL database")?;
    // JIT compiles a statement on every run. Planner overestimates trigger it on
    // short statements, where compiling takes far longer than running.
    let options = url
        .parse::<PgConnectOptions>()
        .context("read HEYA_DATABASE_URL")?
        .options([("jit", "off")])
        // The pages use more statements than the 100 a connection keeps by
        // default, and a dropped one is planned anew: a third of a second for
        // Home. A plan takes about 120 KB in PostgreSQL, so only the
        // connections for pages keep more.
        .statement_cache_capacity(statements);
    PgPoolOptions::new()
        .max_connections(most)
        // A new connection has planned nothing, and the first pages on it are
        // slow. Pages keep a few open, and none is replaced every half hour.
        .min_connections(open)
        .idle_timeout(Duration::from_secs(60 * 60))
        .max_lifetime(Duration::from_secs(6 * 60 * 60))
        .acquire_timeout(Duration::from_secs(5))
        .connect_with(options)
        .await
        .context("connect to PostgreSQL")
}

/// Check that a development server leaves the running one enough connections,
/// and say in the log whose database it uses.
pub(crate) async fn share(pool: &PgPool) -> Result<()> {
    const ROOM: i64 = 20;
    let free: i64 = sqlx::query_scalar(
        "SELECT current_setting('max_connections')::bigint-count(*)
         FROM pg_stat_activity WHERE backend_type='client backend'",
    )
    .fetch_one(pool)
    .await?;
    ensure!(
        free >= ROOM,
        "only {free} connections of the database are free, and the running server needs them"
    );
    let options = pool.connect_options();
    tracing::warn!(
        host = options.get_host(),
        port = options.get_port(),
        database = options.get_database().unwrap_or_default(),
        free,
        "development server on the database of another server"
    );
    Ok(())
}

/// A transaction whose commit does not wait for the disk. Only for signs of life
/// that nobody misses: a crash of PostgreSQL can lose the last second of them.
/// The setting ends with the transaction, so the connection keeps none of it.
pub(crate) async fn begin_unsynced(
    pool: &PgPool,
) -> sqlx::Result<Transaction<'static, sqlx::Postgres>> {
    pool.begin_with("BEGIN; SET LOCAL synchronous_commit=off")
        .await
}

/// Let the commit of a transaction that began in the usual way not wait for the
/// disk, once it shows that it holds only signs of life.
pub(crate) async fn unsynced(tx: &mut sqlx::PgConnection) -> sqlx::Result<()> {
    sqlx::query("SET LOCAL synchronous_commit=off")
        .execute(tx)
        .await?;
    Ok(())
}

/// Refresh what PostgreSQL knows about the tables that changed since the last
/// time, and give back the space of deleted rows. PostgreSQL does this by itself
/// only after a tenth of a table has changed, so a big import can plan with old
/// numbers for weeks. Reading and writing go on meanwhile.
pub(crate) async fn tidy(pool: &PgPool) -> Result<()> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT relid::regclass::text FROM pg_stat_user_tables
         WHERE schemaname=current_schema() AND (
            n_mod_since_analyze>1000+n_live_tup*0.02
            OR n_dead_tup>1000+n_live_tup*0.05
            OR n_ins_since_vacuum>1000+n_live_tup*0.05
            OR (n_live_tup>0 AND last_analyze IS NULL AND last_autoanalyze IS NULL))
         ORDER BY n_live_tup",
    )
    .fetch_all(pool)
    .await?;
    for table in tables {
        // One that is busy, or gone, waits for the next time.
        if let Err(error) = sqlx::query(sqlx::AssertSqlSafe(format!(
            "VACUUM (ANALYZE,SKIP_LOCKED) {table}"
        )))
        .execute(pool)
        .await
        {
            tracing::warn!(%table,%error,"could not refresh a table's statistics");
        }
    }
    Ok(())
}

pub async fn migrate(pool: &PgPool) -> Result<()> {
    // Only bootstrap an empty schema. SQLx checks the embedded baseline checksum
    // before applying later migrations to an existing Heya installation.
    let (managed, occupied): (bool, bool) = sqlx::query_as(
        "SELECT to_regclass('_sqlx_migrations') IS NOT NULL,
                EXISTS (SELECT FROM pg_tables WHERE schemaname = current_schema()
                        AND tablename <> '_sqlx_migrations')",
    )
    .fetch_one(pool)
    .await?;
    if occupied {
        ensure!(managed, "refusing to migrate a nonempty unmanaged schema");
        let baseline = MIGRATIONS
            .iter()
            .next()
            .context("missing server baseline")?;
        let owned: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM _sqlx_migrations
                            WHERE version = $1 AND checksum = $2 AND success)",
        )
        .bind(baseline.version)
        .bind(baseline.checksum.as_ref())
        .fetch_one(pool)
        .await?;
        ensure!(owned, "database does not have the Heya server baseline");
    }
    MIGRATIONS.run(pool).await?;
    PostgresMigrator::new(pool.clone()).migrate_up().await?;
    ready(pool).await
}

pub async fn ready(pool: &PgPool) -> Result<()> {
    // The full ordered checksum list also identifies the service owning this database.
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

/// Who did an audited action.
#[derive(Clone, Copy)]
pub(crate) enum By<'a> {
    Account(Uuid),
    /// A command at the machine, with the name the activity list shows.
    CommandLine(&'a str),
}

/// Record an action that a route and a command share.
pub(crate) async fn audit_by(
    conn: &mut PgConnection,
    by: By<'_>,
    action: &'static str,
    object_type: &str,
    key: impl ToString,
) -> sqlx::Result<()> {
    let (account, summary) = match by {
        By::Account(id) => (Some(id), None),
        By::CommandLine(name) => (None, Some(format!("{name} · command line"))),
    };
    sqlx::query(
        "INSERT INTO audit_log(account_id,action,object_type,object_key,summary)
         VALUES($1,$2,$3,$4,$5)",
    )
    .bind(account)
    .bind(action)
    .bind(object_type)
    .bind(key.to_string())
    .bind(summary)
    .execute(conn)
    .await?;
    Ok(())
}

/// Record an administrative action. Commands run from the CLI have no actor.
pub(crate) async fn audit(
    conn: &mut PgConnection,
    actor: Option<Uuid>,
    action: &'static str,
    subject: impl ToString,
) -> sqlx::Result<()> {
    let object_type = action.split_once('.').map_or(action, |(kind, _)| kind);
    sqlx::query(
        "INSERT INTO audit_log(account_id,action,object_type,object_key) VALUES($1,$2,$3,$4)",
    )
    .bind(actor)
    .bind(action)
    .bind(object_type)
    .bind(subject.to_string())
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn an_unsynced_commit_leaves_its_connection_as_it_was() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (url, _) = postgres.database("unsynced_test").await;
        // One connection, so that each step meets the one before.
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?;
        let setting = "SELECT current_setting('synchronous_commit')";
        let outside = || sqlx::query_scalar::<_, String>(setting).fetch_one(&pool);
        assert_eq!(outside().await?, "on");
        sqlx::query("CREATE TABLE seen(id int)")
            .execute(&pool)
            .await?;

        let mut tx = begin_unsynced(&pool).await?;
        let inside: String = sqlx::query_scalar(setting).fetch_one(&mut *tx).await?;
        assert_eq!(inside, "off");
        sqlx::query("INSERT INTO seen VALUES(1)")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        assert_eq!(outside().await?, "on");

        // One that is given up, as when a player leaves, takes its write along.
        let mut tx = begin_unsynced(&pool).await?;
        sqlx::query("INSERT INTO seen VALUES(2)")
            .execute(&mut *tx)
            .await?;
        drop(tx);
        assert_eq!(outside().await?, "on");
        let rows: Vec<i32> = sqlx::query_scalar("SELECT id FROM seen")
            .fetch_all(&pool)
            .await?;
        assert_eq!(rows, [1]);
        Ok(())
    }
}
