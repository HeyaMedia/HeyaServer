//! How a song begins and ends: the pass that reads two minutes of a file finds
//! the same as the analysis that reads it all.
use std::{collections::BTreeMap, fs, time::Duration};

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::play_tracks::ffmpeg;
use super::support::{Api, Postgres, Service, eventually, eventually_within};

/// Three songs of three minutes take a slow machine more than one minute.
const DECODED: Duration = Duration::from_secs(180);
const KINDS: [&str; 3] = ["flac", "m4a", "mp3"];

async fn stored(db: &PgPool) -> BTreeMap<String, Value> {
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT f.container,json_build_object('length',e.length_ms,'start',e.sound_start_ms,
             'end',e.sound_end_ms,'in',e.fade_in_end_ms,'out',e.fade_out_start_ms,
             'ending_start',e.ending_start_ms,'opening',encode(e.opening,'hex'),
             'ending',encode(e.ending,'hex'))
         FROM file_mix e JOIN library_files f ON e.length_ms IS NOT NULL AND f.id=e.file_id",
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

/// Pause the queues with models: they would download them.
async fn without_analysis(service: &Service, api: &Api<'_>) {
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
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, and FFmpeg"]
async fn two_minutes_of_a_song_show_its_ends() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_TEST_FAST_PASSES", "1");
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    // Nothing finds beats here, and the ends of songs are measured all the same.
    service.setting("HEYA_OFFLINE", "true");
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
    without_analysis(&service, &api).await;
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
    let whole = eventually_within(
        DECODED,
        Duration::from_millis(250),
        "the loudness of all songs",
        async || {
            let rows = stored(&db).await;
            (rows.len() == KINDS.len()).then_some(rows)
        },
    )
    .await;

    // What was analyzed before has no edges. The analysis has nothing to do.
    let forget = async || {
        for wish in [
            "DELETE FROM river_job WHERE queue='sonic'",
            "DELETE FROM file_mix WHERE NOT has_beats",
            "UPDATE file_mix SET length_ms=NULL,sound_start_ms=NULL,sound_end_ms=NULL,
                fade_in_end_ms=NULL,fade_out_start_ms=NULL,opening=NULL,ending=NULL,
                ending_start_ms=NULL WHERE has_beats AND length_ms IS NOT NULL",
            "DELETE FROM file_steps WHERE step='edges'",
        ] {
            sqlx::query(wish).execute(&db).await.unwrap();
        }
    };
    forget().await;
    // Who pauses the analysis wants no songs read, and sees that on its page.
    let beats = async || api.get("/v1/admin/music-analysis").await["beats"].clone();
    let page = beats().await;
    assert_eq!((&page["tracks"], &page["measured"]), (&json!(3), &json!(0)));
    // Without the model there is nothing to wait for.
    assert_eq!(
        (&page["state"], &page["per_hour"]),
        (&json!("off"), &json!(null))
    );
    let path = "/v1/admin/queues/sonic";
    api.request(Method::PUT, path, Some(&json!({"paused": false})), 204)
        .await;
    let light = eventually_within(
        DECODED,
        Duration::from_millis(250),
        "the light pass",
        async || {
            let rows = stored(&db).await;
            (rows.len() == KINDS.len()).then_some(rows)
        },
    )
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

/// Drums in one channel, 124 beats a minute from a quarter of a second on, as
/// samples of 16 bits.
fn drums(seconds: usize) -> Vec<u8> {
    const HZ: usize = 44_100;
    let mut sound = vec![0.0_f32; HZ * seconds];
    let mut noise = 1_u32;
    for n in 0.. {
        let from = ((0.25 + n as f64 * 60.0 / 124.0) * HZ as f64) as usize;
        if from + 6000 > sound.len() {
            break;
        }
        for (i, sample) in sound[from..from + 6000].iter_mut().enumerate() {
            let t = i as f32 / HZ as f32;
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let hiss = noise as f32 / u32::MAX as f32 - 0.5;
            let turn = std::f32::consts::TAU * (50.0 * t + 6.0 * (1.0 - (-t * 40.0).exp()));
            let snare = f32::from(n % 2 == 1) * (-t * 25.0).exp();
            let crash = f32::from(n % 4 == 0) * (-t * 8.0).exp() * 0.4;
            *sample = turn.sin() * (-t * 18.0).exp() * 0.4 + hiss * (snare * 0.4 + crash);
        }
    }
    let whole = |sample: &f32| ((sample * 32_000.0) as i16).to_le_bytes();
    sound.iter().flat_map(whole).collect()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg, and the models"]
async fn real_beats_of_a_song() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    if let Some(cache) = std::env::var_os("HEYA_TEST_MODELS_SOURCE") {
        let folder = data.path().join("models/sonic/v1/beat-this");
        fs::create_dir_all(&folder).unwrap();
        for name in ["beats.onnx", "mel.onnx"] {
            let source = std::path::Path::new(&cache).join("sonic/v1/beat-this");
            fs::copy(source.join(name), folder.join(name)).unwrap();
        }
    }
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    without_analysis(&service, &api).await;
    let folder = tempfile::tempdir().unwrap();
    let album = folder.path().join("Alpha/2024 - Demo");
    fs::create_dir_all(&album).unwrap();
    let raw = data.path().join("drums.raw");
    fs::write(&raw, drums(170)).unwrap();
    for (n, kind) in KINDS.iter().enumerate() {
        let raw = raw.to_str().unwrap();
        ffmpeg(
            &[
                "-f", "s16le", "-ar", "44100", "-ac", "1", "-i", raw, "-ac", "2", "-y",
            ],
            &album.join(format!("0{} Song {kind}.{kind}", n + 1)),
        )
        .await;
    }
    let root = folder.path().to_str().unwrap();
    service
        .json(&["library", "add", "music", "music", root])
        .await;
    service.cli(&["library", "scan", "music"]).await;
    let worker = service.start("worker").await;
    eventually("the files are read", async || {
        let left: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM library_files
             WHERE duration_ms IS NULL OR inspection_pending OR rescan_needed",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        (left == 0).then_some(())
    })
    .await;
    // As if the analysis had been here before the beats were measured.
    for wish in [
        "DELETE FROM river_job WHERE queue IN ('sonic','sonic_now')",
        "INSERT INTO sonic_analysis(file_id,loudness_blocks) SELECT id,'{}' FROM library_files",
        "INSERT INTO file_steps(file_id,step,version,stamp,state)
         SELECT id,'loudness','1',content_stamp,'done' FROM library_files",
    ] {
        sqlx::query(wish).execute(&db).await.unwrap();
    }
    // The pause of the analysis would hold the search for beats as well.
    let path = "/v1/admin/queues/sonic";
    api.request(Method::PUT, path, Some(&json!({"paused": false})), 204)
        .await;
    let rows: Vec<(String, f32, f64, f64, i32, i32, i32)> = eventually_within(
        DECODED,
        Duration::from_millis(250),
        "the beats of all songs",
        async || {
            let rows = sqlx::query_as(
                "SELECT f.container,b.tempo_bpm,b.start_bar_ms,b.end_bar_ms,b.start_from_ms,
                        b.end_to_ms,octet_length(b.end_low)
                 FROM file_mix b JOIN library_files f ON b.has_beats AND f.id=b.file_id",
            )
            .fetch_all(&db)
            .await
            .unwrap();
            (rows.len() == KINDS.len()).then_some(rows)
        },
    )
    .await;
    let bar = 4.0 * 60_000.0 / 124.0;
    for row in &rows {
        assert!((row.1 - 124.0).abs() < 0.05, "{rows:?}");
        for place in [row.2, row.3] {
            // On the same bars, however the song was read.
            let off = (place - 250.0 + bar / 2.0).rem_euclid(bar) - bar / 2.0;
            assert!(off.abs() < 8.0, "{off} {rows:?}");
        }
        assert!(row.4 < 1000 && row.5 > 168_000 && row.6 > 30, "{rows:?}");
    }
    let page = api.get("/v1/admin/music-analysis").await["beats"].clone();
    for name in ["tracks", "measured", "steady"] {
        assert_eq!(page[name], 3, "{page}");
    }
    assert_eq!(page["state"], "done");
    assert!(page["per_hour"].as_i64().unwrap() >= 3, "{page}");
    // The same in the list of steps, and the songs behind a number.
    let steps = api.get("/v1/admin/music-analysis").await["steps"].clone();
    let steps = steps.as_array().unwrap();
    let step = |name: &str| steps.iter().find(|step| step["name"] == name).unwrap();
    for name in ["edges", "beats"] {
        let found = step(name);
        assert_eq!((&found["done"], &found["missing"]), (&json!(3), &json!(0)));
        assert_eq!(found["unknown"], 0, "{found}");
    }
    assert_eq!(step("clap")["missing"], 3);
    assert!(step("acoustid")["missing"].is_null());
    let songs = "/v1/admin/music-analysis/steps";
    let done = api
        .get(&format!("{songs}/beats/songs?state=done&limit=2"))
        .await;
    assert_eq!(done["songs"].as_array().unwrap().len(), 2, "{done}");
    assert_eq!(done["more"], true);
    assert_eq!(done["songs"][0]["artist"], "Alpha");
    assert_eq!(done["songs"][0]["version"], "1");
    let missing = api.get(&format!("{songs}/clap/songs?state=missing")).await;
    assert_eq!(missing["songs"].as_array().unwrap().len(), 3);
    assert!(missing["songs"][0]["version"].is_null());
    for state in ["nothing", "old", "unfit", "failed", "waiting"] {
        let none = api.get(&format!("{songs}/beats/songs?state={state}")).await;
        assert_eq!(none, json!({"songs": [], "more": false}));
    }
    let wrong = format!("{songs}/colour/songs?state=done");
    api.request(Method::GET, &wrong, None, 404).await;
    worker.stop().await;
    server.stop().await;
}
