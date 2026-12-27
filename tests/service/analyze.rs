//! Analysis of the songs that are about to play.
use std::fs;
use std::path::Path;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::play_tracks::ffmpeg;
use super::support::{Api, Postgres, Service, eventually};

async fn tone(root: &Path, title: &str, frequency: u32) {
    let folder = root.join("Alpha/2024 - Demo");
    fs::create_dir_all(&folder).unwrap();
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency={frequency}:sample_rate=16000"),
            "-t",
            "8",
            "-map_metadata",
            "-1",
            "-ar",
            "16000",
            "-ac",
            "1",
            "-y",
        ],
        &folder.join(format!("{title}.flac")),
    )
    .await;
}

async fn song(db: &PgPool, title: &str) -> Uuid {
    sqlx::query_scalar(
        "SELECT id FROM entities WHERE kind='track' AND title LIKE '%' || $1 ORDER BY id LIMIT 1",
    )
    .bind(title)
    .fetch_one(db)
    .await
    .unwrap()
}

/// Jobs of one analysis queue that did not finish.
async fn waiting(db: &PgPool, queue: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM river_job WHERE kind='sonic_analysis' AND queue=$1
           AND state IN ('available','scheduled','running','retryable','pending')",
    )
    .bind(queue)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn ask(api: &Api<'_>, songs: &[Uuid]) -> Vec<Value> {
    let items: Vec<_> = songs.iter().map(|id| json!({"id":id})).collect();
    let mut answer = api
        .request(
            Method::POST,
            "/v1/songs/analyze",
            Some(&json!({"items":items})),
            200,
        )
        .await;
    answer["songs"].take().as_array().unwrap().clone()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, and FFmpeg"]
async fn songs_that_are_about_to_play_are_analyzed() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    let music = folder.path().join("Music");
    let other = folder.path().join("Other");
    tone(&music, "01 - First", 440).await;
    tone(&music, "02 - Second", 550).await;
    tone(&other, "01 - Hidden", 660).await;
    let owner = service.create_account("owner", true).await;
    let running = service.start("serve").await;
    let admin = Api::login(&service, &running, &owner).await;
    // The background queue waits, so does the one for models, which would
    // download them, and the one that measures loudness after a scan.
    let worker = service.start("worker").await;
    for queue in ["sonic", "sonic_now", "audio_preparation"] {
        eventually("analysis queue registration", async || {
            admin
                .get("/v1/admin/queues")
                .await
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["name"] == queue && row["registered"] == true)
                .then_some(())
        })
        .await;
        admin
            .request(
                Method::PUT,
                &format!("/v1/admin/queues/{queue}"),
                Some(&json!({"paused":true})),
                204,
            )
            .await;
    }
    for (name, root) in [("music", &music), ("other", &other)] {
        service
            .cli(&["library", "add", name, "music", root.to_str().unwrap()])
            .await;
        service.cli(&["library", "scan", name]).await;
    }
    eventually("the scanned files are read", async || {
        let unread: i64 =
            sqlx::query_scalar("SELECT count(*) FROM library_files WHERE probed_at IS NULL")
                .fetch_one(&db)
                .await
                .unwrap();
        (unread == 0).then_some(())
    })
    .await;
    let user = service.account("viewer", "music").await;
    let outsider = service.account("outsider", "other").await;
    let viewer = Api::login(&service, &running, &user).await;
    let outsider = Api::login(&service, &running, &outsider).await;
    let first = song(&db, "First").await;
    let second = song(&db, "Second").await;
    let hidden = song(&db, "Hidden").await;
    worker.stop().await;
    service.json(&["sonic", "queue", "music"]).await;
    let background = waiting(&db, "sonic").await;
    assert!(background > 0);

    // Songs kept ahead are described at once, and nothing is measured for them.
    let kept = viewer
        .request(
            Method::POST,
            "/v1/play/audio/prepare",
            Some(&json!({
                "items": [{"item_id":first}, {"item_id":second}],
                "profile": {"preset":"native","max_channels":32,"max_opus_channels":2,
                    "hls":false,"exclusive":true}
            })),
            200,
        )
        .await;
    let kept = kept["items"].as_array().unwrap();
    assert!(
        kept.iter()
            .all(|song| song["status"] == "ready" && song["loudness"]["gain_db"].is_null()),
        "{kept:?}"
    );
    assert_eq!(waiting(&db, "sonic_levels").await, 0);
    assert_eq!(waiting(&db, "sonic_now").await, 0);

    // A song that the account may not play is as if it did not exist.
    assert!(ask(&outsider, &[first]).await.is_empty());
    assert_eq!(waiting(&db, "sonic_levels").await, 0);

    // Neither does a file of a song that the account may not see.
    let file: Uuid = sqlx::query_scalar("SELECT file_id FROM entity_files WHERE entity_id=$1")
        .bind(hidden)
        .fetch_one(&db)
        .await
        .unwrap();
    let borrowed = viewer
        .request(
            Method::POST,
            "/v1/songs/analyze",
            Some(&json!({"items":[{"id":first,"file_id":file}]})),
            200,
        )
        .await;
    assert_eq!(borrowed["songs"], json!([]));
    assert_eq!(waiting(&db, "sonic_levels").await, 0);
    assert_eq!(waiting(&db, "sonic_now").await, 0);

    let songs = ask(&viewer, &[first, hidden]).await;
    assert_eq!(songs.len(), 1, "{songs:?}");
    assert_eq!(songs[0]["id"], json!(first));
    assert_eq!(songs[0]["pending"], true);
    assert!(songs[0]["loudness"]["gain_db"].is_null());
    // Asked again, nothing is queued twice.
    ask(&viewer, &[first]).await;
    let steps: Vec<String> = sqlx::query_scalar(
        "SELECT (args#>>'{target,scope}') || ' ' || priority FROM river_job
         WHERE queue='sonic_levels' ORDER BY priority",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(steps, ["loudness 2", "levels 4"]);
    // The models follow the levels, so that they need not measure them again.
    assert_eq!(waiting(&db, "sonic_now").await, 0);

    let worker = service.start("worker").await;
    let measured = eventually("loudness of an asked song", async || {
        let songs = ask(&viewer, &[first]).await;
        (songs[0]["pending"] == false).then(|| songs[0].clone())
    })
    .await;
    assert!(!measured["loudness"]["gain_db"].is_null(), "{measured}");
    assert!(!measured["audible"]["start_ms"].is_null(), "{measured}");
    // The same decode gives the edges.
    let edges = &measured["edges"];
    let points = edges["opening"].as_array().unwrap();
    assert!(
        points
            .iter()
            .skip(5)
            .all(|n| (90..105).contains(&n.as_i64().unwrap())),
        "{edges}"
    );
    assert_eq!(edges["fade_out_start_ms"], Value::Null);
    assert_eq!(edges["sound_end_ms"], edges["length_ms"]);
    let complete: bool = sqlx::query_scalar(
        "SELECT p.analyzed_ms IS NOT NULL AND p.loudness_lufs IS NOT NULL
             AND p.tempo_bpm IS DISTINCT FROM 0 AND p.waveform_summary IS NOT NULL
         FROM sonic_analysis p JOIN entity_files l ON l.file_id=p.file_id WHERE l.entity_id=$1",
    )
    .bind(first)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(complete);
    // The tone of FFmpeg has an eighth of the full level.
    let (loudness, peak): (f32, f32) = sqlx::query_as(
        "SELECT p.loudness_lufs,p.true_peak_dbtp FROM sonic_analysis p
         JOIN entity_files l ON l.file_id=p.file_id WHERE l.entity_id=$1",
    )
    .bind(first)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!((-24.0..-18.0).contains(&loudness), "{loudness}");
    assert!((peak + 18.06).abs() < 0.2, "{peak}");
    eventually("the models follow the levels", async || {
        (waiting(&db, "sonic_now").await == 1).then_some(())
    })
    .await;
    assert_eq!(waiting(&db, "sonic").await, background);

    // Storage that went away fails nothing.
    let away = folder.path().join("Away");
    fs::rename(&music, &away).unwrap();
    assert_eq!(ask(&viewer, &[second]).await[0]["pending"], true);
    eventually("a song whose storage is away waits", async || {
        let state: Option<String> = sqlx::query_scalar(
            "SELECT j.state::text FROM river_job j JOIN entity_files l
               ON j.args#>>'{target,file_id}'=l.file_id::text
             WHERE l.entity_id=$1 AND j.queue='sonic_levels' AND j.attempted_at IS NOT NULL
               AND j.state<>'running'",
        )
        .bind(second)
        .fetch_optional(&db)
        .await
        .unwrap();
        state.map(|state| assert!(state == "scheduled" || state == "available", "{state}"))
    })
    .await;
    fs::rename(&away, &music).unwrap();

    worker.stop().await;
    running.stop().await;
}
