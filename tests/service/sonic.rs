use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::play_tracks::ffmpeg;
use super::support::{Api, Postgres, Service, eventually, eventually_within};

const SINE: &str = "sine=frequency=440:sample_rate=16000";

async fn audio(root: &Path, artist: &str, title: &str, signal: &str) -> PathBuf {
    let folder = root.join(artist).join("2024 - Demo");
    fs::create_dir_all(&folder).unwrap();
    let file = folder.join(format!("01 - {title}.flac"));
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            signal,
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
        &file,
    )
    .await;
    file
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

struct Check<'a> {
    service: &'a Service,
    db: &'a PgPool,
    admin: Api<'a>,
    viewer: Api<'a>,
    outsider: Api<'a>,
    library: Uuid,
    track: Uuid,
    album: Uuid,
    artist: Uuid,
}

impl Check<'_> {
    async fn coverage(&self) -> Value {
        let coverage = self.admin.get("/v1/admin/sonic").await;
        rows(&coverage)
            .iter()
            .find(|row| row["library_id"] == json!(self.library))
            .unwrap()
            .clone()
    }

    async fn queue(&self, options: Value) -> Value {
        let endpoint = format!("/v1/admin/libraries/{}/sonic", self.library);
        self.admin
            .request(Method::POST, &endpoint, Some(&options), 202)
            .await["queued"]
            .take()
    }

    async fn cli_queue(&self, library: &str) -> Value {
        self.service.json(&["sonic", "queue", library]).await["queued"].take()
    }

    fn item(&self) -> String {
        format!("/v1/items/{}", self.track)
    }
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, and FFmpeg"]
async fn sonic_queue_capacity_and_recovery() {
    run(false).await;
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and ONNX model downloads or cache"]
async fn real_sonic_models() {
    run(true).await;
}

async fn run(real: bool) {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    if real {
        let models = data.path().join("models");
        fs::create_dir(&models).unwrap();
        if let Some(cache) = std::env::var_os("HEYA_TEST_MODELS_SOURCE")
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
        {
            for entry in fs::read_dir(cache).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_file()
                    && path.extension().is_some_and(|ext| ext == "onnx")
                {
                    fs::copy(path, models.join(entry.file_name())).unwrap();
                }
            }
        }
        service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
        service
            .cli_timeout(&["sonic", "models"], true, Duration::from_secs(300))
            .await;
        trailing_audio(&service, folder.path()).await;
    }
    let music = folder.path().join("Music");
    let other = folder.path().join("Other");
    let first = audio(&music, "Alpha", "Tone", SINE).await;
    audio(&music, "Beta", "Copy", SINE).await;
    audio(&music, "Gamma", "Noise", "anoisesrc=color=pink:seed=1").await;
    audio(&music, "Delta", "Silence", "anullsrc").await;
    audio(&other, "Hidden", "Secret", SINE).await;
    for (name, root) in [("music", &music), ("other", &other)] {
        service
            .cli(&["library", "add", name, "music", root.to_str().unwrap()])
            .await;
        service.cli(&["library", "scan", name]).await;
    }
    let status = service.json(&["sonic", "status"]).await;
    assert_eq!(
        rows(&status)
            .iter()
            .map(|row| row["eligible"].as_i64().unwrap())
            .sum::<i64>(),
        5
    );
    let owner = service.create_account("owner", true).await;
    let user = service.account("viewer", "music").await;
    let outsider = service.account("outsider", "other").await;
    let running = service.start("serve").await;
    let library = sqlx::query_scalar("SELECT id FROM libraries WHERE name='music'")
        .fetch_one(&db)
        .await
        .unwrap();
    let (track,album,artist) = sqlx::query_as("SELECT t.id,a.id,a.primary_artist_id FROM entities t JOIN music_albums a ON a.id=t.parent_id WHERE t.title='Tone' AND t.kind='track'").fetch_one(&db).await.unwrap();
    let check = Check {
        service: &service,
        db: &db,
        admin: Api::login(&service, &running, &owner).await,
        viewer: Api::login(&service, &running, &user).await,
        outsider: Api::login(&service, &running, &outsider).await,
        library,
        track,
        album,
        artist,
    };
    if !real {
        let worker = service.start("worker").await;
        eventually("sonic queue registration", async || {
            rows(&check.admin.get("/v1/admin/queues").await)
                .iter()
                .any(|row| row["name"] == "sonic" && row["registered"] == true)
                .then_some(())
        })
        .await;
        check
            .admin
            .request(
                Method::PUT,
                "/v1/admin/queues/sonic",
                Some(&json!({"paused":true})),
                204,
            )
            .await;
        worker.stop().await;
    }
    let coverage = check.coverage().await;
    assert_eq!(coverage["eligible"], 4);
    assert_eq!(coverage["analyzed"], 0);
    assert_eq!(check.queue(json!({"scheduled":true})).await, 4);
    assert_eq!(check.cli_queue("music").await, 0);
    let statuses = service.json(&["sonic", "status"]).await;
    assert!(
        rows(&statuses)
            .iter()
            .any(|row| row["library_id"] == json!(library) && row["scheduled"] == true)
    );
    assert_eq!(check.coverage().await["queued"], 4);
    let item = check.item();
    let summary = check.viewer.get(&item).await["item"].take();
    assert_eq!(summary["playable"], true);
    assert!((7900..=8100).contains(&summary["duration_ms"].as_u64().unwrap()));
    assert_eq!(
        summary["parent_title"],
        check.viewer.get(&format!("/v1/items/{album}")).await["item"]["title"]
    );
    assert!(summary["series_title"].is_null());
    let tracks = format!("/v1/items?parent_id={album}");
    assert!(rows(&check.viewer.get(&tracks).await).contains(&summary));
    assert!(rows(&check.outsider.get(&tracks).await).is_empty());
    check
        .viewer
        .request(Method::GET, &format!("{item}/sonic"), None, 404)
        .await;
    Api::public(&service, &running)
        .request(Method::GET, &format!("{item}/similar"), None, 401)
        .await;
    check
        .outsider
        .request(Method::GET, &format!("{item}/similar"), None, 404)
        .await;
    if real {
        analyze(&check, &music, &first).await;
    } else {
        queue_capacity(&check, &first).await;
    }
    running.stop().await;
}

async fn cancel(api: &Api<'_>, job: &Value) {
    api.request(
        Method::POST,
        &format!("/v1/admin/jobs/{}", job["id"]),
        Some(&json!({"action":"cancel"})),
        200,
    )
    .await;
}

async fn queue_capacity(check: &Check<'_>, first: &Path) {
    let first_job = check.admin.get("/v1/admin/jobs?queue=sonic").await;
    cancel(&check.admin, &first_job[0]).await;
    assert_eq!(check.coverage().await["failed"], 1);
    assert_eq!(check.queue(json!({"retry":true})).await, 1);
    assert_eq!(check.coverage().await["queued"], 4);
    for n in 2..65 {
        fs::copy(
            first,
            first.with_file_name(format!("{n:02} - More {n}.flac")),
        )
        .unwrap();
    }
    check.service.cli(&["library", "scan", "music"]).await;
    let jobs = tokio::join!(
        check.queue(json!({})),
        check.queue(json!({})),
        check.queue(json!({}))
    );
    let added: u64 = [jobs.0, jobs.1, jobs.2]
        .iter()
        .map(|value| value.as_u64().unwrap())
        .sum();
    assert_eq!(added, 60);
    let coverage = check.coverage().await;
    assert_eq!(coverage["pending"], true);
    assert_eq!(coverage["queued"], 64);
    let available = check
        .admin
        .get("/v1/admin/jobs?queue=sonic&state=available")
        .await;
    for row in rows(&available).iter().take(3) {
        cancel(&check.admin, row).await;
    }
    assert_eq!(check.coverage().await["queued"], 61);
    let worker = check.service.start("worker").await;
    eventually("sonic queue refill", async || {
        (check.coverage().await["pending"] == false).then_some(())
    })
    .await;
    let coverage = check.coverage().await;
    assert_eq!(coverage["queued"], 64);
    assert_eq!(coverage["failed"], 3);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sonic_analysis")
            .fetch_one(check.db)
            .await
            .unwrap(),
        67
    );
    worker.stop().await;
}

async fn trailing_audio(service: &Service, root: &Path) {
    let sample = root.join("tail.mp3");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100",
            "-t",
            "40",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "192k",
        ],
        &sample,
    )
    .await;
    OpenOptions::new()
        .append(true)
        .open(&sample)
        .unwrap()
        .write_all(&[0; 1024])
        .unwrap();
    let args = ["sonic", "analyze", sample.to_str().unwrap()];
    let result: Value = serde_json::from_str(
        &service
            .cli_timeout(&args, true, Duration::from_secs(90))
            .await,
    )
    .unwrap();
    assert!(result["analyzed_ms"].as_u64().unwrap().abs_diff(40_000) <= 100);
    assert!(result["mix"]["true_peak_dbtp"].as_f64().unwrap() < 0.0);
    assert_eq!(result["dimensions"], 1280);
    fs::write(&sample, [0; 1024]).unwrap();
    service.cli_result(&args, false).await;
}

async fn analyze(check: &Check<'_>, music: &Path, first: &Path) {
    assert_eq!(check.cli_queue("other").await, 1);
    let worker = check.service.start("worker").await;
    eventually_within(
        Duration::from_secs(60),
        Duration::from_millis(100),
        "sonic model processing",
        async || {
            rows(&check.admin.get("/v1/admin/sonic").await)
                .iter()
                .all(|row| row["queued"] == 0)
                .then_some(())
        },
    )
    .await;
    let report = check.coverage().await;
    assert_eq!(report["analyzed"], 3, "{report}");
    assert_eq!(report["failed"], 1, "{report}");
    let timings = report["latest_timings"].as_object().unwrap();
    let selected = report["latest_provider"].as_str().unwrap();
    assert_eq!(timings[selected]["verified"], true);
    let fastest = timings
        .values()
        .filter(|row| row["verified"] == true)
        .map(|row| row["us"].as_u64().unwrap())
        .min()
        .unwrap();
    assert_eq!(timings[selected]["us"], fastest);
    let item = check.item();
    let route = format!("{item}/sonic");
    let profile = check.viewer.get(&route).await;
    assert!((1..=256).contains(&rows(&profile["waveform"]).len()));
    assert_eq!(profile["analyzed_ms"], 8000);
    let mix = &profile["mix"];
    let integrated = mix["integrated_lufs"].as_f64().unwrap();
    let peak = mix["true_peak_dbtp"].as_f64().unwrap();
    assert!(integrated > -24.0 && integrated < -18.0 && peak > -19.0 && peak < -17.0);
    let deck = check
        .viewer
        .request(
            Method::POST,
            "/v1/play/audio",
            Some(&json!({"item":check.track,"intent":"start","profile":{"preset":"native"}})),
            201,
        )
        .await;
    assert_eq!(&deck["loudness"]["measured"], mix);
    assert!((deck["loudness"]["gain_db"].as_f64().unwrap() + integrated + 18.0).abs() < 1e-5);
    check
        .viewer
        .request(
            Method::DELETE,
            &format!("/v1/playback/{}", deck["playback"]["id"].as_str().unwrap()),
            None,
            204,
        )
        .await;
    assert_eq!(rows(&profile["inference"]["tags"]).len(), 9);
    assert_eq!(rows(&profile["inference"]["styles"]).len(), 5);
    assert!(profile["inference"].get("timings").is_none());
    assert!(profile["inference"].get("provider").is_none());
    assert!(sqlx::query_scalar::<_,bool>("SELECT min(octet_length(fingerprint))>0 AND min(cardinality(embedding))=1280 FROM sonic_analysis").fetch_one(check.db).await.unwrap());
    for id in [check.album, check.artist] {
        let similar = check.viewer.get(&format!("/v1/items/{id}/similar")).await;
        let recs = rows(&similar);
        assert!((1..=2).contains(&recs.len()), "{similar}");
        let first = recs[0]["score"].as_f64().unwrap();
        assert!(first > 0.999);
        if let Some(second) = recs.get(1) {
            assert!((0.25..first).contains(&second["score"].as_f64().unwrap()));
        }
    }
    let recs = check.viewer.get(&format!("{item}/similar")).await;
    assert!(rows(&recs).iter().all(|row| row["title"] != "Copy"));
    check.outsider.request(Method::GET, &route, None, 404).await;
    check.admin.request(Method::GET, &route, None, 404).await;
    let saved = || {
        sqlx::query_scalar::<_,Value>("SELECT jsonb_build_array(md5(s.embedding::text),s.analyzed_at) FROM sonic_analysis s JOIN entity_files f ON f.file_id=s.file_id WHERE f.entity_id=$1").bind(check.track).fetch_one(check.db)
    };
    let original = saved().await.unwrap();
    sqlx::query("UPDATE sonic_analysis s SET loudness_lufs=NULL,true_peak_dbtp=NULL FROM entity_files f WHERE s.file_id=f.file_id AND f.entity_id=$1").bind(check.track).execute(check.db).await.unwrap();
    let repair = check
        .service
        .json(&["sonic", "queue", "music", "--retry"])
        .await;
    assert_eq!(repair["queued"], 1);
    assert_eq!(check.cli_queue("music").await, 0);
    eventually("loudness measurement", async || {
        (&check.viewer.get(&route).await["mix"] == mix).then_some(())
    })
    .await;
    assert_eq!(saved().await.unwrap(), original);
    worker.stop().await;
    assert_eq!(check.cli_queue("music").await, 0);
    assert!(first.exists());
    audio(
        music,
        "Alpha",
        "Tone",
        "sine=frequency=220:sample_rate=16000",
    )
    .await;
    check.service.cli(&["library", "scan", "music"]).await;
    assert_eq!(check.coverage().await["analyzed"], 2);
    check.viewer.request(Method::GET, &route, None, 404).await;
    check.service.cli(&["cron", "run", "sonic_analysis"]).await;
    let worker = check.service.start("worker").await;
    eventually_within(
        Duration::from_secs(45),
        Duration::from_millis(100),
        "reanalyze changed audio",
        async || (check.coverage().await["analyzed"] == 3).then_some(()),
    )
    .await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM sonic_analysis WHERE embedding IS NOT NULL"
        )
        .fetch_one(check.db)
        .await
        .unwrap(),
        4
    );
    worker.stop().await;
}
