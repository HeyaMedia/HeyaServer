use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

pub const WAIT: Duration = Duration::from_secs(20);
pub const POLL: Duration = Duration::from_millis(100);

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

pub struct Postgres {
    name: String,
    base: String,
}

impl Postgres {
    pub async fn start() -> Self {
        Self::with_storage("256m").await
    }

    pub async fn with_storage(size: &str) -> Self {
        let password = Uuid::new_v4().simple().to_string();
        let mut db = Self {
            name: format!("heya-rust-test-{}", Uuid::new_v4()),
            base: String::new(),
        };
        let mut run = tokio::process::Command::new("docker");
        run.args([
            "run",
            "--rm",
            "-d",
            "--name",
            &db.name,
            "--tmpfs",
            &format!("/var/lib/postgresql:rw,size={size}"),
            "-p",
            "127.0.0.1::5432",
            "-e",
            "POSTGRES_PASSWORD",
            "postgres:18-alpine",
        ])
        .env("POSTGRES_PASSWORD", &password);
        stdout(
            command_output(run, Duration::from_secs(120)).await,
            "start disposable PostgreSQL",
            true,
        );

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
        eventually("PostgreSQL readiness", async || {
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
        })
        .await;
        db
    }

    pub async fn database(&self, name: &str) -> (String, PgPool) {
        assert!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
        );
        let options = || {
            PgPoolOptions::new()
                .max_connections(4)
                .acquire_timeout(WAIT)
        };
        let admin = options()
            .connect(&format!("{}/postgres", self.base))
            .await
            .expect("connect to disposable PostgreSQL");
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
            .execute(&admin)
            .await
            .expect("create test database");
        admin.close().await;
        let url = format!("{}/{name}", self.base);
        let pool = options()
            .connect(&url)
            .await
            .expect("connect to test database");
        (url, pool)
    }
}

impl Drop for Postgres {
    fn drop(&mut self) {
        let Ok(mut cleanup) = Command::new("docker")
            .args(["rm", "-f", "-v", &self.name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            eprintln!("Could not remove test container {}", self.name);
            return;
        };
        let deadline = Instant::now() + WAIT;
        while matches!(cleanup.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
        if !matches!(cleanup.try_wait(), Ok(Some(status)) if status.success()) {
            let _ = cleanup.kill();
            let _ = cleanup.wait();
            eprintln!("Could not confirm removal of test container {}", self.name);
        }
    }
}
