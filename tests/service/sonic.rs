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

#[track_caller]
fn rows(value: &Value) -> &[Value] {
    value.as_array().expect("expected a JSON array")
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

    async fn analyzed_files(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM library_files f
             JOIN file_steps s ON s.file_id=f.id AND s.step='styles' AND s.stamp=f.content_stamp
             JOIN file_steps c ON c.file_id=f.id AND c.step='clap' AND c.stamp=f.content_stamp
             WHERE f.library_id=$1 AND s.state='done' AND c.state='done'",
        )
        .bind(self.library)
        .fetch_one(self.db)
        .await
        .unwrap()
    }

    // The queue is live. A slow count can leave the page a minute behind.
    // Check the receipts immediately, then wait for the page to catch up.
    async fn wait_for_counts(&self, expected: i64) {
        assert_eq!(self.analyzed_files().await, expected);
        eventually_within(
            Duration::from_secs(90),
            Duration::from_secs(1),
            "the analysis count after the steps changed",
            async || (self.coverage().await["analyzed"] == expected).then_some(()),
        )
        .await;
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
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    if real {
        let models = data.path().join("models/sonic/v1");
        for folder in ["clap2", "beat-this"] {
            fs::create_dir_all(models.join(folder)).unwrap();
        }
        if let Some(cache) = std::env::var_os("HEYA_TEST_MODELS_SOURCE")
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
        {
            let manifest: Value = serde_json::from_str(include_str!(
                "../../crates/analysis/src/sonic/manifest.json"
            ))
            .unwrap();
            for name in manifest.as_object().unwrap().keys() {
                let file = if name.ends_with(".json") {
                    name.clone()
                } else {
                    format!("{name}.onnx")
                };
                let source = cache.join("sonic/v1").join(&file);
                if source.is_file() {
                    fs::copy(source, models.join(file)).unwrap();
                }
            }
        }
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
    let (track,album,artist) = sqlx::query_as("SELECT t.id,a.id,a.primary_artist_id FROM entities t JOIN entity_specs a ON a.kind='album' AND a.id=t.parent_id WHERE t.title='Tone' AND t.kind='track'").fetch_one(&db).await.unwrap();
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
        analysis_controls(&check).await;
        queue_capacity(&check, &first).await;
        stop_and_cancel(&check).await;
        played_first(&check).await;
        whole_folders(&check, &music).await;
    }
    running.stop().await;
}

/// The songs that somebody knows come first, the last played one before all.
async fn played_first(check: &Check<'_>) {
    sqlx::query("DELETE FROM river_job WHERE queue='sonic'")
        .execute(check.db)
        .await
        .unwrap();
    // The walk through the library would reach these last.
    let songs: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT m.entity_id,f.id FROM library_files f JOIN entity_files m ON m.file_id=f.id
         JOIN entities t ON t.id=m.entity_id AND t.kind='track' AND t.available
         LEFT JOIN sonic_analysis p ON p.file_id=f.id
         WHERE f.library_id=$1 AND f.class='primary' AND p.clap_embedding IS NULL
         ORDER BY f.id DESC LIMIT 2",
    )
    .bind(check.library)
    .fetch_all(check.db)
    .await
    .unwrap();
    for (days, (song, _)) in songs.iter().enumerate() {
        sqlx::query(
            "INSERT INTO account_items(account_id,entity_id,position,position_unit,finished,
                 play_count,last_played_at,updated_at)
             SELECT id,$1,0,'ms',true,1,now()-make_interval(days=>$2),now() FROM accounts
             WHERE username='viewer'",
        )
        .bind(song)
        .bind(days as i32)
        .execute(check.db)
        .await
        .unwrap();
    }
    let queued = async || -> Vec<String> {
        sqlx::query_scalar(
            "SELECT args#>>'{target,file_id}' FROM river_job WHERE queue='sonic'
               AND args#>>'{target,scope}'='file' ORDER BY priority,scheduled_at,id",
        )
        .fetch_all(check.db)
        .await
        .unwrap()
    };
    let known: Vec<String> = songs.iter().map(|(_, file)| file.to_string()).collect();
    assert_eq!(check.cli_queue("music").await, 2);
    assert_eq!(queued().await, known);
    // The others follow, and none is there twice.
    check.cli_queue("music").await;
    let mut all = queued().await;
    assert_eq!(all[..2], known);
    assert!(all.len() > 60, "{}", all.len());
    all.sort();
    all.dedup();
    assert_eq!(all.len(), queued().await.len());
}

/// The dispatcher takes songs folder by folder, also where the scan found them
/// at different times.
async fn whole_folders(check: &Check<'_>, music: &Path) {
    for n in 2..5 {
        for artist in ["Beta", "Gamma"] {
            let folder = music.join(artist).join("2024 - Demo");
            let first = fs::read_dir(&folder).unwrap().next().unwrap().unwrap();
            fs::copy(first.path(), folder.join(format!("0{n} - Later {n}.flac"))).unwrap();
        }
        // One scan each, so that the IDs of the two folders alternate.
        check.service.cli(&["library", "scan", "music"]).await;
    }
    for sql in [
        "DELETE FROM river_job WHERE queue='sonic'",
        "DELETE FROM account_items WHERE position_unit IS NOT NULL AND shift_ms IS NULL AND play_count>0",
    ] {
        sqlx::query(sql).execute(check.db).await.unwrap();
    }
    check.queue(json!({})).await;
    sqlx::query("DELETE FROM river_job WHERE queue='sonic' AND args#>>'{target,scope}'='file'")
        .execute(check.db)
        .await
        .unwrap();
    let pause = async |paused: bool| {
        let body = json!({"paused":paused});
        let path = "/v1/admin/queues/sonic";
        check
            .admin
            .request(Method::PUT, path, Some(&body), 204)
            .await;
    };
    let worker = check.service.start("worker").await;
    pause(false).await;
    let paths: Vec<String> = eventually("songs of whole folders", async || {
        let paths: Vec<String> = sqlx::query_scalar(
            "SELECT f.path FROM river_job j JOIN library_files f ON f.id::text=j.args#>>'{target,file_id}'
             WHERE j.queue='sonic' AND j.args#>>'{target,scope}'='file' ORDER BY j.id",
        )
        .fetch_all(check.db)
        .await
        .unwrap();
        (!paths.is_empty()).then_some(paths)
    })
    .await;
    pause(true).await;
    worker.stop().await;
    let mut folders: Vec<&str> = paths
        .iter()
        .map(|path| path.rsplit_once('/').unwrap().0)
        .collect();
    // More than the window, because the folders are taken whole.
    assert!(paths.len() > 64, "{}", paths.len());
    folders.dedup();
    let runs = folders.len();
    folders.sort();
    folders.dedup();
    assert_eq!(runs, folders.len(), "{paths:?}");
}

/// A server that stops leaves the analysis of a library waiting for the next
/// one. Only an administrator ends it.
async fn stop_and_cancel(check: &Check<'_>) {
    sqlx::query("DELETE FROM river_job WHERE queue='sonic'")
        .execute(check.db)
        .await
        .unwrap();
    check.queue(json!({})).await;
    // No song may start here, because there is no model.
    sqlx::query("DELETE FROM river_job WHERE queue='sonic' AND args#>>'{target,scope}'='file'")
        .execute(check.db)
        .await
        .unwrap();
    // The job waits for this lock while it runs.
    let hold = async || {
        let mut held = check.db.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('heya.sonic.dispatch'))")
            .execute(&mut *held)
            .await
            .unwrap();
        held
    };
    let pause = async |paused: bool| {
        check
            .admin
            .request(
                Method::PUT,
                "/v1/admin/queues/sonic",
                Some(&json!({"paused":paused})),
                204,
            )
            .await;
    };
    let state = async || -> (i64, String) {
        sqlx::query_as("SELECT id,state::text FROM river_job WHERE queue='sonic'")
            .fetch_one(check.db)
            .await
            .unwrap()
    };
    let running = async || {
        eventually("the finder of songs runs", async || {
            (state().await.1 == "running").then_some(())
        })
        .await;
    };
    let held = hold().await;
    pause(false).await;
    let worker = check.service.start("worker").await;
    running().await;
    // The worker closes its connections only once the lock is free.
    tokio::join!(worker.stop(), async {
        eventually("the job gives up", async || {
            (state().await.1 != "running").then_some(())
        })
        .await;
        held.rollback().await.unwrap();
    });
    let (id, waits) = state().await;
    assert!(waits == "scheduled" || waits == "available", "{waits}");

    let held = hold().await;
    let worker = check.service.start("worker").await;
    running().await;
    check
        .admin
        .request(
            Method::POST,
            &format!("/v1/admin/jobs/{id}"),
            Some(&json!({"action":"cancel"})),
            200,
        )
        .await;
    eventually("an administrator ends the analysis", async || {
        (state().await.1 == "cancelled").then_some(())
    })
    .await;
    held.rollback().await.unwrap();
    worker.stop().await;
    pause(true).await;
}

/// The settings, model list and coverage that administrators control. No
/// worker runs here, so the download job stays queued.
async fn analysis_controls(check: &Check<'_>) {
    let path = "/v1/admin/music-analysis";
    check.viewer.request(Method::GET, path, None, 403).await;
    let found = check.admin.get(path).await;
    assert_eq!(found["tracks_at_once"], found["default_tracks_at_once"]);
    assert_eq!(found["memory_gb"], found["default_memory_gb"]);
    assert!((1..=4).contains(&found["memory_gb"].as_u64().unwrap()));
    let models = rows(&found["models"]);
    // Each file of the manifest, and the two of the beat finder as one.
    let all: Value = serde_json::from_str(include_str!(
        "../../crates/analysis/src/sonic/manifest.json"
    ))
    .unwrap();
    assert_eq!(models.len(), all.as_object().unwrap().len() - 1);
    assert!(models.iter().all(|model| model["installed"] == false));
    let libraries = rows(&found["libraries"]);
    assert_eq!(libraries.len(), 2);
    assert_eq!(
        (&libraries[0]["name"], &libraries[0]["tracks"]),
        (&json!("music"), &json!(4))
    );
    assert_eq!(libraries[0]["with_text_embedding"], 0);
    let most = found["most_tracks_at_once"].as_u64().unwrap();
    for wrong in [
        json!({"tracks_at_once":0}),
        json!({"tracks_at_once":most + 1}),
        json!({"memory_gb":0}),
    ] {
        check
            .admin
            .request(Method::PUT, path, Some(&wrong), 400)
            .await;
    }
    check
        .admin
        .request(Method::PUT, path, Some(&json!({"tracks_at_once":3})), 204)
        .await;
    check
        .admin
        .request(Method::PUT, path, Some(&json!({"memory_gb":2})), 204)
        .await;
    let set = check.admin.get(path).await;
    assert_eq!(
        (&set["tracks_at_once"], &set["memory_gb"]),
        (&json!(3), &json!(2))
    );
    let download = format!("{path}/models");
    let first = check
        .admin
        .request(Method::POST, &download, None, 202)
        .await;
    assert_eq!(first["missing"], models.len());
    let second = check
        .admin
        .request(Method::POST, &download, None, 202)
        .await;
    assert_eq!(first["job_id"], second["job_id"]);
    // The download must not count as analysis work, and it leaves the queue here.
    let job = format!("/v1/admin/jobs/{}", first["job_id"]);
    check
        .admin
        .request(Method::POST, &job, Some(&json!({"action":"cancel"})), 200)
        .await;
    check
        .admin
        .request(Method::PUT, path, Some(&json!({"tracks_at_once":1})), 204)
        .await;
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
    // A paused River queue cannot run the dispatcher. An explicit request
    // fills the three open slots synchronously without loading real models.
    assert_eq!(check.cli_queue("music").await, 3);
    let coverage = check.coverage().await;
    assert_eq!(coverage["pending"], true);
    assert_eq!(coverage["queued"], 64);
    assert_eq!(coverage["failed"], 3);
    // The job counts above are live. If counting the original four songs
    // took over 100 ms, the page keeps that total for a minute and renews it
    // in the background on the next read. Only wait for that old snapshot.
    let coverage = if coverage["eligible"] == 4 {
        eventually_within(
            Duration::from_secs(90),
            Duration::from_secs(1),
            "the song count after scanning the 63 copies",
            async || {
                let current = check.coverage().await;
                (current["eligible"] != 4).then_some(current)
            },
        )
        .await
    } else {
        coverage
    };
    assert_eq!(coverage["eligible"], 67);
    assert_eq!(coverage["analyzed"], 0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(DISTINCT args#>>'{target,file_id}')
        FROM river_job WHERE queue='sonic' AND kind='sonic_analysis'"
        )
        .fetch_one(check.db)
        .await
        .unwrap(),
        67
    );
    // A page may hold only songs that nobody asked to try again.
    sqlx::query(
        "UPDATE river_job SET state='cancelled',finalized_at=now()
         WHERE queue='sonic' AND args#>>'{target,scope}'='file' AND state='available'",
    )
    .execute(check.db)
    .await
    .unwrap();
    // The retry from the beginning still waits. It covers the three songs
    // whose jobs are older than it, and a new one covers the rest.
    assert_eq!(check.queue(json!({})).await, 3);
    assert_eq!(check.queue(json!({"retry":true})).await, 61);
    // The job that finds the next songs comes before those it found.
    let (finder, songs): (i16, i16) = sqlx::query_as(
        "SELECT max(priority) FILTER (WHERE args#>>'{target,scope}'='dispatch'),
                min(priority) FILTER (WHERE args#>>'{target,scope}'='file')
         FROM river_job WHERE queue='sonic' AND state='available'",
    )
    .fetch_one(check.db)
    .await
    .unwrap();
    assert!(finder < songs, "{finder} {songs}");

    // No model exists in this server's data directory. An existing vector
    // must not suppress the legacy measured-label path.
    let id: Uuid =
        sqlx::query_scalar("SELECT id FROM entities WHERE title='Noise' AND kind='track'")
            .fetch_one(check.db)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO sonic_analysis(file_id,styles,style_scores,clap_embedding)
        SELECT file_id,ARRAY['Jazz---Bop'],ARRAY[0.9]::real[],array_fill(1::real,ARRAY[512])
        FROM entity_files WHERE entity_id=$1
        -- The loudness of the song may be there already, in the same row.
        ON CONFLICT(file_id) DO UPDATE SET styles=excluded.styles,
            style_scores=excluded.style_scores,clap_embedding=excluded.clap_embedding",
    )
    .bind(id)
    .execute(check.db)
    .await
    .unwrap();
    let response = check
        .viewer
        .request(
            Method::POST,
            "/v1/music/query",
            Some(&json!({"text":"jazz"})),
            200,
        )
        .await;
    assert_eq!(response["ids"], json!([id]));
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
    let embedding = rows(&result["clap_embedding"]);
    assert_eq!(embedding.len(), 512);
    let norm = embedding
        .iter()
        .map(|x| x.as_f64().unwrap().powi(2))
        .sum::<f64>();
    assert!((norm - 1.).abs() < 1e-5);
    fs::write(&sample, [0; 1024]).unwrap();
    service.cli_result(&args, false).await;
}

async fn descriptions(check: &Check<'_>) {
    // Largest positive dimensions of the pinned text encoder for this
    // prompt. Sparse synthetic vectors keep the ranking deterministic.
    let prompt = "rainy night drive";
    let mut positive = vec![0_f32; 512];
    for i in [
        163, 245, 67, 78, 51, 74, 170, 47, 159, 173, 208, 362, 389, 418, 133, 198,
    ] {
        positive[i] = 0.25;
    }
    let mut weaker = positive.clone();
    weaker[198] = 0.;
    let negative: Vec<_> = positive.iter().map(|v| -v).collect();
    sqlx::query("UPDATE sonic_analysis s SET clap_embedding=CASE t.title
        WHEN 'Copy' THEN $1::real[] WHEN 'Noise' THEN $2::real[] ELSE $3::real[] END,
        tempo_bpm=105, musical_key='A minor', tags=ARRAY['voice'], tag_scores=ARRAY[0.1]::real[]
        FROM entities t JOIN entity_files f ON t.id=f.entity_id WHERE t.kind='track' AND f.file_id=s.file_id")
        .bind(&negative).bind(weaker).bind(positive).execute(check.db).await.unwrap();
    let noise: Uuid =
        sqlx::query_scalar("SELECT id FROM entities WHERE title='Noise' AND kind='track'")
            .fetch_one(check.db)
            .await
            .unwrap();
    let results = async |text: &str| {
        check
            .viewer
            .request(
                Method::POST,
                "/v1/music/query",
                Some(&json!({"text":text})),
                200,
            )
            .await["ids"]
            .clone()
    };
    let rules = json!({"rules":[{"field":"describe","text":prompt}],"sort":"closest"});
    let url =
        reqwest::Url::parse_with_params("http://heya/", [("rules", rules.to_string())]).unwrap();
    let path = format!("/v1/browse?view=smart&{}", url.query().unwrap());
    let smart = async || check.viewer.get(&path).await["shelves"]["results"].clone();
    assert_eq!(results(prompt).await, json!([check.track, noise]));
    assert_eq!(smart().await, json!([check.track, noise]));
    for suffix in ["under 90 BPM", "in D major", "with vocals"] {
        assert_eq!(results(&format!("{prompt} {suffix}")).await, json!([]));
    }
    let prior = check.viewer.get("/v1/profile/reactions").await;
    check
        .viewer
        .request(
            Method::PATCH,
            "/v1/profile/reactions",
            Some(&json!({"revision":prior["revision"],"set":{(check.track.to_string()):-1}})),
            200,
        )
        .await;
    assert_eq!(results(prompt).await, json!([noise]));
    assert_eq!(smart().await, json!([noise]));
    // A changed row must invalidate the cached vector immediately.
    sqlx::query("UPDATE sonic_analysis s SET clap_embedding=$1 FROM entity_files f WHERE s.file_id=f.file_id AND f.entity_id=$2")
        .bind(negative).bind(noise).execute(check.db).await.unwrap();
    assert_eq!(results(prompt).await, json!([]));
    sqlx::query("UPDATE sonic_analysis s SET clap_embedding=NULL, styles=ARRAY['Jazz---Bop'],style_scores=ARRAY[0.9]::real[]
        FROM entity_files f WHERE s.file_id=f.file_id AND f.entity_id=$1").bind(noise).execute(check.db).await.unwrap();
    assert_eq!(
        results("instrumental jazz under 110 BPM in A minor").await,
        json!([noise])
    );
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
    check.wait_for_counts(3).await;
    let report = check.coverage().await;
    assert_eq!(report["analyzed"], 3, "{report}");
    // The silent song is noted. That is no failure.
    assert_eq!(report["failed"], 0, "{report}");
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
    assert_eq!(profile["inference"]["tags"].as_object().unwrap().len(), 9);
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
    assert!(profile.get("clap_embedding").is_none());
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM sonic_analysis WHERE cardinality(clap_embedding)=512"
        )
        .fetch_one(check.db)
        .await
        .unwrap(),
        4
    );
    // Simulate a completed job from before the CLAP migration. Check every
    // other stored field, including the original profiling timestamp.
    let before: Value = sqlx::query_scalar(
        "WITH forgotten AS (DELETE FROM file_steps d USING entity_files f
            WHERE d.step='clap' AND d.file_id=f.file_id AND f.entity_id=$1)
        UPDATE sonic_analysis AS s SET clap_embedding=NULL
        FROM entity_files f WHERE s.file_id=f.file_id AND f.entity_id=$1
        RETURNING to_jsonb(s) - 'clap_embedding' - 'clap_version'",
    )
    .bind(check.track)
    .fetch_one(check.db)
    .await
    .unwrap();
    check.wait_for_counts(2).await;
    assert_eq!(check.coverage().await["analyzed"], 2);
    assert_eq!(check.cli_queue("music").await, 1);
    let after = eventually("CLAP backfill", async || {
        sqlx::query_scalar::<_, Value>("SELECT to_jsonb(s) - 'clap_embedding' - 'clap_version' FROM sonic_analysis s
            JOIN entity_files f ON s.file_id=f.file_id WHERE f.entity_id=$1 AND cardinality(clap_embedding)=512")
            .bind(check.track).fetch_optional(check.db).await.unwrap()
    }).await;
    assert_eq!(before, after);
    check.wait_for_counts(3).await;
    assert_eq!(check.coverage().await["analyzed"], 3);
    assert_eq!(check.cli_queue("music").await, 0);
    sqlx::query("WITH forgotten AS (DELETE FROM file_steps d USING entity_files f WHERE d.step='loudness' AND d.file_id=f.file_id AND f.entity_id=$1)
        UPDATE sonic_analysis s SET loudness_lufs=NULL,true_peak_dbtp=NULL FROM entity_files f WHERE s.file_id=f.file_id AND f.entity_id=$1").bind(check.track).execute(check.db).await.unwrap();
    let repair = check
        .service
        .json(&["sonic", "queue", "music", "--retry"])
        .await;
    // Only the track with missing loudness. The silent one waits for another
    // file, and the other two profiles are complete.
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
    check.wait_for_counts(2).await;
    assert_eq!(check.coverage().await["analyzed"], 2);
    check.viewer.request(Method::GET, &route, None, 404).await;
    check.service.cli(&["cron", "run", "sonic_analysis"]).await;
    let worker = check.service.start("worker").await;
    eventually_within(
        Duration::from_secs(45),
        Duration::from_millis(100),
        "reanalyze changed audio",
        async || (check.analyzed_files().await == 3).then_some(()),
    )
    .await;
    check.wait_for_counts(3).await;
    assert_eq!(check.coverage().await["analyzed"], 3);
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
    descriptions(check).await;
}
