use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sqlx::{Connection, PgConnection, PgPool, postgres::PgPoolOptions};
use tokio::sync::OnceCell;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

/// How long a test waits for a state before it counts as stuck. A slow or busy
/// machine must reach the state within it, so no test may measure with it.
pub const WAIT: Duration = Duration::from_secs(60);
pub const POLL: Duration = Duration::from_millis(100);

#[allow(dead_code, reason = "the unit tests share this file and need none")]
pub async fn eventually<T>(description: &str, check: impl AsyncFnMut() -> Option<T>) -> T {
    eventually_within(WAIT, POLL, description, check).await
}

pub async fn eventually_within<T>(
    limit: Duration,
    poll: Duration,
    description: &str,
    mut check: impl AsyncFnMut() -> Option<T>,
) -> T {
    timeout(limit, async {
        loop {
            if let Some(result) = check().await {
                return result;
            }
            sleep(poll).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("Timed out waiting for {description}"))
}

pub async fn command_output(mut command: tokio::process::Command, limit: Duration) -> Output {
    let label = format!("{:?}", command.as_std().get_program());
    command.kill_on_drop(true);
    timeout(limit, command.output())
        .await
        .unwrap_or_else(|_| panic!("Timed out running {label}"))
        .unwrap_or_else(|error| panic!("Could not run {label}: {error}"))
}

pub fn stdout(output: Output, description: &str, success: bool) -> String {
    assert_ne!(
        output.status.code(),
        Some(86),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.status.success(),
        success,
        "{description}: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.code().is_some(),
        "{description} died from a signal"
    );
    String::from_utf8(output.stdout).expect("command output was not UTF-8")
}

/// The server that the tests of this program share.
static SHARED: OnceCell<Arc<Server>> = OnceCell::const_new();

/// The database with every migration that the others are copied from.
const TEMPLATE: &str = "heya_layout";

/// PostgreSQL runs until its standard input closes. That happens at the end of
/// the test program too, however it ends, so no container stays behind.
///
/// Nothing here has to survive a crash. `synchronous_commit` keeps its default,
/// which costs nothing without fsync and which a test checks.
const SCRIPT: &str = "docker-entrypoint.sh postgres \
    -c fsync=off -c full_page_writes=off -c wal_level=minimal -c max_wal_senders=0 \
    -c max_connections=1000 >/tmp/postgres.log 2>&1 & exec cat >/dev/null";

/// A container with PostgreSQL.
struct Server {
    name: String,
    base: String,
    container: Option<Child>,
    /// A migration that fails is the reason for every test that follows.
    template: OnceCell<Result<(), String>>,
}

impl Server {
    /// Nextest starts a process per test. Only use the loopback container
    /// that scripts/test-postgres marked for this run, never a service URL.
    async fn shared() -> Self {
        let Some(port) = std::env::var_os("HEYA_TEST_PG_PORT") else {
            return Self::start("6g").await;
        };
        let port: u16 = port.to_str().unwrap().parse().expect("test database port");
        let run = std::env::var("HEYA_TEST_PG_RUN").expect("test run ID");
        let run = Uuid::parse_str(&run).expect("test run ID").simple();
        let password = std::env::var("HEYA_TEST_PG_PASSWORD").expect("test database password");
        let password = Uuid::parse_str(&password)
            .expect("test database password")
            .simple();
        let base = format!("postgres://postgres:{password}@127.0.0.1:{port}");
        let mut admin = PgConnection::connect(&format!("{base}/postgres"))
            .await
            .expect("connect to shared test PostgreSQL");
        let marker: String = sqlx::query_scalar("SHOW heya.test_run")
            .fetch_one(&mut admin)
            .await
            .expect("missing test database marker");
        assert_eq!(marker, run.to_string(), "wrong test database");
        admin.close().await.expect("leave shared test PostgreSQL");
        Self {
            name: String::new(),
            base,
            container: None,
            template: OnceCell::new(),
        }
    }

    async fn start(size: &str) -> Self {
        let password = Uuid::new_v4().simple().to_string();
        let name = format!("heya-rust-test-{}", Uuid::new_v4());
        // Another version can be tried with the same tests.
        let image =
            std::env::var("HEYA_TEST_POSTGRES").unwrap_or_else(|_| "postgres:19-alpine".into());
        let container = Command::new("docker")
            .args([
                "run",
                "--rm",
                "-i",
                "--name",
                &name,
                "--tmpfs",
                &format!("/var/lib/postgresql:rw,size={size}"),
                // Parallel queries of all tests share it.
                "--shm-size",
                "1g",
                "-p",
                "127.0.0.1::5432",
                "-e",
                "POSTGRES_PASSWORD",
                "--entrypoint",
                "sh",
                &image,
                "-c",
                SCRIPT,
            ])
            .env("POSTGRES_PASSWORD", &password)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("start disposable PostgreSQL");
        let mut db = Self {
            name,
            base: String::new(),
            container: Some(container),
            template: OnceCell::new(),
        };
        // The first start may have to fetch the image.
        eventually_within(
            Duration::from_secs(120),
            POLL,
            "PostgreSQL readiness",
            async || {
                if let Some(status) = db.container.as_mut().unwrap().try_wait().unwrap() {
                    panic!("disposable PostgreSQL ended: {status}");
                }
                let mut ready = tokio::process::Command::new("docker");
                ready.args([
                    "exec",
                    &db.name,
                    "pg_isready",
                    "-qh",
                    "127.0.0.1",
                    "-U",
                    "postgres",
                ]);
                command_output(ready, WAIT)
                    .await
                    .status
                    .success()
                    .then_some(())
            },
        )
        .await;

        let mut port = tokio::process::Command::new("docker");
        port.args(["port", &db.name, "5432/tcp"]);
        let binding = stdout(
            command_output(port, WAIT).await,
            "find disposable PostgreSQL port",
            true,
        );
        let address = binding
            .trim()
            .parse::<std::net::SocketAddr>()
            .expect("PostgreSQL port binding");
        assert!(address.ip().is_loopback());
        db.base = format!("postgres://postgres:{password}@{address}");
        db
    }

    /// Run statements that belong to no database.
    async fn run(&self, statements: &[String]) {
        let mut admin = PgConnection::connect(&format!("{}/postgres", self.base))
            .await
            .expect("connect to disposable PostgreSQL");
        for statement in statements {
            sqlx::query(sqlx::AssertSqlSafe(statement.as_str()))
                .execute(&mut admin)
                .await
                .unwrap_or_else(|error| panic!("{statement}: {error}"));
        }
        admin.close().await.expect("leave disposable PostgreSQL");
    }

    /// Migrate the template once. PostgreSQL copies only a database that
    /// nobody uses, so it takes no connections afterwards.
    async fn template(&self) {
        let made = self
            .template
            .get_or_init(|| async {
                // Keep one session lock across creation, migration and sealing.
                // An interrupted migration leaves the database open, never ready to copy.
                let mut admin = PgConnection::connect(&format!("{}/postgres", self.base))
                    .await
                    .expect("connect to prepare template");
                sqlx::query("SELECT pg_advisory_lock(716953840)")
                    .execute(&mut admin)
                    .await
                    .expect("lock test template");
                let sealed: Option<bool> =
                    sqlx::query_scalar("SELECT NOT datallowconn FROM pg_database WHERE datname=$1")
                        .bind(TEMPLATE)
                        .fetch_optional(&mut admin)
                        .await
                        .expect("check test template");
                match sealed {
                    Some(true) => return Ok(()),
                    Some(false) => return Err("a previous migration did not finish".into()),
                    None => self.run(&[format!("CREATE DATABASE {TEMPLATE}")]).await,
                }
                let mut db = PgConnection::connect(&format!("{}/{TEMPLATE}", self.base))
                    .await
                    .expect("connect to the template");
                sqlx::query("SET search_path=heya_server")
                    .execute(&mut db)
                    .await
                    .map_err(|error| error.to_string())?;
                let migrated = heya_base::migrations().run(&mut db).await;
                db.close().await.expect("leave the template");
                migrated.map_err(|error| error.to_string())?;
                self.run(&[format!(
                    "ALTER DATABASE {TEMPLATE} WITH ALLOW_CONNECTIONS false"
                )])
                .await;
                admin.close().await.expect("unlock test template");
                Ok(())
            })
            .await;
        if let Err(error) = made {
            panic!("the migrations fail: {error}");
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let Some(container) = self.container.as_mut() else {
            return;
        };
        drop(container.stdin.take());
        let deadline = Instant::now() + WAIT;
        while matches!(container.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
        if matches!(container.try_wait(), Ok(None)) {
            let _ = container.kill();
            let _ = container.wait();
            eprintln!("Could not confirm removal of test container {}", self.name);
        }
    }
}

/// The databases of one test. They go away with it.
pub struct Postgres {
    server: Arc<Server>,
    databases: Mutex<Vec<String>>,
}

impl Postgres {
    /// Use the server that all tests share. Its databases are copies of one
    /// template, so tables have the same number in each: a query on `pg_locks`
    /// or `pg_stat_activity` has to name its database.
    pub async fn start() -> Self {
        let server = SHARED
            .get_or_init(|| async { Arc::new(Server::shared().await) })
            .await;
        Self::on(server.clone())
    }

    /// Start a server for this test alone, for amounts of data that would
    /// crowd out the others.
    #[allow(dead_code, reason = "only the Sonic tests request a storage limit")]
    pub async fn with_storage(size: &str) -> Self {
        Self::on(Arc::new(Server::start(size).await))
    }

    fn on(server: Arc<Server>) -> Self {
        Self {
            server,
            databases: Mutex::default(),
        }
    }

    /// A new database with every migration.
    pub async fn database(&self, name: &str) -> (String, PgPool) {
        self.server.template().await;
        self.create(name, TEMPLATE).await
    }

    /// A new database without any table, for tests of the migrations.
    #[allow(dead_code, reason = "the unit tests share this file and need none")]
    pub async fn empty_database(&self, name: &str) -> (String, PgPool) {
        self.create(name, "template1").await
    }

    async fn create(&self, name: &str, template: &str) -> (String, PgPool) {
        assert!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
        );
        let name = format!("{name}_{}", Uuid::new_v4().simple());
        self.server
            .run(&[format!("CREATE DATABASE \"{name}\" TEMPLATE {template}")])
            .await;
        let url = format!(
            "{}/{name}?options%5Bsearch_path%5D=heya_server",
            self.server.base
        );
        self.databases.lock().unwrap().push(name);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(WAIT)
            .connect(&url)
            .await
            .expect("connect to test database");
        (url, pool)
    }
}

impl Drop for Postgres {
    fn drop(&mut self) {
        // A server of its own goes away with everything in it.
        if Arc::strong_count(&self.server) == 1 {
            return;
        }
        let server = self.server.clone();
        let statements: Vec<_> = std::mem::take(&mut *self.databases.lock().unwrap())
            .into_iter()
            .map(|name| format!("DROP DATABASE \"{name}\" WITH (FORCE)"))
            .collect();
        // The runtime of the test cannot wait here, so another one does.
        let dropped = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async { timeout(WAIT, server.run(&statements)).await })
        })
        .join();
        if !matches!(dropped, Ok(Ok(()))) {
            eprintln!("Could not remove the databases of a test");
        }
    }
}
