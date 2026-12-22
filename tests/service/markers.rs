use std::collections::BTreeMap;
use std::f64::consts::TAU;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};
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
    let items = service.json(&["library", "items", "shows"]).await;
    let episodes: BTreeMap<_, _> = items
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["kind"] == "episode")
        .map(|row| {
            (
                row["number"].as_u64().unwrap(),
                row["id"].as_str().unwrap().to_owned(),
            )
        })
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
    let signatures: i64 = sqlx::query_scalar("SELECT count(*) FROM episode_signature")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(signatures, 3);
    worker.stop().await;
    server.stop().await;
}
