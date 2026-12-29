use std::fs::{self, File};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use reqwest::{Client, Response};
use serde_json::Value;
use sqlx::PgPool;
use tempfile::TempDir;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

#[path = "postgres.rs"]
mod postgres;
use postgres::{POLL, WAIT};
pub use postgres::{Postgres, eventually, eventually_within};
pub use postgres::{command_output, stdout};

pub struct Service {
    binary: &'static str,
    database_variable: &'static str,
    database_url: String,
    settings: Vec<(&'static str, String)>,
    client: Client,
}

impl Service {
    pub fn new(database_url: String) -> Self {
        Self {
            binary: env!("CARGO_BIN_EXE_heya"),
            database_variable: "HEYA_DATABASE_URL",
            database_url,
            // The tests wait for what the passes do.
            settings: vec![("HEYA_NO_START_DELAY", "1".into())],
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap(),
        }
    }

    pub fn setting(&mut self, key: &'static str, value: impl Into<String>) {
        self.settings.retain(|(existing, _)| *existing != key);
        self.settings.push((key, value.into()));
    }

    pub fn clear_setting(&mut self, key: &str) {
        self.settings.retain(|(existing, _)| *existing != key);
    }

    fn command(&self, data: &Path) -> Command {
        let mut command = Command::new(self.binary);
        command.env_clear();
        for key in [
            "PATH",
            "DYLD_LIBRARY_PATH",
            "LD_LIBRARY_PATH",
            "TMPDIR",
            "LLVM_PROFILE_FILE",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command
            .env("RUST_LOG", "info")
            .env("HEYA_TEST_LOOPBACK", "1")
            .env("HEYA_DATA_DIR", data)
            .env("HEYA_METADATA_DATA_DIR", data)
            // No test asks the real services: libraries may look up from the start.
            .env("HEYA_UNISON_URL", "http://127.0.0.1:1")
            .env("HEYA_LRCLIB_URL", "http://127.0.0.1:1")
            .env("HEYA_WEATHER_URL", "http://127.0.0.1:1")
            .envs(self.settings.iter().map(|(key, value)| (*key, value)))
            .env(self.database_variable, &self.database_url)
            .current_dir(data)
            .stdin(Stdio::null());
        command
    }

    pub async fn cli(&self, args: &[&str]) -> String {
        self.cli_result(args, true).await
    }

    pub async fn cli_result(&self, args: &[&str], success: bool) -> String {
        self.cli_timeout(args, success, WAIT).await
    }

    pub async fn cli_timeout(&self, args: &[&str], success: bool, limit: Duration) -> String {
        let data = tempfile::tempdir().unwrap();
        let mut command = tokio::process::Command::from(self.command(data.path()));
        command.args(args);
        stdout(
            command_output(command, limit).await,
            &format!("{args:?}"),
            success,
        )
    }

    /// What a successful command logged.
    pub async fn cli_log(&self, args: &[&str]) -> String {
        let data = tempfile::tempdir().unwrap();
        let mut command = tokio::process::Command::from(self.command(data.path()));
        command.args(args);
        let output = command_output(command, WAIT).await;
        let log = String::from_utf8_lossy(&output.stderr).into_owned();
        let said = stdout(output, &format!("{args:?}"), true);
        format!("{said}\n{log}")
    }

    pub async fn failure(&self, args: &[&str], error: &str) {
        let data = tempfile::tempdir().unwrap();
        let mut command = tokio::process::Command::from(self.command(data.path()));
        command.args(args);
        let output = command_output(command, WAIT).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(error), "{args:?}: {stderr}");
        assert!(stdout(output, &format!("{args:?}"), false).is_empty());
    }

    pub async fn account(&self, username: &str, library: &str) -> Value {
        let credentials = self.create_account(username, false).await;
        self.cli(&["user", "grant", username, library]).await;
        credentials
    }

    pub async fn create_account(&self, username: &str, admin: bool) -> Value {
        let password = Uuid::new_v4().simple().to_string();
        let mut args = vec!["user", "add", username, "--password-stdin"];
        if admin {
            args.push("--admin");
        }
        self.cli_input(&args, &password).await;
        serde_json::json!({"username": username, "password": password})
    }

    /// Run a command that reads one line, such as a password.
    pub async fn cli_input(&self, args: &[&str], line: &str) {
        use tokio::io::AsyncWriteExt;

        let data = tempfile::tempdir().unwrap();
        let mut command = tokio::process::Command::from(self.command(data.path()));
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().expect("start the command");
        let output = timeout(WAIT, async {
            let mut input = child.stdin.take().unwrap();
            input
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
            drop(input);
            child.wait_with_output().await.unwrap()
        })
        .await
        .expect("the command timed out");
        stdout(output, "run a command with input", true);
    }

    pub async fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.cli(args).await).expect("JSON from service CLI")
    }

    pub async fn start(&self, role: &str) -> RunningService {
        let data = tempfile::tempdir().unwrap();
        let log = File::create(data.path().join("service.log")).unwrap();
        let mut command = self.command(data.path());
        command
            .args(["--log-json", role])
            // Child owns the writer until the test stops it or exits.
            .env("HEYA_TEST_PARENT_PIPE", "1")
            .stdin(Stdio::piped())
            .stderr(log)
            .stdout(Stdio::null());
        if role == "serve" {
            command.args(["--listen", "127.0.0.1:0"]);
        }
        let child = command.spawn().expect("start service role");
        let mut running = RunningService {
            child,
            data,
            url: None,
        };
        let result = timeout(WAIT, async {
            loop {
                assert!(
                    running.child.try_wait().unwrap().is_none(),
                    "{role} exited:\n{}",
                    running.log()
                );
                for line in running.log().lines() {
                    let Ok(event) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    let fields = &event["fields"];
                    if role == "serve" {
                        if let Some(address) = fields["address"].as_str() {
                            let address = address
                                .parse::<std::net::SocketAddr>()
                                .expect("service address");
                            assert!(address.ip().is_loopback());
                            return Some(format!("http://{address}"));
                        }
                    } else if (role == "worker" && fields["message"] == "worker started")
                        || (role == "cron" && fields["message"] == "scheduler started")
                    {
                        return None;
                    }
                }
                sleep(POLL).await;
            }
        })
        .await;
        running.url = result.unwrap_or_else(|_| panic!("{role} did not start:\n{}", running.log()));
        running
    }

    pub async fn get(&self, url: &str, status: u16) -> Response {
        let response = self
            .client
            .get(url)
            .send()
            .await
            .expect("test service response");
        assert_eq!(response.status().as_u16(), status, "GET {url}");
        assert!(response.headers().contains_key("x-request-id"), "GET {url}");
        response
    }
}

pub struct Api<'a> {
    service: &'a Service,
    running: &'a RunningService,
    token: String,
}

impl<'a> Api<'a> {
    pub fn public(service: &'a Service, running: &'a RunningService) -> Self {
        Self {
            service,
            running,
            token: String::new(),
        }
    }

    /// A client that sends a bearer token it already holds.
    pub fn bearer(service: &'a Service, running: &'a RunningService, token: &str) -> Self {
        let mut api = Self::public(service, running);
        api.token = token.into();
        api
    }

    pub async fn login(
        service: &'a Service,
        running: &'a RunningService,
        credentials: &Value,
    ) -> Self {
        let mut api = Self::public(service, running);
        let session = api
            .request(
                reqwest::Method::POST,
                "/v1/sessions",
                Some(credentials),
                200,
            )
            .await;
        api.token = session["token"].as_str().expect("session token").into();
        api
    }

    pub fn url(&self, path: &str) -> String {
        self.running.url(path)
    }

    pub fn session_token(&self) -> &str {
        &self.token
    }

    pub async fn media(&self, path: &str) -> Vec<u8> {
        self.bytes(path, "no-store").await
    }

    /// The body of an answer whose cache rule contains `cache`.
    pub async fn bytes(&self, path: &str, cache: &str) -> Vec<u8> {
        let request = self.service.client.get(self.running.url(path));
        let request = if self.token.is_empty() {
            request
        } else {
            request.bearer_auth(&self.token)
        };
        let response = request.send().await.unwrap();
        assert_eq!(response.status().as_u16(), 200, "{path}");
        assert!(
            response.headers()[reqwest::header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .contains(cache),
            "{path}"
        );
        response.bytes().await.unwrap().to_vec()
    }

    /// An answer that does not end, as an event stream, read part by part.
    pub async fn open(&self, path: &str) -> reqwest::Response {
        let response = self
            .service
            .client
            .get(self.running.url(path))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200, "{path}");
        response
    }

    /// The status and the whole answer, to compare one refusal with another.
    pub async fn answer(&self, method: reqwest::Method, path: &str) -> (u16, Vec<u8>) {
        let response = self
            .service
            .client
            .request(method, self.running.url(path))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        (status, response.bytes().await.unwrap().to_vec())
    }

    pub async fn range(&self, path: &str, bytes: &str) -> Vec<u8> {
        let response = self
            .service
            .client
            .get(self.running.url(path))
            .bearer_auth(&self.token)
            .header(reqwest::header::RANGE, bytes)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 206, "{path}");
        assert!(
            response.headers()[reqwest::header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .contains("no-store"),
            "{path}"
        );
        response.bytes().await.unwrap().to_vec()
    }

    pub async fn transfer(
        &self,
        method: reqwest::Method,
        path: &str,
        range: Option<&str>,
        code: u16,
    ) {
        let mut request = self.service.client.request(method, self.running.url(path));
        if !self.token.is_empty() {
            request = request.bearer_auth(&self.token);
        }
        if let Some(range) = range {
            request = request.header(reqwest::header::RANGE, range);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status().as_u16(), code, "{path}");
        assert!(
            response.headers()[reqwest::header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .contains("no-store"),
            "{path}"
        );
    }

    pub async fn get(&self, path: &str) -> Value {
        self.request(reqwest::Method::GET, path, None, 200).await
    }

    pub async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        status: u16,
    ) -> Value {
        self.with_headers(method, path, body, status).await.0
    }

    pub async fn with_headers(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        status: u16,
    ) -> (Value, reqwest::header::HeaderMap) {
        let response = self.exchange(method, path, body, None, status).await;
        let headers = response.headers().clone();
        let content = response.bytes().await.unwrap();
        let body = if content.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&content).unwrap()
        };
        (body, headers)
    }

    pub async fn exchange(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        range: Option<&str>,
        status: u16,
    ) -> Response {
        let response = self.send(method, path, body, range).await;
        let got = response.status().as_u16();
        if got != status {
            let answer = response.text().await.unwrap_or_default();
            panic!("{path}: {got} instead of {status}: {answer}");
        }
        response
    }

    /// Ask for a picture: its type and its bytes.
    pub async fn painted(&self, path: &str, body: &Value) -> (String, Vec<u8>) {
        let request = self.service.client.post(self.running.url(path));
        let response = request
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200, "{path}");
        let kind = response.headers()[reqwest::header::CONTENT_TYPE].to_str();
        let kind = kind.unwrap().to_owned();
        (kind, response.bytes().await.unwrap().to_vec())
    }

    /// Send the bytes of a file.
    pub async fn upload(&self, path: &str, file: &[u8], status: u16) -> Value {
        let response = self
            .service
            .client
            .post(self.running.url(path))
            .bearer_auth(&self.token)
            .body(file.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), status, "{path}");
        response.json().await.unwrap()
    }

    pub async fn send_status(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> u16 {
        self.send(method, path, body, None).await.status().as_u16()
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        range: Option<&str>,
    ) -> Response {
        let mut request = self.service.client.request(method, self.running.url(path));
        if !self.token.is_empty() {
            request = request.bearer_auth(&self.token);
        }
        if let Some(body) = body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_string());
        }
        if let Some(range) = range {
            request = request.header(reqwest::header::RANGE, range);
        }
        let response = request.send().await.expect("client service response");
        assert!(
            response.headers()[reqwest::header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .contains("no-store"),
            "{path}"
        );
        response
    }
}

pub struct RunningService {
    child: Child,
    data: TempDir,
    url: Option<String>,
}

impl RunningService {
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.url.as_deref().expect("HTTP service URL"))
    }

    pub fn log(&self) -> String {
        fs::read_to_string(self.data.path().join("service.log")).unwrap_or_default()
    }

    /// Only for recovery tests that must interrupt a write in progress.
    pub fn crash(mut self) {
        self.child.kill().expect("kill service for recovery test");
        self.child.wait().expect("reap killed service");
    }

    pub async fn stop(mut self) {
        let began = Instant::now();
        let mut signal = tokio::process::Command::new("kill");
        signal.args(["-TERM", &self.child.id().to_string()]);
        stdout(
            command_output(signal, WAIT).await,
            "signal service shutdown",
            true,
        );
        let status = timeout(WAIT, async {
            loop {
                if let Some(status) = self.child.try_wait().unwrap() {
                    return status;
                }
                sleep(CHECK_EXIT).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            let _ = self.child.kill();
            let _ = self.child.wait();
            panic!(
                "Service did not stop in {WAIT:?}, killed it:\n{}",
                self.log()
            );
        });
        record_stop(began);
        assert!(status.success(), "{status}\n{}", self.log());
        assert!(
            !self.log().contains("could not dispatch deferred sources"),
            "{}",
            self.log()
        );
    }
}

// Explicit stop allows the worker to finish its jobs. Drop may run during unwinding.
const DRAIN: Duration = Duration::from_secs(3);
const CHECK_EXIT: Duration = Duration::from_millis(10);

fn record_stop(began: Instant) {
    if began.elapsed() >= Duration::from_secs(1) || std::env::var_os("HEYA_TEST_TIMINGS").is_some()
    {
        eprintln!("service stopped in {} ms", began.elapsed().as_millis());
    }
}

impl Drop for RunningService {
    fn drop(&mut self) {
        match self.child.try_wait() {
            Ok(None) => (),
            Ok(Some(status)) if status.code() == Some(86) => {
                if std::thread::panicking() {
                    eprintln!("{}", self.log());
                    return;
                }
                panic!("{}", self.log());
            }
            _ => return,
        }
        let began = Instant::now();
        // Drop also runs during unwinding. Reap only our own child and never panic.
        let pid = self.child.id().to_string();
        if Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .is_ok_and(|s| s.success())
        {
            while began.elapsed() < DRAIN {
                if let Ok(Some(_)) = self.child.try_wait() {
                    record_stop(began);
                    return;
                }
                std::thread::sleep(CHECK_EXIT);
            }
        }
        eprintln!("service {pid} did not stop after SIGTERM, killing it");
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub async fn framework(service: &Service, db: &PgPool) {
    service.cli_result(&["stats"], false).await;
    service.cli(&["migrate"]).await;
    service.cli(&["migrate"]).await;
    let spec = service.json(&["openapi"]).await;
    let server = service.start("serve").await;
    for path in ["/health/live", "/health/ready", "/docs", "/docs/scalar.js"] {
        assert!(
            !service
                .get(&server.url(path), 200)
                .await
                .bytes()
                .await
                .unwrap()
                .is_empty(),
            "{path}"
        );
    }
    assert_eq!(get_json(service, &server, "/openapi.json").await, spec);
    // Totals and schedules are for administrators only.
    service.get(&server.url("/stats"), 401).await;
    service.cli(&["queue-ping"]).await;
    assert_eq!(
        service.json(&["stats", "--json"]).await["queue"]["waiting"],
        1
    );
    let worker = service.start("worker").await;
    eventually("queue probe completion", async || {
        let state: String =
            sqlx::query_scalar("SELECT state::text FROM river_job WHERE kind='probe'")
                .fetch_one(db)
                .await
                .unwrap();
        (state == "completed").then_some(())
    })
    .await;
    worker.stop().await;
    sqlx::query("ALTER TABLE _sqlx_migrations RENAME TO offline")
        .execute(db)
        .await
        .unwrap();
    service.get(&server.url("/health/live"), 200).await;
    service.get(&server.url("/health/ready"), 503).await;
    sqlx::query("ALTER TABLE offline RENAME TO _sqlx_migrations")
        .execute(db)
        .await
        .unwrap();
    service.get(&server.url("/health/ready"), 200).await;
    server.stop().await;
}

pub async fn get_json(service: &Service, server: &RunningService, path: &str) -> Value {
    let body = service
        .get(&server.url(path), 200)
        .await
        .bytes()
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}
