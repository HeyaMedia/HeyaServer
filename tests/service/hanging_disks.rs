//! A library folder whose disks hang. A pipe without a writer stands in for a
//! file on such disks: opening it never comes back, and gives no error.
use std::{
    path::Path,
    time::{Duration, Instant},
};

use reqwest::Method;
use serde_json::Value;

use super::support::{Api, Postgres, Service};

async fn film(file: &Path) {
    let mut command = tokio::process::Command::new("ffmpeg");
    command.args(["-v", "error", "-y", "-f", "lavfi", "-i"]);
    command.args(["testsrc=size=64x64:rate=5:duration=1", "-c:v", "libx264"]);
    assert!(command.arg(file).status().await.unwrap().success());
}

/// Ask until the answer fits. Longer than other tests, as Heya waits for disks
/// that only slept.
async fn until(api: &Api<'_>, path: &str, fits: impl Fn(&Value) -> bool) -> Value {
    let began = Instant::now();
    loop {
        let answer = api.get(path).await;
        if fits(&answer) {
            return answer;
        }
        assert!(began.elapsed() < Duration::from_secs(60), "{answer}");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn a_folder_that_hangs_holds_up_nothing_else() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let folder = data.path().join("Films");
    std::fs::create_dir(&folder).unwrap();
    let file = folder.join("Quiet Harbour (2020).mkv");
    film(&file).await;
    let mut service = Service::new(url);
    service.setting("HEYA_OFFLINE", "true");
    service.setting("HEYA_WORKER", "true");
    service.cli(&["migrate"]).await;
    let root = folder.to_str().unwrap();
    service
        .cli(&["library", "add", "Films", "movies", root])
        .await;
    service.cli(&["library", "scan", "Films"]).await;
    let owner = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "Films"]).await;

    // From here on the only file hangs.
    std::fs::remove_file(&file).unwrap();
    let made = std::process::Command::new("mkfifo").arg(&file).status();
    assert!(made.unwrap().success());
    let began = Instant::now();
    let running = service.start("serve").await;
    assert!(began.elapsed() < Duration::from_secs(15), "a slow start");
    let api = Api::login(&service, &running, &owner).await;
    assert_eq!(api.get("/v1/admin/disks").await, serde_json::json!([]));
    let library = api.get("/v1/admin/libraries").await[0]["id"].clone();
    let library = library.as_str().unwrap();
    let scans = format!("/v1/admin/libraries/{library}/scans");
    let body = serde_json::json!({});
    let id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM library_files")
        .fetch_one(&db)
        .await
        .unwrap();
    let state: (String, String) =
        sqlx::query_as("SELECT status,class FROM library_files WHERE id=$1")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(state, ("ok".into(), "primary".into()), "{}", running.log());
    let ticket = format!("/v1/files/{id}/ticket");
    // Somebody plays from the folder, and Heya looks at its disks.
    let play = async |api: &Api<'_>| {
        let ticket = api.request(Method::POST, &ticket, None, 200).await;
        api.answer(Method::GET, ticket["url"].as_str().unwrap())
            .await
    };
    // Nothing comes, and they give up.
    let given_up = tokio::time::timeout(Duration::from_secs(3), play(&api)).await;
    assert!(given_up.is_err(), "the pipe does not hang");

    let silent = |answer: &Value| answer[0]["until"].is_null() && answer[0]["since"].is_string();
    let seen = until(&api, "/v1/admin/disks", silent).await;
    assert_eq!(seen[0]["library"], "Films");
    // A scan now waits, and has used up no try.
    api.request(Method::POST, &scans, Some(&body), 202).await;
    let began = Instant::now();
    loop {
        let waits: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM river_job WHERE kind='library_scan'
                 AND state='scheduled' AND attempt=0 AND errors IS NULL)",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        if waits {
            break;
        }
        assert!(
            began.elapsed() < Duration::from_secs(20),
            "{}",
            running.log()
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    // Pages go on, and playing says at once what is wrong.
    let began = Instant::now();
    let (status, answer) = play(&api).await;
    let answer = String::from_utf8_lossy(&answer).into_owned();
    assert!(answer.contains("disks_do_not_answer"), "{status} {answer}");
    assert!(began.elapsed() < Duration::from_secs(3));

    // The server ends in time while a read hangs.
    let began = Instant::now();
    running.stop().await;
    assert!(began.elapsed() < Duration::from_secs(15), "a slow end");

    // The disks are back: the next server sees that by itself.
    std::fs::remove_file(&file).unwrap();
    film(&file).await;
    let running = service.start("serve").await;
    let api = Api::login(&service, &running, &owner).await;
    assert!(silent(&api.get("/v1/admin/disks").await));
    play(&api).await;
    until(&api, "/v1/admin/disks", |answer| {
        answer[0]["until"].is_string()
    })
    .await;
    running.stop().await;
}
