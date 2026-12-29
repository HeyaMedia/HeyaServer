use std::collections::BTreeMap;
use std::f64::consts::TAU;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Router, extract::State, http::StatusCode, response::IntoResponse};
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{process::Command, time::timeout};

use super::support::{Api, Postgres, Service, eventually};

const RATE: usize = 11_025;

fn phrases(mut seed: u32, seconds: usize) -> Vec<u8> {
    let notes: Vec<Vec<u8>> = (48..85)
        .map(|note| {
            let omega = TAU * 440.0 * 2.0_f64.powf(f64::from(note - 69) / 12.0) / RATE as f64;
            (0..919)
                .flat_map(|i| ((18_000.0 * (omega * f64::from(i)).sin()) as i16).to_le_bytes())
                .collect()
        })
        .collect();
    let mut samples = Vec::with_capacity(seconds * RATE * 2 + seconds * 6);
    // Select four distinct notes per phrase. Each seed produces a repeatable recording.
    for _ in 0..seconds * 3 {
        let mut available = (0..notes.len()).collect::<Vec<_>>();
        for _ in 0..4 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let index = available.swap_remove(seed as usize % available.len());
            samples.extend_from_slice(&notes[index]);
        }
    }
    samples.truncate(seconds * RATE * 2);
    samples
}

async fn episode(root: &Path, number: u32, shared: Option<(usize, usize)>) -> PathBuf {
    let path = root
        .join("Example (2023)")
        .join(format!("Example (2023) - S01E{number:02}.mkv"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut audio = phrases(number, 180);
    if let Some((intro, ending)) = shared {
        for (start, length, seed) in [(intro, 24, 52), (ending, 27, 84)] {
            audio[start * RATE * 2..(start + length) * RATE * 2]
                .copy_from_slice(&phrases(seed, length));
        }
    }
    let scratch = tempfile::tempdir().unwrap();
    let pcm = scratch.path().join("audio.pcm");
    fs::write(&pcm, audio).unwrap();
    let mut command = Command::new("ffmpeg");
    command
        .kill_on_drop(true)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=black:s=160x90:r=2:d=180",
            "-f",
            "s16le",
            "-ar",
            &RATE.to_string(),
            "-ac",
            "1",
            "-i",
        ])
        .arg(pcm);
    if number == 1 {
        let meta = scratch.path().join("chapter.txt");
        fs::write(&meta, ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=12000\nEND=35000\ntitle=Opening credits\n").unwrap();
        command.args(["-f", "ffmetadata", "-i"]).arg(meta).args([
            "-map_metadata",
            "2",
            "-map_chapters",
            "2",
        ]);
    }
    let output = timeout(
        Duration::from_secs(30),
        command
            .args([
                "-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-c:a", "flac",
            ])
            .arg(&path)
            .output(),
    )
    .await
    .unwrap()
    .expect("run FFmpeg");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    path
}

async fn source(api: &Api<'_>, episodes: &BTreeMap<u64, String>, number: u64) -> Value {
    api.get(&format!("/v1/items/{}", episodes[&number])).await["sources"][0].take()
}

async fn completed(api: &Api<'_>, job: &Value) -> Value {
    let path = format!("/v1/admin/jobs/{job}");
    eventually("marker job completion", async || {
        let progress = api.get(&path).await;
        assert!(
            !matches!(
                progress["state"].as_str().unwrap(),
                "retryable" | "discarded"
            ),
            "{progress}"
        );
        (progress["state"] == "completed").then_some(progress)
    })
    .await
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn chapter_and_fingerprint_markers() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    episode(folder.path(), 1, Some((11, 142))).await;
    let second = episode(folder.path(), 2, Some((16, 139))).await;
    episode(folder.path(), 3, None).await;
    // Broken packets between the two parts and in the first: the season is read
    // all the same, and what follows the damage keeps its place.
    let mut bytes = fs::read(&second).unwrap();
    for place in [4, 5, 50] {
        let at = bytes.len() * place / 100;
        bytes[at..at + 400].fill(0x55);
    }
    fs::write(&second, bytes).unwrap();
    let library = service
        .json(&[
            "library",
            "add",
            "shows",
            "tv",
            folder.path().to_str().unwrap(),
        ])
        .await;
    service.cli(&["library", "scan", "shows"]).await;
    let episodes: BTreeMap<u64, String> = sqlx::query_as::<_, (i32, String)>(
        "SELECT episode_number, id::text FROM entity_specs WHERE kind='episode'",
    )
    .fetch_all(&db)
    .await
    .unwrap()
    .into_iter()
    .map(|(number, id)| (number as u64, id))
    .collect();
    assert_eq!(episodes.len(), 3);
    let credentials = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "shows"]).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &credentials).await;
    let route = format!("/v1/admin/libraries/{}/markers", library.as_str().unwrap());
    assert_eq!(
        source(&api, &episodes, 1).await["markers"],
        json!([{"kind":"intro","origin":"chapter","start_ms":12000,"end_ms":35000}])
    );
    assert_eq!(source(&api, &episodes, 2).await["markers"], json!([]));
    let job = api.request(Method::POST, &route, None, 202).await["job_id"].take();
    assert_eq!(
        service.json(&["library", "markers", "shows"]).await["job_id"],
        job
    );
    // Local detection replaces only its own rows.
    sqlx::query(
        "INSERT INTO segments(owner,id,file_id,kind,ordinal,start_ms,end_ms,detection_signature,source)
         SELECT 'file',uuidv7(),id,'intro',1,1000,9000,content_stamp,'theintrodb' FROM library_files WHERE id=$1::uuid",
    )
    .bind(source(&api, &episodes, 2).await["id"].as_str().unwrap())
    .execute(&db)
    .await
    .unwrap();
    let worker = service.start("worker").await;
    let progress = completed(&api, &job).await;
    assert_eq!(progress["marker_processed"], 3);
    assert_eq!(progress["marker_failed"], 0);
    assert_eq!(progress["marker_reused"], 0);
    let first = source(&api, &episodes, 1).await;
    assert_eq!(first["markers"].as_array().unwrap().len(), 2);
    assert_eq!(first["markers"][0]["origin"], "chapter");
    let details = source(&api, &episodes, 2).await;
    let [intro, credits] = details["markers"].as_array().unwrap().as_slice() else {
        panic!("expected intro and credits: {details}")
    };
    assert_eq!(intro["origin"], "chromaprint");
    assert_eq!(intro["kind"], "intro");
    assert_eq!(credits["kind"], "credits");
    for (marker, start, end) in [(intro, 16_000, 40_000), (credits, 139_000, 166_000)] {
        assert!(
            marker["start_ms"].as_u64().unwrap().abs_diff(start) < 2500,
            "{marker}"
        );
        assert!(
            marker["end_ms"].as_u64().unwrap().abs_diff(end) < 2500,
            "{marker}"
        );
    }
    assert!(credits["end_ms"].as_u64().unwrap() < 168_500);
    let online: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM segments WHERE owner='file' AND source='theintrodb'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(online, 1);
    assert_eq!(source(&api, &episodes, 3).await["markers"], json!([]));
    let file = format!("/v1/files/{}/playback", details["id"].as_str().unwrap());
    let session = api
        .request(
            Method::POST,
            &file,
            Some(&json!({"containers":["mkv"],"audio_codecs":["flac"]})),
            201,
        )
        .await;
    assert_eq!(session["markers"], details["markers"]);
    let playback = format!("/v1/playback/{}", session["id"].as_str().unwrap());
    api.request(Method::DELETE, &playback, None, 204).await;
    let again = api.request(Method::POST, &route, None, 202).await["job_id"].take();
    assert_eq!(completed(&api, &again).await["marker_reused"], 3);
    fs::remove_file(second).unwrap();
    service.cli(&["library", "scan", "shows"]).await;
    let first = source(&api, &episodes, 1).await;
    let origins = first["markers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|marker| marker["origin"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(origins, ["chapter"]);
    worker.stop().await;
    server.stop().await;
}

#[derive(Clone, Copy)]
enum Mode {
    Found,
    Slow,
    Unknown,
    Broken,
    /// An intro and credits for every episode.
    Complete,
    /// The day's requests are used up.
    Spent,
}

#[derive(Clone)]
struct Call {
    path: String,
    agent: String,
}

/// TheIntroDB and AniSkip on one local port.
#[derive(Clone)]
struct Fake {
    mode: Arc<Mutex<Mode>>,
    calls: Arc<Mutex<Vec<Call>>>,
}

async fn answer(
    State(fake): State<Fake>,
    request: axum::extract::Request,
) -> axum::response::Response {
    fake.calls.lock().unwrap().push(Call {
        path: request.uri().to_string(),
        agent: request.headers()["user-agent"].to_str().unwrap().to_owned(),
    });
    let mode = *fake.mode.lock().unwrap();
    let known = request.uri().path() == "/theintrodb/media";
    match mode {
        Mode::Broken => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Mode::Spent => (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "7200")]).into_response(),
        Mode::Complete if known => axum::Json(json!({
            "intro": [{"start_ms": 16000, "end_ms": 40000}],
            "credits": [{"start_ms": 139000, "end_ms": 166000}]
        }))
        .into_response(),
        Mode::Found | Mode::Slow if known => {
            // Slower than any wait: it answers when the test says so.
            while matches!(*fake.mode.lock().unwrap(), Mode::Slow) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            axum::Json(json!({"credits": [{"start_ms": 150000, "end_ms": null}]})).into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

impl Fake {
    /// Answer in place of the real services from now on.
    async fn start(service: &mut Service, mode: Mode) -> (Self, tokio::task::JoinHandle<()>) {
        let fake = Self {
            mode: Arc::new(Mutex::new(mode)),
            calls: Arc::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(answer).with_state(fake.clone());
        let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        service.setting("HEYA_THEINTRODB_URL", format!("{base}/theintrodb"));
        service.setting("HEYA_ANISKIP_URL", format!("{base}/aniskip"));
        service.setting("HEYA_ANIME_LIST_URL", format!("{base}/anime"));
        (fake, upstream)
    }

    fn set(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }

    fn take(&self) -> Vec<Call> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

async fn video(path: &Path, seconds: u32) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let status = timeout(
        Duration::from_secs(30),
        Command::new("ffmpeg")
            .kill_on_drop(true)
            .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("color=black:s=160x90:r=2:d={seconds}"))
            .args(["-c:v", "libx264"])
            .arg(path)
            .status(),
    )
    .await
    .unwrap()
    .expect("run FFmpeg");
    assert!(status.success());
}

async fn play(api: &Api<'_>, file: &str) -> Value {
    let session = api
        .request(
            Method::POST,
            &format!("/v1/files/{file}/playback"),
            Some(&json!({"containers":["mkv"],"video_codecs":["h264"]})),
            201,
        )
        .await;
    let path = format!("/v1/playback/{}", session["id"].as_str().unwrap());
    api.request(Method::DELETE, &path, None, 204).await;
    session["markers"].clone()
}

/// Move the last check of a file into the past.
async fn age(db: &PgPool, file: &str, hours: i32) {
    sqlx::query(
        "UPDATE library_files SET markers_checked_at=now()-make_interval(hours=>$2) WHERE id=$1::uuid",
    )
    .bind(file)
    .bind(hours)
    .execute(db)
    .await
    .unwrap();
}

/// Whether the last check failed. Absent when the file was not checked.
async fn checked(db: &PgPool, file: &str) -> Option<bool> {
    sqlx::query_scalar(
        "SELECT CASE WHEN markers_checked_at IS NOT NULL THEN markers_check_failed END
         FROM library_files WHERE id=$1::uuid",
    )
    .bind(file)
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn a_library_run_asks_online_first() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let (fake, upstream) = Fake::start(&mut service, Mode::Spent).await;
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    for (number, ending) in [(2, 142), (3, 139), (4, 140)] {
        episode(folder.path(), number, Some((14, ending))).await;
    }
    let root = folder.path().to_str().unwrap();
    let library = service.json(&["library", "add", "shows", "tv", root]).await;
    service.cli(&["library", "scan", "shows"]).await;
    for statement in [
        "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
         SELECT 'detail',id,'tmdb',0,'77' FROM entities WHERE kind='series' ON CONFLICT DO NOTHING",
        "INSERT INTO config(key,value) VALUES ('online_markers','true')",
    ] {
        sqlx::query(statement).execute(&db).await.unwrap();
    }
    let credentials = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &credentials).await;
    let route = format!("/v1/admin/libraries/{}/markers", library.as_str().unwrap());
    let run = async || {
        api.request(Method::POST, &route, None, 202).await["job_id"]
            .as_i64()
            .unwrap()
    };
    let stored = async |source: &str| -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM segments WHERE owner='file' AND kind IN ('intro','credits') AND source=$1",
        )
        .bind(source)
        .fetch_one(&db)
        .await
        .unwrap()
    };

    // The day's requests are used up: nothing is made here, and the job waits.
    let job = run().await;
    let worker = service.start("worker").await;
    let path = format!("/v1/admin/jobs/{job}");
    eventually("the run waits for the service", async || {
        (api.get(&path).await["state"] == "scheduled").then_some(())
    })
    .await;
    let minutes: i64 = sqlx::query_scalar(
        "SELECT (extract(epoch FROM scheduled_at-now())/60)::bigint FROM river_job WHERE id=$1",
    )
    .bind(job)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!((115..=125).contains(&minutes), "{minutes}");
    assert_eq!(fake.take().len(), 1, "a refusal ends the questions");
    assert_eq!(stored("local").await, 0);
    worker.stop().await;

    // The next day the service knows every episode, so no file is read.
    fake.set(Mode::Complete);
    sqlx::query("UPDATE river_job SET state='available',scheduled_at=now() WHERE id=$1")
        .bind(job)
        .execute(&db)
        .await
        .unwrap();
    let worker = service.start("worker").await;
    let done = completed(&api, &json!(job)).await;
    assert_eq!(done["marker_online"], 6, "{done}");
    assert_eq!(done["marker_detected"], 0);
    assert_eq!(done["marker_processed"], 3);
    assert_eq!(fake.take().len(), 3);
    assert_eq!(stored("local").await, 0);
    assert_eq!(
        api.get("/v1/admin/markers").await["libraries"],
        json!([{"library_id": library, "videos": 3, "chapters": 0, "detected": 0, "online": 3}])
    );

    // What the service no longer has is made here. No fingerprint existed yet.
    fake.set(Mode::Unknown);
    sqlx::query("UPDATE library_files SET markers_checked_at=now()-interval '31 days'")
        .execute(&db)
        .await
        .unwrap();
    let done = completed(&api, &json!(run().await)).await;
    assert_eq!(done["marker_online"], 0, "{done}");
    assert_eq!(done["marker_detected"], 6);
    assert_eq!(done["marker_reused"], 0);
    assert_eq!(stored("theintrodb").await, 0);
    assert_eq!(stored("local").await, 6);
    worker.stop().await;
    server.stop().await;
    upstream.abort();
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn online_markers() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let (fake, upstream) = Fake::start(&mut service, Mode::Found).await;
    // A busy machine needs longer for the lookup than a player should wait.
    service.setting("HEYA_TEST_MARKER_PATIENCE_MS", "5000");
    service.cli(&["migrate"]).await;
    let movies = tempfile::tempdir().unwrap();
    let movie = movies.path().join("Example (2020)/Example (2020).mkv");
    video(&movie, 180).await;
    let shows = tempfile::tempdir().unwrap();
    for number in 1..=2 {
        let name = format!("Example (2023)/Example (2023) - S01E{number:02}.mkv");
        video(&shows.path().join(name), 180).await;
    }
    for (name, kind, folder) in [("movies", "movies", &movies), ("shows", "tv", &shows)] {
        let folder = folder.path().to_str().unwrap();
        service.json(&["library", "add", name, kind, folder]).await;
        service.cli(&["library", "scan", name]).await;
    }
    let credentials = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "movies"]).await;
    service.cli(&["user", "grant", "owner", "shows"]).await;
    sqlx::query(
        "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
         SELECT 'detail',id,'tmdb',0,CASE kind WHEN 'movie' THEN '42' ELSE '77' END
         FROM entities WHERE kind IN ('movie','series')
         ON CONFLICT DO NOTHING",
    )
    .execute(&db)
    .await
    .unwrap();
    let file: String = sqlx::query_scalar(
        "SELECT link.file_id::text FROM entity_files link
         JOIN entities e ON e.id=link.entity_id WHERE e.kind='movie'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &credentials).await;
    let found = json!([{"kind":"credits","origin":"online","start_ms":150000,"end_ms":180000}]);

    // Off by default: no request leaves the server.
    let setting = "/v1/admin/markers";
    assert_eq!(api.get(setting).await["online_markers"], false);
    assert_eq!(play(&api, &file).await, json!([]));
    assert!(fake.take().is_empty());
    assert_eq!(checked(&db, &file).await, None);
    let on = json!({"online_markers": true});
    api.request(Method::PUT, setting, Some(&on), 204).await;
    assert_eq!(api.get(setting).await["online_markers"], true);

    assert_eq!(play(&api, &file).await, found);
    let calls = fake.take();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].agent, "heya");
    assert_eq!(
        calls[0].path,
        "/theintrodb/media?tmdb_id=42&duration_ms=180000&details=true"
    );
    assert_eq!(checked(&db, &file).await, Some(false));
    // A found result stays for 30 days.
    age(&db, &file, 29 * 24).await;
    assert_eq!(play(&api, &file).await, found);
    assert!(fake.take().is_empty());

    // A failure keeps the stored rows and is tried again after an hour.
    age(&db, &file, 31 * 24).await;
    fake.set(Mode::Broken);
    assert_eq!(play(&api, &file).await, found);
    assert_eq!(fake.take().len(), 1);
    assert_eq!(checked(&db, &file).await, Some(true));
    assert_eq!(play(&api, &file).await, found);
    assert!(fake.take().is_empty());

    // Not found removes them and stays for 7 days.
    age(&db, &file, 2).await;
    fake.set(Mode::Unknown);
    assert_eq!(play(&api, &file).await, json!([]));
    assert_eq!(fake.take().len(), 1);
    assert_eq!(checked(&db, &file).await, Some(false));
    age(&db, &file, 6 * 24).await;
    play(&api, &file).await;
    assert!(fake.take().is_empty());

    // A slow service does not hold up playback.
    age(&db, &file, 8 * 24).await;
    fake.set(Mode::Slow);
    let playing = play(&api, &file);
    let markers = timeout(Duration::from_secs(25), playing).await;
    assert_eq!(markers.expect("playback waits for the service"), json!([]));
    fake.set(Mode::Found);
    let detail: String =
        sqlx::query_scalar("SELECT entity_id::text FROM entity_files WHERE file_id=$1::uuid")
            .bind(&file)
            .fetch_one(&db)
            .await
            .unwrap();
    let detail = format!("/v1/items/{detail}");
    eventually("background lookup", async || {
        (api.get(&detail).await["sources"][0]["markers"] == found).then_some(())
    })
    .await;
    fake.take();

    // A replaced file loses its rows and is looked up again.
    video(&movie, 200).await;
    service.cli(&["library", "scan", "movies"]).await;
    assert_eq!(checked(&db, &file).await, None);
    assert_eq!(api.get(&detail).await["sources"][0]["markers"], json!([]));
    fake.set(Mode::Found);
    assert_eq!(play(&api, &file).await[0]["end_ms"], 200000);
    assert_eq!(fake.take().len(), 1);

    // An episode start also looks up the episode that the response names.
    let episode: String = sqlx::query_scalar(
        "SELECT e.id::text FROM entities e JOIN entity_specs n ON n.kind='episode' AND n.id=e.id WHERE n.episode_number=1",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let request = json!({"item": episode, "intent": "episode",
        "profile": {"containers":["mkv"],"video_codecs":["h264"]}});
    let started = api
        .request(Method::POST, "/v1/play", Some(&request), 201)
        .await;
    assert_eq!(started["up_next"]["action"], "next_episode");
    assert_eq!(started["playback"]["markers"][0]["origin"], "online");
    eventually("next episode lookup", async || {
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.path.contains("tmdb_id=77&season=1&episode=2&"))
            .then_some(())
    })
    .await;

    // Off again: stored rows stay readable.
    let off = json!({"online_markers": false});
    api.request(Method::PUT, setting, Some(&off), 204).await;
    fake.take();
    age(&db, &file, 40 * 24).await;
    assert_eq!(play(&api, &file).await[0]["origin"], "online");
    assert!(fake.take().is_empty());
    let audited: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='markers.configured'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(audited, 2);
    server.stop().await;
    upstream.abort();
}
