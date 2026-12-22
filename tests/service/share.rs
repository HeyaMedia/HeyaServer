use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use sqlx::PgPool;
use tokio::process::Command as AsyncCommand;
use uuid::Uuid;

use super::support::{Postgres, Service, command_output, eventually, stdout};

const COUNT: i64 = 5000;

struct Volume(String);

impl Volume {
    async fn create() -> Self {
        let volume = Self(format!("heya-scan-test-{}", Uuid::new_v4().simple()));
        let mut command = AsyncCommand::new("docker");
        command.args(["volume", "create", &volume.0]);
        stdout(
            command_output(command, Duration::from_secs(30)).await,
            "create test volume",
            true,
        );
        volume
    }

    async fn change(&self, script: &str) {
        let mut command = AsyncCommand::new("docker");
        command.args([
            "run",
            "--rm",
            "--network",
            "none",
            "-v",
            &format!("{}:/sample", self.0),
            "--entrypoint",
            "sh",
            "postgres:18-alpine",
            "-ec",
            &format!("cd /sample\n{script}"),
        ]);
        stdout(
            command_output(command, Duration::from_secs(120)).await,
            "populate test volume",
            true,
        );
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        let Ok(mut remove) = Command::new("docker")
            .args(["volume", "rm", &self.0])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            eprintln!("Could not remove test volume {}", self.0);
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while matches!(remove.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        if !matches!(remove.try_wait(), Ok(Some(status)) if status.success()) {
            let _ = remove.kill();
            let _ = remove.wait();
            eprintln!("Could not confirm removal of test volume {}", self.0);
        }
    }
}

#[tokio::test]
#[ignore = "opt-in macOS OrbStack NFS measurement with disposable PostgreSQL"]
async fn orbstack_nfs_library() {
    let volumes = std::env::home_dir()
        .expect("home directory")
        .join("OrbStack/docker/volumes");
    assert!(
        volumes.is_dir(),
        "This optional test needs the OrbStack NFS volume directory."
    );
    let volume = Volume::create().await;
    let postgres = Postgres::with_storage("512m").await;
    let (url, db) = postgres.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    volume
        .change(&format!(
            r#"mkdir Films
        i=0
        while [ "$i" -lt {COUNT} ]; do
            echo fixture > "Films/Example $i (2020).mkv"
            i=$((i+1))
        done"#
        ))
        .await;
    let folder = volumes.join(&volume.0).join("Films");
    eventually("NFS fixture", async || folder.is_dir().then_some(())).await;
    let mut df = AsyncCommand::new("df");
    df.arg("-P").arg(&folder);
    let mount = stdout(
        command_output(df, Duration::from_secs(20)).await,
        "inspect test mount",
        true,
    );
    println!(
        "Share {}",
        mount
            .lines()
            .last()
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
    );
    service
        .cli(&[
            "library",
            "add",
            "share",
            "movies",
            folder.to_str().unwrap(),
        ])
        .await;
    assert_eq!(scan(&service, &folder).await["added"], COUNT);
    let again = scan(&service, &folder).await;
    assert_eq!(again["unchanged"], COUNT);
    assert_eq!(again["probes"], 0);
    volume.change("mv Films Offline").await;
    eventually("NFS fixture disappears", async || {
        (!folder.exists()).then_some(())
    })
    .await;
    service
        .cli_result(&["library", "scan", "share"], false)
        .await;
    assert_eq!(available(&db).await, COUNT);
    volume
        .change("mv 'Offline/Example 1 (2020).mkv' 'Offline/Renamed (2020).mkv'; mv Offline Films")
        .await;
    eventually("NFS fixture returns", async || {
        folder.is_dir().then_some(())
    })
    .await;
    let restored = scan(&service, &folder).await;
    assert_eq!(restored["moved"], 1);
    assert_eq!(restored["unchanged"], COUNT - 1);
    assert_eq!(available(&db).await, COUNT);
}

async fn scan(service: &Service, folder: &Path) -> Value {
    let start = Instant::now();
    let result = service
        .cli_timeout(
            &["library", "scan", "share"],
            true,
            Duration::from_secs(600),
        )
        .await;
    println!(
        "{}: {:.2}s {result}",
        folder.display(),
        start.elapsed().as_secs_f64()
    );
    serde_json::from_str(&result).unwrap()
}

async fn available(db: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM entities WHERE available")
        .fetch_one(db)
        .await
        .unwrap()
}
