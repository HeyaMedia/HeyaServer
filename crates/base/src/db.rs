use std::{
    collections::HashMap,
    env,
    sync::LazyLock,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use riverqueue::migrate::PostgresMigrator;
use sqlx::{
    ConnectOptions, Connection, PgConnection, PgPool, Transaction,
    migrate::Migrator,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use uuid::Uuid;

mod transfer;

/// No public fallback. Only extension objects are qualified with public.
pub const SCHEMA: &str = "heya_server";

static HISTORY: LazyLock<Migrator> = LazyLock::new(crate::history);

/// A newer server can have migrated the database already. Its tables are there
/// in addition, so an older one goes on, and can start again, until its update.
static MIGRATIONS: LazyLock<Migrator> = LazyLock::new(|| {
    let mut known = crate::migrations();
    known.set_ignore_missing(true);
    known
});

/// One writer plus the detached guard. Any other session prevents the transfer.
pub async fn transfer_stopped() -> Result<()> {
    let pool = connect_up_to(1, 0, 0, Commit::OnDisk).await?;
    transfer::transfer(&pool).await
}

pub async fn connect() -> Result<PgPool> {
    connect_up_to(limit("HEYA_DB_MAX_CONNS", 56)?, 0, 100, Commit::OnDisk).await
}

/// Connections of a server for its background work. What it saves came from the
/// media, the metadata service or an analysis, and a job does it again when a
/// crash of PostgreSQL loses the last second. So no commit waits for the disk,
/// and nobody who saves something stands behind thousands of them. What must be
/// on the disk before the next step uses `begin_kept`.
pub async fn connect_for_work() -> Result<PgPool> {
    connect_up_to(limit("HEYA_DB_MAX_CONNS", 56)?, 0, 100, Commit::Soon).await
}

/// Connections for pages alone. Matching can use all of the others at once,
/// and a page would wait for seconds until one is free.
pub async fn connect_for_pages() -> Result<PgPool> {
    connect_up_to(limit("HEYA_DB_PAGE_CONNS", 24)?, 4, 400, Commit::OnDisk).await
}

/// Connections for accounts with an age limit below 18. Each has a view in the
/// place of the table `entities`, without explicit songs and without albums that
/// have no other ones. So no list, search, radio or count of such an account can
/// name one, and no query has to ask. They open when somebody needs them.
pub fn below_18(pages: &PgPool) -> PgPool {
    let options = (*pages.connect_options())
        .clone()
        .application_name(BELOW_18);
    PgPoolOptions::new()
        .max_connections(8)
        .idle_timeout(Duration::from_secs(10 * 60))
        .max_lifetime(Duration::from_secs(6 * 60 * 60))
        .acquire_timeout(Duration::from_secs(5))
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::raw_sql(
                    "CREATE TEMP VIEW entities AS SELECT * FROM heya_server.entities
                     WHERE min_age IS NULL OR min_age<18 OR kind NOT IN ('track','album')",
                )
                .execute(conn)
                .await?;
                Ok(())
            })
        })
        .connect_lazy_with(options)
}

const BELOW_18: &str = "heya-below-18";

/// Whether this pool leaves explicit songs out.
pub fn is_below_18(pool: &PgPool) -> bool {
    pool.connect_options().get_application_name() == Some(BELOW_18)
}

/// When a commit answers.
#[derive(Clone, Copy, PartialEq)]
enum Commit {
    OnDisk,
    /// PostgreSQL writes it to the disk within a second.
    Soon,
}

/// The most connections of one pool, from the environment. Background work
/// holds several at once, so a very small pool would stall it.
fn limit(variable: &str, default: u32) -> Result<u32> {
    let Ok(text) = env::var(variable) else {
        return Ok(default);
    };
    // A development server has no background work.
    let least = if crate::environment::development() {
        2
    } else {
        8
    };
    text.trim()
        .parse()
        .ok()
        .filter(|most| (least..=200).contains(most))
        .with_context(|| format!("{variable} must be a number from {least} to 200"))
}

/// Waits for a database that is still starting, as when all containers start
/// together, and says in words what is wrong with it. The pool would only say
/// that its time is over.
async fn reach(options: &PgConnectOptions) -> Result<()> {
    const PATIENCE: Duration = Duration::from_secs(30);
    let place = format!("{}:{}", options.get_host(), options.get_port());
    let began = Instant::now();
    let mut told = false;
    loop {
        let error = match PgConnection::connect_with(options).await {
            Ok(open) => return Ok(open.close().await?),
            Err(error) => error,
        };
        let code = error.as_database_error().and_then(|e| e.code());
        let user = options.get_username();
        let database = options.get_database().unwrap_or(user);
        match code.as_deref() {
            // It is starting, or it stops.
            Some("57P03" | "57P01") => {}
            Some("28P01" | "28000") => bail!(
                "PostgreSQL at {place} refuses the user {user}. Is the password right? One that is changed in .env later does not change the password in the database."
            ),
            Some("3D000") => {
                bail!("PostgreSQL at {place} has no database {database}. Create it first.")
            }
            Some("53300") => bail!("PostgreSQL at {place} has no connection left."),
            _ if matches!(error, sqlx::Error::Io(_)) => {}
            _ => return Err(error).with_context(|| format!("connect to PostgreSQL at {place}")),
        }
        if began.elapsed() > PATIENCE {
            bail!(
                "PostgreSQL at {place} does not answer: {error}. Is it running, and is HEYA_DATABASE_URL right?"
            );
        }
        if !told {
            tracing::warn!(target: "heya::db",
                "PostgreSQL at {place} does not answer yet. Heya waits for up to 30 seconds."
            );
            told = true;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn connect_up_to(most: u32, open: u32, statements: usize, commit: Commit) -> Result<PgPool> {
    let url = crate::environment::secret("HEYA_DATABASE_URL")?.context(
        "Set HEYA_DATABASE_URL to the address of a PostgreSQL database of Heya's own, such as postgres://heya:PASSWORD@db:5432/heya.",
    )?;
    // JIT compiles a statement on every run. Planner overestimates trigger it on
    // short statements, where compiling takes far longer than running.
    let options = url
        .parse::<PgConnectOptions>()
        .context("read HEYA_DATABASE_URL")?
        // A server that was stopped waits for no answer. Without the check a
        // long query goes on until its end.
        .options([
            ("search_path", SCHEMA),
            ("jit", "off"),
            ("client_connection_check_interval", "10s"),
        ])
        // The pages use more statements than the 100 a connection keeps by
        // default, and a dropped one is planned anew: a third of a second for
        // Home. A plan takes about 120 KB in PostgreSQL, so only the
        // connections for pages keep more.
        .statement_cache_capacity(statements)
        // The log names a statement from here on. What costs most in sum is in
        // `pg_stat_statements`.
        .log_slow_statements("warn".parse().expect("a log level"), Duration::from_secs(5));
    let options = match commit {
        Commit::OnDisk => options,
        Commit::Soon => options.options([("synchronous_commit", "off")]),
    };
    reach(&options).await?;
    PgPoolOptions::new()
        .max_connections(most)
        // A new connection has planned nothing, and the first pages on it are
        // slow. Pages keep a few open, and none is replaced every half hour.
        .min_connections(open.min(most))
        .idle_timeout(Duration::from_secs(60 * 60))
        .max_lifetime(Duration::from_secs(6 * 60 * 60))
        .acquire_timeout(Duration::from_secs(5))
        .connect_with(options)
        .await
        .context("connect to PostgreSQL")
}

/// Check that a development server leaves the running one enough connections,
/// and say in the log whose database it uses.
pub async fn share(pool: &PgPool) -> Result<()> {
    const ROOM: i64 = 12;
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
    tracing::warn!(target: "heya::db",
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
pub async fn begin_unsynced(pool: &PgPool) -> sqlx::Result<Transaction<'static, sqlx::Postgres>> {
    pool.begin_with("BEGIN; SET LOCAL synchronous_commit=off")
        .await
}

/// The same on a connection, for what a scan reads from the storage. The next
/// scan finds what a crash loses of it. Later commits of anybody else carry
/// this one to the disk too, so nothing is ever saved without it.
pub async fn begin_found(
    conn: &mut sqlx::PgConnection,
) -> sqlx::Result<Transaction<'_, sqlx::Postgres>> {
    sqlx::Connection::begin_with(conn, "BEGIN; SET LOCAL synchronous_commit=off").await
}

/// A transaction that is on the disk when it ends, also on a connection for
/// background work. For a note that must outlive a crash, such as the one about
/// a file that Heya is going to write beside the media.
pub async fn begin_kept(pool: &PgPool) -> sqlx::Result<Transaction<'static, sqlx::Postgres>> {
    pool.begin_with("BEGIN; SET LOCAL synchronous_commit=on")
        .await
}

/// Let the commit of a transaction that began in the usual way not wait for the
/// disk, once it shows that it holds only signs of life.
pub async fn unsynced(tx: &mut sqlx::PgConnection) -> sqlx::Result<()> {
    sqlx::query("SET LOCAL synchronous_commit=off")
        .execute(tx)
        .await?;
    Ok(())
}

/// Refresh what PostgreSQL knows about the tables that changed since the last
/// time, and give back the space of deleted rows. PostgreSQL does this by itself
/// only after a tenth of a table has changed, so a big import can plan with old
/// numbers for weeks. Reading and writing go on meanwhile.
pub async fn tidy(pool: &PgPool) -> Result<()> {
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
            tracing::warn!(target: "heya::db", %table,%error,"could not refresh a table's statistics");
        }
    }
    Ok(())
}

/// Many searches ask whether a job for a file exists. New jobs would first go
/// to an unsorted list of the index, and each search reads all of that.
async fn sort_jobs_at_once(pool: &PgPool) -> Result<()> {
    let sorted: bool = sqlx::query_scalar(
        "SELECT coalesce('fastupdate=off'=ANY(reloptions),false) FROM pg_class
         WHERE oid='river_job_args_index'::regclass",
    )
    .fetch_one(pool)
    .await?;
    if !sorted {
        sqlx::raw_sql(
            "ALTER INDEX river_job_args_index SET (fastupdate=off);
             SELECT gin_clean_pending_list('river_job_args_index')",
        )
        .execute(pool)
        .await?;
    }
    Ok(())
}

pub async fn migrate(pool: &PgPool) -> Result<()> {
    migrate_with(pool, &MIGRATIONS).await
}

async fn check_path(pool: &PgPool) -> Result<()> {
    let path: String = sqlx::query_scalar("SHOW search_path")
        .fetch_one(pool)
        .await?;
    ensure!(
        path == SCHEMA,
        "refusing a database connection with a different search path"
    );
    Ok(())
}

fn validate_history(rows: &HashMap<i64, (Vec<u8>, bool)>, allow_pending: bool) -> Result<()> {
    let valid = |m: &sqlx::migrate::Migration| {
        rows.get(&m.version)
            .is_some_and(|(checksum, ok)| *ok && checksum.as_slice() == m.checksum.as_ref())
    };
    let last = rows.keys().copied().max().unwrap_or(0);
    ensure!(
        rows.values().all(|(_, ok)| *ok)
            && MIGRATIONS
                .iter()
                .all(|m| valid(m) || (allow_pending && m.version > last)),
        "database migrations differ from this binary"
    );
    let historical = 1..=crate::LAST_BEFORE_TRANSFER;
    if rows.keys().any(|v| historical.contains(v)) {
        ensure!(
            HISTORY.iter().all(valid)
                && rows.keys().filter(|v| historical.contains(v)).count() == HISTORY.iter().count(),
            "incomplete or altered transfer history"
        );
    }
    Ok(())
}

async fn migrate_with(pool: &PgPool, migrations: &Migrator) -> Result<()> {
    check_path(pool).await?;
    let (managed, occupied, legacy, copying): (bool,bool,bool,bool) = sqlx::query_as(
        "SELECT to_regclass('heya_server._sqlx_migrations') IS NOT NULL,
                EXISTS (SELECT FROM pg_class WHERE relnamespace=to_regnamespace('heya_server')
                        AND relkind IN ('r','p','v','S','m','f') AND relname <> '_sqlx_migrations'),
                EXISTS (SELECT FROM pg_tables WHERE schemaname='public' AND tablename NOT LIKE 'river_%'),
                to_regnamespace('heya_transfer') IS NOT NULL",
    ).fetch_one(pool).await?;
    ensure!(!copying, "the offline transfer is incomplete");
    let before = if managed {
        installed(pool).await?
    } else {
        HashMap::new()
    };
    if before.is_empty() {
        ensure!(
            !occupied && !legacy,
            "refusing an occupied database without the new baseline. Stop all servers and run heya transfer"
        );
    } else {
        validate_history(&before, true)?;
    }
    if crate::environment::development() {
        // One that is still being written would become final.
        let last: i64 = env::var("HEYA_DEVELOPMENT_MIGRATIONS")
            .ok()
            .and_then(|number| number.parse().ok())
            .context("set HEYA_DEVELOPMENT_MIGRATIONS to the last committed migration")?;
        let open = MIGRATIONS
            .iter()
            .find(|m| m.version > last && !before.contains_key(&m.version));
        if let Some(open) = open {
            bail!(
                "migration {:04} is not committed: commit it and start again",
                open.version
            );
        }
    }
    // SQLx keeps its lock on the connection when it refuses a migration, so the
    // connection ends here and does not go back to the pool.
    let mut own = pool.acquire().await?.detach();
    drop_half_made(&mut own, &before, migrations).await?;
    let done = migrations.run(&mut own).await;
    own.close().await?;
    done?;
    for new in MIGRATIONS
        .iter()
        .filter(|m| managed && !before.contains_key(&m.version))
    {
        tracing::info!(target: "heya::db", "applied migration {:04} {}", new.version, new.description);
    }
    PostgresMigrator::new(pool.clone()).migrate_up().await?;
    sort_jobs_at_once(pool).await?;
    ready(pool).await?;
    name_newer(pool).await
}

/// Remove the indexes that a waiting migration began to build and did not
/// finish. Its `IF NOT EXISTS` would find the name and leave it at that, and
/// nothing reads such an index. Other broken ones stay for a rebuild.
async fn drop_half_made(
    conn: &mut PgConnection,
    before: &HashMap<i64, (Vec<u8>, bool)>,
    migrations: &Migrator,
) -> sqlx::Result<()> {
    let waiting: Vec<&str> = migrations
        .iter()
        .filter(|m| m.no_tx && !before.contains_key(&m.version))
        .map(|m| m.sql.as_str())
        .collect();
    if waiting.is_empty() || before.is_empty() {
        return Ok(());
    }
    let broken: Vec<(String, String)> = sqlx::query_as(
        "SELECT i.relname::text,format('DROP INDEX CONCURRENTLY IF EXISTS %I.%I',n.nspname,i.relname)
         FROM pg_index x JOIN pg_class i ON i.oid=x.indexrelid
         JOIN pg_namespace n ON n.oid=i.relnamespace
         WHERE n.nspname=current_schema() AND NOT x.indisvalid
           AND NOT EXISTS (SELECT FROM pg_stat_progress_create_index p
               WHERE p.datname=current_database())",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (name, statement) in broken {
        let begins = format!("CREATE INDEX CONCURRENTLY IF NOT EXISTS {name} ");
        if waiting.iter().any(|sql| sql.contains(&begins)) {
            tracing::info!(target: "heya::db", name, "removing an index that was not finished");
            sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

/// The checksum of every applied migration, and whether it succeeded.
async fn installed(pool: &PgPool) -> sqlx::Result<HashMap<i64, (Vec<u8>, bool)>> {
    let rows: Vec<(i64, Vec<u8>, bool)> =
        sqlx::query_as("SELECT version, checksum, success FROM heya_server._sqlx_migrations")
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(version, checksum, success)| (version, (checksum, success)))
        .collect())
}

/// The applied migrations that this program does not know.
async fn newer(pool: &PgPool) -> sqlx::Result<Vec<String>> {
    let known: Vec<i64> = MIGRATIONS
        .iter()
        .chain(HISTORY.iter())
        .map(|m| m.version)
        .collect();
    sqlx::query_scalar(
        "SELECT lpad(version::text,4,'0')||' '||description FROM _sqlx_migrations
         WHERE version<>ALL($1) ORDER BY version",
    )
    .bind(known)
    .fetch_all(pool)
    .await
}

/// Say once when the database comes from a newer server.
pub async fn name_newer(pool: &PgPool) -> Result<()> {
    let newer = newer(pool).await?;
    if !newer.is_empty() {
        tracing::warn!(target: "heya::db",
            migrations = newer.join(", "),
            "the database is newer than this server: update the server soon"
        );
    }
    Ok(())
}

pub async fn ready(pool: &PgPool) -> Result<()> {
    check_ready(pool, false).await
}

async fn check_ready(pool: &PgPool, allow_pending: bool) -> Result<()> {
    check_path(pool).await?;
    validate_history(&installed(pool).await?, allow_pending)?;
    let complete: bool = sqlx::query_scalar(
        "SELECT to_regnamespace('heya_transfer') IS NULL
            AND to_regclass('heya_server.work') IS NOT NULL
            AND to_regclass('heya_server.account_items') IS NOT NULL
            AND to_regclass('heya_server.file_details') IS NOT NULL",
    )
    .fetch_one(pool)
    .await?;
    ensure!(complete, "the server layout is incomplete");
    let river = PostgresMigrator::new(pool.clone()).validate(None).await?;
    ensure!(river.is_valid(), "River migrations pending");
    Ok(())
}

/// Who did an audited action.
#[derive(Clone, Copy)]
pub enum By<'a> {
    Account(Uuid),
    /// A command at the machine, with the name the activity list shows.
    CommandLine(&'a str),
}

/// Record an action that a route and a command share.
pub async fn audit_by(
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
pub async fn audit(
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
    async fn a_newer_database_is_accepted_and_a_changed_or_older_one_is_not() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("newer_test").await;
        assert!(newer(&pool).await?.is_empty());
        sqlx::query(
            "INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time)
             VALUES(9999,'from tomorrow',true,'\\x00',0)",
        )
        .execute(&pool)
        .await?;
        migrate(&pool).await?;
        ready(&pool).await?;
        assert_eq!(newer(&pool).await?, ["9999 from tomorrow"]);

        // One that broke off, also a newer one, left the tables half changed.
        let broken = "UPDATE _sqlx_migrations SET success=NOT success WHERE version=9999";
        sqlx::query(broken).execute(&pool).await?;
        assert!(ready(&pool).await.is_err());
        assert!(migrate(&pool).await.is_err());
        sqlx::query(broken).execute(&pool).await?;
        ready(&pool).await?;

        let last = MIGRATIONS.iter().map(|m| m.version).max().unwrap();
        sqlx::query("UPDATE _sqlx_migrations SET checksum='\\x00' WHERE version=$1")
            .bind(last)
            .execute(&pool)
            .await?;
        assert!(ready(&pool).await.is_err());
        assert!(migrate(&pool).await.is_err());
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version=$1")
            .bind(last)
            .execute(&pool)
            .await?;
        assert!(ready(&pool).await.is_err());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn an_index_that_was_cut_off_is_built_again() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("cut_off_test").await;
        // Exercise the real historical concurrent statement as a pending
        // upgrade on the new baseline. Neither index has a separate receipt now.
        let mut pending = crate::migrations();
        let mut index = HISTORY.iter().find(|m| m.version == 179).unwrap().clone();
        index.version = 10000;
        pending.migrations.to_mut().push(index);
        sqlx::raw_sql(
            "UPDATE pg_index SET indisvalid=false
             WHERE indexrelid IN ('entities_atmos'::regclass,'entities_hdr10_plus'::regclass);",
        )
        .execute(&pool)
        .await?;
        migrate_with(&pool, &pending).await?;
        let valid: Vec<bool> = sqlx::query_scalar(
            "SELECT indisvalid FROM pg_index
             WHERE indexrelid IN ('entities_atmos'::regclass,'entities_hdr10_plus'::regclass)
             ORDER BY indexrelid::regclass::text",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(valid, [true, false]);
        Ok(())
    }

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

        let mut conn = pool.acquire().await?;
        let mut tx = begin_found(&mut conn).await?;
        let inside: String = sqlx::query_scalar(setting).fetch_one(&mut *tx).await?;
        assert_eq!(inside, "off");
        tx.commit().await?;
        drop(conn);
        assert_eq!(outside().await?, "on");

        // Background work saves soon, but what must outlive a crash does wait.
        let work = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(
                url.parse::<PgConnectOptions>()?
                    .options([("jit", "off")])
                    .options([("synchronous_commit", "off")]),
            )
            .await?;
        let both = "SELECT current_setting('synchronous_commit')||current_setting('jit')";
        let soon: String = sqlx::query_scalar(both).fetch_one(&work).await?;
        assert_eq!(soon, "offoff");
        let mut tx = begin_kept(&work).await?;
        let kept: String = sqlx::query_scalar(setting).fetch_one(&mut *tx).await?;
        assert_eq!(kept, "on");
        tx.commit().await?;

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

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn fresh_schema_hides_legacy_rows_and_defers_age_changes() -> Result<()> {
        let pg = crate::test_postgres::Postgres::start().await;
        let (_, pool) = pg.database("private_schema").await;
        migrate(&pool).await?;
        let versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await?;
        assert_eq!(
            versions,
            MIGRATIONS.iter().map(|m| m.version).collect::<Vec<_>>()
        );
        assert_eq!(versions.first(), Some(&0));
        assert!(
            versions[1..]
                .iter()
                .all(|version| *version > crate::LAST_BEFORE_TRANSFER)
        );
        sqlx::raw_sql(
            "CREATE TABLE public.entities (id uuid);
             CREATE TABLE public.entities_details (value text);
             INSERT INTO accounts(username,password_hash,max_age) VALUES ('sample','x',12);
             INSERT INTO libraries(id,name,kind) VALUES (md5('video')::uuid,'Example','movies');
             INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,available)
             VALUES (md5('movie')::uuid, md5('video')::uuid,'one','One','One','One','movie',true);
             INSERT INTO entity_fields(entity_id,field_type,key,ordinal,value)
             VALUES(md5('movie')::uuid,'detail','content_rating',0,'18');"
        ).execute(&pool).await?;
        assert!(
            sqlx::query("SELECT value FROM entities_details")
                .execute(&pool)
                .await
                .is_err()
        );
        let age = || sqlx::query_scalar::<_, i16>("SELECT min_age FROM entities").fetch_one(&pool);
        assert_eq!(age().await?, 18);
        let restricted = below_18(&pool);
        assert_eq!(
            sqlx::query_scalar::<_, i16>("SELECT min_age FROM entities")
                .fetch_one(&restricted)
                .await?,
            18
        );
        restricted.close().await;
        sqlx::query(
            "INSERT INTO entity_fields(entity_id,field_type,key,value)
                     VALUES(md5('movie')::uuid,'edit','content_rating','10')",
        )
        .execute(&pool)
        .await?;
        assert_eq!(age().await?, 10);
        sqlx::query("DELETE FROM entity_fields WHERE field_type='edit'")
            .execute(&pool)
            .await?;
        assert_eq!(age().await?, 18);
        let counts: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM age_due),
                    (SELECT count(*) FROM profile_pending),
                    (SELECT count(*) FROM revisions WHERE scope='profile' AND revision=3),
                    (SELECT count(*) FROM public.entities)",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(counts, (0, 0, 12, 0));
        Ok(())
    }
}
