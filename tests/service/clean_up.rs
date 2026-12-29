//! The clean-up as an administrator starts it, and what comes back after it.
use std::{fs, path::Path, time::Duration};

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    play_tracks::ffmpeg,
    support::{Api, Postgres, Service},
};

async fn song(folder: &Path, file: &str, title: &str, track: &str) {
    fs::create_dir_all(folder).unwrap();
    let [title, track] = [format!("title={title}"), format!("track={track}")];
    let args = [
        "-f",
        "lavfi",
        "-i",
        "sine",
        "-t",
        "1",
        "-metadata",
        "artist=Day Band",
        "-metadata",
        "album=Second",
        "-metadata",
        &title,
        "-metadata",
        &track,
    ];
    ffmpeg(&args, &folder.join(file)).await;
}

/// Every song with the number of its files that are there.
async fn songs(db: &PgPool) -> Vec<(String, bool, i64)> {
    sqlx::query_as(
        "SELECT t.title,t.available,(SELECT count(*) FROM entity_files m JOIN library_files f
             ON f.id=m.file_id AND f.status<>'missing' WHERE m.entity_id=t.id)
         FROM entities t WHERE t.kind='track' ORDER BY t.title,t.id",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

/// Start a part and wait until it ran.
pub async fn clean(api: &Api<'_>, part: &str) -> Value {
    let page = "/v1/admin/clean-up";
    api.request(Method::POST, page, Some(&json!({"part":part})), 202)
        .await;
    for _ in 0..200 {
        let shown = api.get(page).await;
        let idle = shown["running"] == false
            && shown["parts"]
                .as_array()
                .unwrap()
                .iter()
                .all(|part| part["running"] == false);
        if idle {
            return shown;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{part} did not end");
}

pub fn part<'a>(shown: &'a Value, id: &str) -> &'a Value {
    let parts = shown["parts"].as_array().unwrap();
    parts.iter().find(|part| part["id"] == id).unwrap()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn songs_that_come_back_under_other_names_have_their_plays() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url.clone());
    let workers = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let album = root.path().canonicalize().unwrap().join("Day Band/Second");
    song(&album, "01 - Dawn.flac", "Dawn", "1").await;
    song(&album, "02 - Noon.flac", "Noon", "2").await;
    song(&album, "03 - Dusk.flac", "Dusk", "3").await;
    let folder = root.path().canonicalize().unwrap();
    let path = folder.to_str().unwrap();
    service
        .cli(&["library", "add", "music", "music", path])
        .await;
    service.cli(&["library", "scan", "music"]).await;
    let credentials = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let worker = workers.start("worker").await;
    let api = Api::login(&service, &server, &credentials).await;
    let dawn: Uuid = sqlx::query_scalar("SELECT id FROM entities WHERE title='Dawn'")
        .fetch_one(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO account_items(finished,continue_hidden,updated_at,shelf_changed_at,position_unknown,of_song,
             account_id,entity_id,position,position_unit,play_count)
         SELECT false,false,now(),now(),false,false,id,$1,500,'ms',7 FROM accounts WHERE username='owner'",
    )
    .bind(dawn)
    .execute(&db)
    .await
    .unwrap();

    // Two songs go. They are hidden at once and nothing is asked.
    fs::remove_file(album.join("01 - Dawn.flac")).unwrap();
    fs::remove_file(album.join("02 - Noon.flac")).unwrap();
    service.cli(&["library", "scan", "music"]).await;
    assert_eq!(api.get("/v1/admin/clean-up/questions").await, json!([]));
    let name = |title: &str| title.to_owned();
    assert_eq!(
        songs(&db).await,
        [
            (name("Dawn"), false, 0),
            (name("Dusk"), true, 1),
            (name("Noon"), false, 0)
        ]
    );

    // At night they are too young to go. Data is counted before it can be deleted.
    let page = "/v1/admin/clean-up";
    let refused = api
        .request(
            Method::POST,
            page,
            Some(&json!({"part":"unused_data"})),
            409,
        )
        .await;
    assert_eq!(refused["code"], "not_counted");
    let shown = clean(&api, "all").await;
    assert_eq!(shown["missing_days"], 30);
    assert!(shown["last_run_at"].is_string() && shown["next_run_at"].is_string());
    let missing = part(&shown, "missing_files");
    assert_eq!(
        (&missing["files"], &missing["titles"]),
        (&json!(2), &json!(2))
    );
    assert_eq!(missing["last_result"]["files"], 0);
    assert!(part(&shown, "unused_data")["bytes"].is_i64());
    let database = part(&shown, "optimize_database");
    assert!(database["size_before"].is_i64() && database["size_after"].is_i64());
    assert_eq!(part(&shown, "trash")["files"], 0);

    // The button takes them. The song that was played keeps its place, hidden.
    let shown = clean(&api, "missing_files").await;
    let missing = part(&shown, "missing_files");
    assert_eq!(missing["last_result"]["files"], 2);
    assert_eq!(missing["last_result"]["titles"], 1);
    assert_eq!(
        (&missing["files"], &missing["titles"]),
        (&json!(0), &json!(0))
    );
    assert_eq!(
        songs(&db).await,
        [(name("Dawn"), false, 0), (name("Dusk"), true, 1)]
    );

    // The same songs from somewhere else, in another folder and format.
    let other = folder.join("Downloads/Day Band");
    song(&other, "a-dawn.mp3", "Dawn", "1").await;
    song(&other, "b-noon.mp3", "Noon", "2").await;
    service.cli(&["library", "scan", "music"]).await;
    let found = songs(&db).await;
    let dawns: Vec<_> = found.iter().filter(|song| song.0 == "Dawn").collect();
    assert_eq!(dawns, [&(name("Dawn"), true, 1)], "{found:?}");
    let plays: (Uuid, i32) = sqlx::query_as(
        "SELECT p.entity_id,p.play_count FROM account_items p JOIN entities e ON p.position_unit IS NOT NULL AND e.id=p.entity_id
         WHERE e.title='Dawn' AND e.available",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(plays, (dawn, 7));

    // A server that stops does not lose a part: it runs again after the start.
    let mut held = db.begin().await.unwrap();
    sqlx::query("LOCK TABLE libraries IN SHARE MODE")
        .execute(&mut *held)
        .await
        .unwrap();
    let start = json!({"part":"optimize_database"});
    api.request(Method::POST, page, Some(&start), 202).await;
    let runs =
        "SELECT count(*) FROM task_runs WHERE record_type='task' AND task='vacuum' AND manual AND finished_at IS NULL
                AND (started_at IS NULL)=$1";
    let waits = async |waiting: bool| {
        for _ in 0..200 {
            let found: i64 = sqlx::query_scalar(runs)
                .bind(waiting)
                .fetch_one(&db)
                .await
                .unwrap();
            if found == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the run is not where it should be");
    };
    waits(false).await;
    worker.stop().await;
    waits(true).await;
    held.rollback().await.unwrap();
    let worker = workers.start("worker").await;
    for _ in 0..200 {
        let done = api.get(page).await;
        if part(&done, "optimize_database")["running"] == false {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let ended: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT outcome FROM task_runs WHERE record_type='task' AND task='vacuum' AND manual",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(ended, [Some("completed".to_owned())]);

    let days = json!({"missing_days":0});
    api.request(Method::PATCH, page, Some(&days), 204).await;
    assert_eq!(api.get(page).await["missing_days"], 0);
    let wrong = json!({"missing_days":-1});
    api.request(Method::PATCH, page, Some(&wrong), 400).await;
    worker.stop().await;
    server.stop().await;
}
