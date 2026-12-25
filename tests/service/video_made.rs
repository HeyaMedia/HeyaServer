use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration};

use reqwest::Method;
use serde_json::Value;
use sqlx::PgPool;
use tokio::{process::Command, time::timeout};

use super::support::{Api, Postgres, Service, eventually};

const ADMIN: &str = "/v1/admin/previews";

/// A media tool that says one thing and fails.
fn broken_tools(folder: &Path, says: &str) {
    for name in ["ffmpeg", "ffprobe"] {
        let tool = folder.join(name);
        fs::write(&tool, format!("#!/bin/sh\necho \"{says}\" >&2\nexit 1\n")).unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

async fn noted(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT outcome FROM video_made WHERE kind='trickplay'")
        .fetch_all(db)
        .await
        .unwrap()
}

/// Ask for the pictures and run a worker until the request is used up.
async fn attempt(service: &Service, admin: &Api<'_>, db: &PgPool, queue: &str, end: &str) {
    sqlx::query("DELETE FROM river_job")
        .execute(db)
        .await
        .unwrap();
    admin.request(Method::POST, queue, None, 202).await;
    let worker = service.start("worker").await;
    // Three attempts, with River's pauses between them.
    let finished = timeout(Duration::from_secs(120), async {
        loop {
            let ended: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM river_job
                 WHERE kind='video_trickplay' AND state::text=$1)",
            )
            .bind(end)
            .fetch_one(db)
            .await
            .unwrap();
            if ended {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    });
    finished.await.expect("the preview job did not end");
    worker.stop().await;
}

async fn state(admin: &Api<'_>) -> (u64, u64, u64) {
    let found: Value = admin.get(ADMIN).await;
    let library = &found["libraries"][0];
    let of = |key: &str| library[key].as_u64().expect("a number");
    (of("ready"), of("dropped"), of("failed"))
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn a_video_is_prepared_once_and_only_its_own_fault_is_kept() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url.clone());
    // The workers have their own settings, to run with other tools.
    let mut workers = Service::new(url);
    let media = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let tools = tempfile::tempdir().unwrap();
    workers.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    let film = media.path().join("Clip (2024).mp4");
    let status = timeout(
        Duration::from_secs(30),
        Command::new("ffmpeg")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=320x180:rate=24:d=12")
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&film)
            .status(),
    )
    .await
    .unwrap()
    .expect("run FFmpeg");
    assert!(status.success());
    let mut service = service;
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let root = media.path().to_str().unwrap();
    service
        .cli(&["library", "add", "films", "movies", root])
        .await;
    service.cli(&["library", "scan", "films"]).await;
    let library: uuid::Uuid = sqlx::query_scalar("SELECT id FROM libraries")
        .fetch_one(&db)
        .await
        .unwrap();
    let queue = format!("/v1/admin/libraries/{library}/previews");
    let owner = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let admin = Api::login(&service, &server, &owner).await;
    let path = std::env::var("PATH").unwrap();

    // A tool that lacks a part says nothing about the file.
    broken_tools(tools.path(), "No such filter: 'libplacebo'");
    workers.setting("PATH", tools.path().to_str().unwrap());
    attempt(&workers, &admin, &db, &queue, "discarded").await;
    assert_eq!(noted(&db).await, Vec::<String>::new());

    // Nor does storage that does not have the file now.
    workers.setting("PATH", path.clone());
    let away = media.path().join("away");
    fs::rename(&film, &away).unwrap();
    attempt(&workers, &admin, &db, &queue, "discarded").await;
    assert_eq!(noted(&db).await, Vec::<String>::new());
    fs::rename(&away, &film).unwrap();
    // The moves gave the file a new change time, so it counts as another one.
    service.cli(&["library", "scan", "films"]).await;

    // Data that cannot be decoded is the file's own fault.
    broken_tools(tools.path(), "Invalid data found when processing input");
    workers.setting("PATH", tools.path().to_str().unwrap());
    attempt(&workers, &admin, &db, &queue, "discarded").await;
    assert_eq!(noted(&db).await, ["failed"]);
    assert_eq!(state(&admin).await, (0, 0, 1));

    // An administrator who asks again gets another attempt.
    workers.setting("PATH", path);
    attempt(&workers, &admin, &db, &queue, "completed").await;
    assert_eq!(noted(&db).await, ["made"]);
    assert_eq!(state(&admin).await, (1, 0, 0));
    admin
        .request(Method::DELETE, "/v1/admin/video-cache", None, 200)
        .await;
    assert_eq!(state(&admin).await, (0, 1, 0));

    // The queue has forgotten the job and the cache the pictures, and the walk
    // still leaves the file alone. The other index has no mark, so it shows
    // that the walk has run.
    sqlx::raw_sql("DELETE FROM river_job; DELETE FROM video_made WHERE kind='keyframes'")
        .execute(&db)
        .await
        .unwrap();
    let worker = workers.start("worker").await;
    eventually("the walk has run", async || {
        let found: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT FROM river_job WHERE kind='video_keyframes')")
                .fetch_one(&db)
                .await
                .unwrap();
        found.then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let again: i64 =
        sqlx::query_scalar("SELECT count(*) FROM river_job WHERE kind='video_trickplay'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(again, 0);
    worker.stop().await;
    server.stop().await;
}
