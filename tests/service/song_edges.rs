//! How a song begins and ends: the pass that reads two minutes of a file finds
//! the same as the analysis that reads it all.
use std::{collections::BTreeMap, fs};

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::play_tracks::ffmpeg;
use super::support::{Api, Postgres, Service, eventually};

const KINDS: [&str; 3] = ["flac", "m4a", "mp3"];

async fn stored(db: &PgPool) -> BTreeMap<String, Value> {
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT f.container,json_build_object('length',e.length_ms,'start',e.sound_start_ms,
             'end',e.sound_end_ms,'in',e.fade_in_end_ms,'out',e.fade_out_start_ms,
             'ending_start',e.ending_start_ms,'opening',encode(e.opening,'hex'),
             'ending',encode(e.ending,'hex'))
         FROM song_edges e JOIN library_files f ON f.id=e.file_id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    rows.into_iter().collect()
}

fn curve(row: &Value, name: &str) -> Vec<i32> {
    let hex = row[name].as_str().unwrap();
    (0..hex.len() / 2)
        .map(|i| i32::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
        .collect()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, and FFmpeg"]
async fn two_minutes_of_a_song_show_its_ends() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let album = folder.path().join("Alpha/2024 - Demo");
    fs::create_dir_all(&album).unwrap();
    for (n, kind) in KINDS.iter().enumerate() {
        // Three seconds of silence, 170 of music that fades from 160 on, and
        // then two more of silence.
        let sound = "sine=frequency=440:sample_rate=44100:duration=170,volume=2,\
                     afade=t=out:st=160:d=10:curve=exp,adelay=3000,apad=pad_dur=2";
        ffmpeg(
            &["-f", "lavfi", "-i", sound, "-t", "175", "-ac", "2", "-y"],
            &album.join(format!("0{} Song {kind}.{kind}", n + 1)),
        )
        .await;
    }
    let owner = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    // The queues with models would download them.
    let worker = service.start("worker").await;
    for queue in ["sonic", "sonic_now"] {
        eventually("analysis queue registration", async || {
            let rows = api.get("/v1/admin/queues").await;
            let mut rows = rows.as_array().unwrap().iter();
            rows.any(|row| row["name"] == queue && row["registered"] == true)
                .then_some(())
        })
        .await;
        let path = format!("/v1/admin/queues/{queue}");
        api.request(Method::PUT, &path, Some(&json!({"paused": true})), 204)
            .await;
    }
    worker.stop().await;
    let root = folder.path().to_str().unwrap();
    service
        .json(&["library", "add", "music", "music", root])
        .await;
    service.cli(&["library", "scan", "music"]).await;
    service.cli(&["user", "grant", "owner", "music"]).await;
    let songs: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM entities WHERE kind='track'")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(songs.len(), KINDS.len());
    let items: Vec<_> = songs.iter().map(|id| json!({"id": id})).collect();
    let wish = json!({"items": items});
    let ask = || api.request(Method::POST, "/v1/songs/analyze", Some(&wish), 200);
    let answer = ask().await;
    assert!(answer["songs"][0]["edges"].is_null());
    let worker = service.start("worker").await;
    let whole = eventually("the loudness of all songs", async || {
        let rows = stored(&db).await;
        (rows.len() == KINDS.len()).then_some(rows)
    })
    .await;

    // What was analyzed before has no edges. The analysis has nothing to do.
    let forget = async || {
        for wish in [
            "DELETE FROM river_job WHERE queue='sonic'",
            "DELETE FROM song_edges",
        ] {
            sqlx::query(wish).execute(&db).await.unwrap();
        }
    };
    forget().await;
    service.cli(&["cron", "run", "song_edges"]).await;
    let light = eventually("the light pass", async || {
        let rows = stored(&db).await;
        (rows.len() == KINDS.len()).then_some(rows)
    })
    .await;
    for (kind, whole) in &whole {
        let light = &light[kind];
        for name in ["length", "start", "end", "out", "ending_start"] {
            let (a, b) = (whole[name].as_i64().unwrap(), light[name].as_i64().unwrap());
            assert!((a - b).abs() <= 100, "{kind} {name}: {a} {b}");
        }
        assert_eq!(whole["in"], light["in"]);
        assert_eq!(whole["opening"], light["opening"], "{kind}");
        let (a, b) = (curve(whole, "ending"), curve(light, "ending"));
        assert_eq!((a.len(), b.len()), (600, 600));
        // The place is the same tenth of a second, and the level within an LU.
        assert_eq!(whole["ending_start"], light["ending_start"], "{kind}");
        let apart = a
            .iter()
            .zip(&b)
            .filter(|(a, b)| (**a - **b).abs() > 2)
            .count();
        assert!(apart <= 2, "{kind}: {apart} {a:?} {b:?}");
        let near = |name: &str, wanted: i64| {
            let at = whole[name].as_i64().unwrap();
            assert!((at - wanted).abs() < 1500, "{kind} {name}: {at}");
        };
        near("start", 3000);
        near("out", 163_500);
        near("length", 175_000);
    }

    // A song that is about to play does not wait for the pass.
    forget().await;
    ask().await;
    let answer = eventually("songs that are about to play", async || {
        let answer = ask().await;
        let songs = answer["songs"].as_array().unwrap();
        songs
            .iter()
            .all(|song| !song["edges"].is_null())
            .then(|| answer.clone())
    })
    .await;
    let edges = &answer["songs"][0]["edges"];
    assert_eq!(edges["opening"].as_array().unwrap().len(), 600);
    assert_eq!(edges["opening"][0], 0);
    worker.stop().await;
    server.stop().await;
}
