use std::{fs, path::Path, process::Stdio, time::Duration};

use serde_json::{Value, json};
use tokio::{process::Command, time::timeout};
use uuid::Uuid;

use super::support::{Postgres, Service};

async fn video(path: &Path, size: &str) {
    let status = timeout(
        Duration::from_secs(30),
        Command::new("ffmpeg")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("color=black:s={size}:r=2:d=8"))
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(path)
            .status(),
    )
    .await
    .unwrap()
    .expect("run FFmpeg");
    assert!(status.success());
}

/// Two versions of a film can differ in timing, so an app gets the times of the
/// version that it plays.
#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, and FFmpeg"]
async fn app_skip_times_are_those_of_the_version_that_plays() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let film = folder.path().join("Clip (2000)");
    fs::create_dir(&film).unwrap();
    for name in ["first", "second"] {
        video(
            &film.join(format!("Clip (2000) {{edition-{name}}}.mp4")),
            "320x240",
        )
        .await;
    }
    let root = folder.path().to_str().unwrap();
    service
        .cli(&["library", "add", "films", "movies", root])
        .await;
    service.cli(&["library", "scan", "films"]).await;
    let files: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT m.entity_id,f.id,f.path FROM entity_files m JOIN library_files f ON f.id=m.file_id
         ORDER BY f.id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(files.len(), 2, "{files:?}");
    let (movie, lower, _) = files[0].clone();
    let (other, higher, path) = files[1].clone();
    assert_eq!(movie, other, "both are versions of one film");
    // The file with the higher ID becomes the larger one, which apps play.
    video(&folder.path().join(&path), "1280x720").await;
    service.cli(&["library", "scan", "films"]).await;
    for (file, start) in [(lower, 1_000_i64), (higher, 3_000)] {
        sqlx::query(
            "INSERT INTO segments(owner,id,ordinal,source,file_id,kind,title,start_ms,end_ms,detection_signature)
             VALUES('file',uuidv7(),0,'local',$1,'intro','Intro',$2,$2+1000,'test')",
        )
        .bind(file)
        .bind(start)
        .execute(&db)
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO config(key,value) VALUES ('jellyfin_api','true')")
        .execute(&db)
        .await
        .unwrap();
    let account = service.account("viewer", "films").await;
    let server = service.start("serve").await;
    let http = reqwest::Client::new();
    let signed_in: Value = http
        .post(server.url("/users/authenticatebyname"))
        .header(
            "X-Emby-Authorization",
            r#"MediaBrowser Client="test", Device="test", DeviceId="test", Version="1""#,
        )
        .body(json!({"Username":account["username"],"Pw":account["password"]}).to_string())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let segments: Value = http
        .get(server.url(&format!("/mediasegments/{}", movie.simple())))
        .header(
            "X-Emby-Token",
            signed_in["AccessToken"].as_str().expect("token"),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let starts: Vec<i64> = segments["Items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["StartTicks"].as_i64().expect("start"))
        .collect();
    assert_eq!(starts, [30_000_000], "{segments}");
}
