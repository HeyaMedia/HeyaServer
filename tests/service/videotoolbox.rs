use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use reqwest::{Method, Url};
use serde_json::{Value, json};
use tokio::{process::Command, time::timeout};

use super::support::{Api, Postgres, Service};

async fn run(program: impl AsRef<Path>, args: &[&str], file: &Path) -> Vec<u8> {
    let output = timeout(
        Duration::from_secs(30),
        Command::new(program.as_ref())
            .kill_on_drop(true)
            .args(args)
            .arg(file)
            .output(),
    )
    .await
    .expect("media command timed out")
    .expect("start media command");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[tokio::test]
#[ignore = "opt-in macOS VideoToolbox hardware check with disposable PostgreSQL"]
async fn videotoolbox_falls_back_after_device_failure() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let temporary = tempfile::tempdir().unwrap();
    let folder = temporary.path();
    let movies = folder.join("Movies");
    fs::create_dir(&movies).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let ffmpeg = std::env::split_paths(&path)
        .map(|p| p.join("ffmpeg"))
        .find(|p| p.is_file())
        .expect("FFmpeg in PATH");
    run(
        &ffmpeg,
        &[
            "-v",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x480:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440",
            "-t",
            "18",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "libx264",
            "-c:a",
            "aac",
        ],
        &movies.join("Test (2024).mp4"),
    )
    .await;
    service
        .cli(&[
            "library",
            "add",
            "movies",
            "movies",
            movies.to_str().unwrap(),
        ])
        .await;
    service.cli(&["library", "scan", "movies"]).await;
    let files = service.json(&["library", "files", "movies"]).await;
    let file = files[0]["id"].as_str().unwrap();
    let credentials = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "movies"]).await;

    // Say what the calibration measured, so that the load of the machine does not decide: the
    // device keeps up, also with one half of the work, and the processor does not. Fail the
    // device after the first real segment.
    let wrapper = folder.join("ffmpeg");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
case " $* " in
    *" -hwaccel videotoolbox "*|*" h264_videotoolbox "*)
        if test -f "$FAILED"; then echo hit >> "$FAILED"; exit 1; fi ;;
esac
case " $* " in
    *" -f null "*)
        case " $* " in
            *" -hwaccel videotoolbox "*|*" h264_videotoolbox "*) measured=0.200 ;;
            *) measured=1.900 ;;
        esac
        "$FFMPEG" "$@" || exit 1
        echo "bench: utime=0.000s stime=0.000s rtime=${measured}s" >&2
        exit 0 ;;
esac
exec "$FFMPEG" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let failed = folder.join("failed");
    let path = std::env::join_paths(
        std::iter::once(folder.to_owned()).chain(std::env::split_paths(&path)),
    )
    .unwrap();
    service.setting("PATH", path.into_string().unwrap());
    service.setting("FFMPEG", ffmpeg.to_str().unwrap());
    service.setting("FAILED", failed.to_str().unwrap());
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &credentials).await;
    let playback = api
        .request(
            Method::POST,
            &format!("/v1/files/{file}/playback"),
            Some(&json!({"max_height": 240})),
            201,
        )
        .await;
    let playlist_path = playback["url"].as_str().unwrap();
    let playlist = String::from_utf8(api.media(playlist_path).await).unwrap();
    let origin = server.url("").parse::<Url>().unwrap();
    let playlist_url = origin.join(playlist_path).unwrap();
    let segments = playlist
        .lines()
        .filter(|line| line.starts_with("segments/"))
        .collect::<Vec<_>>();
    assert!(segments.len() >= 3, "{playlist}");
    let mut failures = String::new();
    for (index, segment) in segments.iter().take(3).enumerate() {
        if index == 1 {
            fs::write(&failed, "").unwrap();
        }
        let address = playlist_url.join(segment).unwrap();
        assert_eq!(address.origin(), origin.origin());
        let request_path = match address.query() {
            Some(query) => format!("{}?{query}", address.path()),
            None => address.path().to_owned(),
        };
        let data = api.media(&request_path).await;
        let sample = folder.join("segment.ts");
        fs::write(&sample, data).unwrap();
        let probe: Value = serde_json::from_slice(
            &run(
                "ffprobe",
                &["-v", "error", "-show_streams", "-of", "json"],
                &sample,
            )
            .await,
        )
        .unwrap();
        assert!(
            probe["streams"]
                .as_array()
                .unwrap()
                .iter()
                .any(|stream| stream["height"] == 240)
        );
        let output = timeout(
            Duration::from_secs(30),
            Command::new(&ffmpeg)
                .kill_on_drop(true)
                .args(["-v", "error", "-xerror", "-i"])
                .arg(&sample)
                .args(["-f", "null", "-"])
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let active = api.get("/v1/admin/playback").await[0].take();
        let expected = if index == 0 { "videotoolbox" } else { "cpu" };
        assert_eq!(active["decoder"], expected, "{active}");
        assert_eq!(active["encoder"], expected, "{active}");
        if index == 1 {
            failures = fs::read_to_string(&failed).unwrap();
            assert!(!failures.is_empty());
            assert!(
                api.get("/v1/admin/hardware").await["cooling_down"]
                    .as_u64()
                    .unwrap()
                    > 0
            );
        } else if index == 2 {
            assert_eq!(fs::read_to_string(&failed).unwrap(), failures);
        }
    }
    let path = format!("/v1/admin/playback/{}", playback["id"].as_str().unwrap());
    api.request(Method::DELETE, &path, None, 204).await;
    server.stop().await;
    db.close().await;
}
