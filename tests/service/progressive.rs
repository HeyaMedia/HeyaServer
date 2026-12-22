use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use reqwest::{Client, Method, header};
use serde_json::{Value, json};
use tokio::process::Command;

use super::play_tracks::{ffmpeg, fixture, selected, start};
use super::support::{Api, Postgres, Service, command_output, stdout};

fn web() -> Value {
    json!({"preset":"portable","hls":false,"fragmented_mp4":true,"adaptive":false,"max_channels":2,
        "containers":["mp4","webm"],"video_codecs":["h264","vp9"],"audio_codecs":["aac","mp3","opus"],"subtitle_codecs":[]})
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

async fn generate(root: &Path) {
    fixture(root).await;
    // One GOP spans the color cut, which exposes inaccurate seeks.
    let subtitle = root.join("input.srt");
    fs::write(&subtitle,"1\n00:00:00,000 --> 00:00:01,000\nPast\n\n2\n00:00:02,000 --> 00:00:05,000\nDuring\n\n3\n00:00:06,000 --> 00:00:07,000\nAfter\n").unwrap();
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=red:s=320x180:r=24:d=3",
            "-f",
            "lavfi",
            "-i",
            "color=blue:s=320x180:r=24:d=5",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:d=8",
            "-i",
            subtitle.to_str().unwrap(),
            "-filter_complex",
            "[0:v][1:v]concat=n=2:v=1:a=0[v]",
            "-map",
            "[v]",
            "-map",
            "2:a",
            "-map",
            "3:s",
            "-c:v",
            "libx264",
            "-threads",
            "2",
            "-g",
            "192",
            "-sc_threshold",
            "0",
            "-c:a",
            "aac",
            "-c:s",
            "srt",
        ],
        &root.join("Color Cut (2024).mkv"),
    )
    .await;
    fs::remove_file(subtitle).unwrap();
}

struct Browser<'a> {
    api: Api<'a>,
    guest: Api<'a>,
    http: Client,
    base: String,
}

impl Browser<'_> {
    async fn revoked(&self, path: &str) {
        self.guest.request(Method::GET, path, None, 404).await;
    }

    async fn renew(&self, playback: &Value) -> Value {
        self.api
            .request(
                Method::POST,
                &format!("/v1/play/{}/renew", text(&playback["id"])),
                Some(&json!({"part_position_ms":3500})),
                201,
            )
            .await
    }

    async fn stop(&self, playback: &Value) {
        self.api
            .request(
                Method::DELETE,
                &format!("/v1/playback/{}", text(&playback["id"])),
                None,
                204,
            )
            .await;
    }

    async fn verify_video(&self, playback: &Value, color: Option<usize>) {
        let plan = &playback["plan"];
        assert_eq!(plan["output"]["container"], "fmp4");
        assert!(plan["renditions"].as_array().is_none_or(Vec::is_empty));
        let url = text(&playback["url"]);
        assert!(url.starts_with(&format!(
            "/v1/playback/{}/stream.mp4?ticket=",
            text(&playback["id"])
        )));
        let destination = format!("{}{url}", self.base);
        let head = self.http.head(&destination).send().await.unwrap();
        assert_eq!(head.status(), 200);
        assert_eq!(head.headers()[header::CONTENT_TYPE], "video/mp4");
        assert_eq!(head.headers()[header::ACCEPT_RANGES], "none");
        let response = self
            .http
            .get(destination)
            .header(header::RANGE, "bytes=0-")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert!(!response.headers().contains_key(header::CONTENT_RANGE));
        assert!(!response.headers().contains_key(header::CONTENT_LENGTH));
        let data = response.bytes().await.unwrap();
        assert_eq!(&data[4..8], b"ftyp");
        assert!(data.windows(4).filter(|window| *window == b"moof").count() >= 2);
        assert!(data.windows(4).any(|window| window == b"mdat"));
        let folder = tempfile::tempdir().unwrap();
        let clip = folder.path().join("output.mp4");
        fs::write(&clip, data).unwrap();
        let mut probe = Command::new("ffprobe");
        probe
            .args(["-v", "error", "-show_streams", "-of", "json"])
            .arg(&clip);
        let output = stdout(
            command_output(probe, Duration::from_secs(20)).await,
            "probe generated fragmented MP4",
            true,
        );
        let result: Value = serde_json::from_str(&output).unwrap();
        let streams = result["streams"].as_array().unwrap();
        for (stream, codec) in streams.iter().zip(["h264", "aac"]) {
            assert_eq!(stream["codec_name"], codec);
            assert!(text(&stream["start_time"]).parse::<f64>().unwrap() < 0.2);
        }
        assert!(!streams.is_empty());
        if let Some(channel) = color {
            let mut decode = Command::new("ffmpeg");
            decode
                .args(["-nostdin", "-v", "error", "-i"])
                .arg(clip)
                .args([
                    "-frames:v",
                    "1",
                    "-vf",
                    "scale=1:1",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "rgb24",
                    "pipe:1",
                ]);
            let frame = command_output(decode, Duration::from_secs(20)).await;
            assert!(frame.status.success());
            assert!(frame.stdout[channel] > 200, "{:?}", frame.stdout);
        }
        for wrong in ["index.m3u8", "segments/0.ts"] {
            self.revoked(&url.replace("stream.mp4", wrong)).await;
        }
    }
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn progressive_browser_playback_and_seeking() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let movies = folder.path().join("movies");
    fs::create_dir(&movies).unwrap();
    generate(&movies).await;
    service
        .cli(&["library", "add", "web", "movies", movies.to_str().unwrap()])
        .await;
    service.cli(&["library", "scan", "web"]).await;
    let items = sqlx::query_as::<_, (String, uuid::Uuid)>("SELECT title,id FROM entities")
        .fetch_all(&db)
        .await
        .unwrap()
        .into_iter()
        .map(|(title, id)| (title, json!(id)))
        .collect::<std::collections::BTreeMap<_, _>>();
    let creds = service.account("browser", "web").await;
    let running = service.start("serve").await;
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    let browser = Browser {
        api: Api::login(&service, &running, &creds).await,
        guest: Api::public(&service, &running),
        http: client.clone(),
        base: running.url(""),
    };
    let direct = start(
        &browser.api,
        &items["Multilingual"],
        web(),
        json!({"subtitle_track":-1}),
    )
    .await;
    assert_eq!(direct["playback"]["plan"]["action"], "direct");
    let alternate = direct["audio_tracks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["default"] == false)
        .unwrap();
    let changed = start(
        &browser.api,
        &items["Multilingual"],
        web(),
        json!({"audio_track":alternate["id"]}),
    )
    .await;
    assert_eq!(
        selected(&changed, "audio_tracks").unwrap()["id"],
        alternate["id"]
    );
    browser.verify_video(&changed["playback"], None).await;
    cut_and_cues(&browser, &items["Color Cut"]).await;

    let mut overlay = web();
    overlay["subtitle_delivery"] = json!("cues");
    let bitmap = start(
        &browser.api,
        &items["Bitmap"],
        overlay,
        json!({"subtitle_track":1}),
    )
    .await;
    assert_eq!(bitmap["playback"]["plan"]["burn_subtitle"], true);
    assert!(bitmap["playback"]["subtitle_url"].is_null());
    browser.verify_video(&bitmap["playback"], None).await;
    let receiver = start(&browser.api, &items["Receiver"], web(), json!({})).await;
    assert_eq!(receiver["playback"]["plan"]["action"], "convert_audio");
    browser.verify_video(&receiver["playback"], None).await;
    running.stop().await;
    revoked_transfer(
        &mut service,
        folder.path(),
        &creds,
        &items["Color Cut"],
        client,
    )
    .await;
}

async fn cut_and_cues(browser: &Browser<'_>, cut: &Value) {
    let initial =
        start(&browser.api, cut, web(), json!({"subtitle_track":2})).await["playback"].take();
    assert_eq!(initial["plan"]["action"], "remux");
    assert_eq!(initial["plan"]["stream_start_ms"], 0);
    browser.verify_video(&initial, Some(0)).await;
    let early = browser.guest.media(text(&initial["subtitle_url"])).await;
    assert!(std::str::from_utf8(&early).unwrap().contains("Past"));
    let renewed = browser.renew(&initial).await;
    let after = &renewed["playback"];
    assert_eq!(after["plan"]["stream_start_ms"], 3500);
    assert_eq!(renewed["part_position_ms"], 3500);
    assert_eq!(after["plan"]["action"], "transcode");
    browser.revoked(text(&initial["url"])).await;
    browser.verify_video(after, Some(2)).await;
    let cues = browser.guest.media(text(&after["subtitle_url"])).await;
    let cues = std::str::from_utf8(&cues).unwrap();
    assert!(!cues.contains("Past"));
    assert!(cues.contains("00:00:00.000 --> 00:00:01.500"));
    assert!(cues.contains("00:00:02.500"));
    let mut overlay = web();
    overlay["subtitle_delivery"] = json!("cues");
    let original =
        start(&browser.api, cut, overlay, json!({"subtitle_track":2})).await["playback"].take();
    assert_eq!(original["plan"]["subtitle_delivery"], "cues");
    assert_eq!(original["plan"]["action"], "remux");
    let subtitle = text(&original["subtitle_url"]);
    assert!(subtitle.contains("/subtitles.json?"));
    browser.revoked(&subtitle.replace(".json?", ".vtt?")).await;
    browser
        .revoked(&text(&after["subtitle_url"]).replace(".vtt?", ".json?"))
        .await;
    let original_cues = browser.guest.get(subtitle).await;
    let replacement = browser.renew(&original).await["playback"].take();
    browser.revoked(subtitle).await;
    let subtitle = text(&replacement["subtitle_url"]);
    assert_eq!(original_cues, browser.guest.get(subtitle).await);
    let cues = original_cues.as_array().unwrap();
    assert_eq!(
        cues.iter()
            .map(|cue| text(&cue["text"]))
            .collect::<Vec<_>>(),
        ["Past", "During", "After"]
    );
    assert!(
        cues[1]["start_ms"].as_u64().unwrap() < 3500 && cues[1]["end_ms"].as_u64().unwrap() > 3500
    );
    assert!(cues[2]["start_ms"].as_u64().unwrap() >= 6000);
    browser.stop(&replacement).await;
    browser.revoked(subtitle).await;
    let (route, _) = text(&initial["url"]).split_once('?').unwrap();
    browser
        .revoked(&format!("{route}?ticket={}", "0".repeat(64)))
        .await;
    browser.stop(after).await;
    browser.revoked(text(&after["url"])).await;
}

async fn revoked_transfer(
    service: &mut Service,
    root: &Path,
    creds: &Value,
    item: &Value,
    http: Client,
) {
    let tools = root.join("tools");
    fs::create_dir(&tools).unwrap();
    let path = std::env::var_os("PATH").expect("PATH contains FFmpeg");
    let executable = std::env::split_paths(&path)
        .map(|p| p.join("ffmpeg"))
        .find(|p| p.is_file())
        .unwrap()
        .canonicalize()
        .unwrap();
    let wrapper = tools.join("ffmpeg");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
case " $* " in
    *' -movflags '*)
        left=$#
        inserted=false
        while [ "$left" -gt 0 ]; do
            arg=$1
            shift
            if [ "$arg" = -i ] && [ "$inserted" = false ]; then
                set -- "$@" -re
                inserted=true
            fi
            set -- "$@" "$arg"
            left=$((left - 1))
        done
        ;;
esac
exec "$HEYA_TEST_REAL_FFMPEG" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    service.setting("HEYA_TEST_REAL_FFMPEG", executable.to_str().unwrap());
    service.setting(
        "PATH",
        std::env::join_paths(std::iter::once(tools).chain(std::env::split_paths(&path)))
            .unwrap()
            .into_string()
            .unwrap(),
    );
    let running = service.start("serve").await;
    let browser = Browser {
        api: Api::login(service, &running, creds).await,
        guest: Api::public(service, &running),
        http,
        base: running.url(""),
    };
    let playback = start(&browser.api, item, web(), json!({})).await["playback"].take();
    let mut stream = browser
        .http
        .get(running.url(text(&playback["url"])))
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), 200);
    let mut bytes = Vec::new();
    while bytes.len() < 8 {
        bytes.extend_from_slice(&stream.chunk().await.unwrap().expect("MP4 header"));
    }
    assert_eq!(&bytes[4..8], b"ftyp");
    let prior = bytes.len();
    browser.stop(&playback).await;
    while let Ok(Some(chunk)) = stream.chunk().await {
        bytes.extend_from_slice(&chunk);
    }
    assert!(
        bytes[prior..]
            .windows(4)
            .filter(|window| *window == b"moof")
            .count()
            < 5
    );
    running.stop().await;
}
