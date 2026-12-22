use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::Duration;

use reqwest::{Method, Url};
use serde_json::{Value, json};
use tokio::process::Command;

use super::play_tracks::ffmpeg;
use super::support::{Api, Postgres, Service, command_output, stdout};

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

async fn capture(program: &str, args: &[&str], disk: Option<&Path>) -> Vec<u8> {
    let mut command = Command::new(program);
    command.args(args);
    if let Some(path) = disk {
        command.arg(path);
    }
    let output = command_output(command, Duration::from_secs(45)).await;
    assert!(
        output.status.success(),
        "{program}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

async fn streams(segment: &[u8]) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("output.ts");
    fs::write(&file, segment).unwrap();
    let raw = capture(
        "ffprobe",
        &["-v", "error", "-show_streams", "-of", "json"],
        Some(&file),
    )
    .await;
    serde_json::from_slice::<Value>(&raw).unwrap()["streams"].take()
}

fn time(stream: &Value) -> f64 {
    text(&stream["start_time"]).parse().unwrap()
}

fn subtitle(root: &Path) -> std::path::PathBuf {
    fn packet(buffer: &mut Vec<u8>, at: u32, kind: u8, payload: &[u8]) {
        buffer.extend_from_slice(b"PG");
        buffer.extend_from_slice(&at.to_be_bytes());
        buffer.extend_from_slice(&at.to_be_bytes());
        buffer.push(kind);
        buffer.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_be_bytes());
        buffer.extend_from_slice(payload);
    }
    let on = 315_000;
    let off = 675_000;
    let mut encoded = Vec::new();
    packet(
        &mut encoded,
        on,
        0x16,
        &[
            2, 128, 1, 104, 16, 0, 0, 128, 0, 0, 1, 0, 1, 0, 0, 0, 64, 0, 64,
        ],
    );
    packet(&mut encoded, on, 0x17, &[1, 0, 0, 64, 0, 64, 0, 160, 0, 30]);
    packet(&mut encoded, on, 0x14, &[0, 0, 1, 235, 128, 128, 255]);
    // One PGS object paints a 160 by 30 rectangle through the seek boundary.
    let raster = [0, 0xc0, 160, 1, 0, 0].repeat(30);
    let mut object = vec![0, 1, 0, 0xc0];
    object.extend_from_slice(&u32::try_from(raster.len() + 4).unwrap().to_be_bytes()[1..]);
    object.extend_from_slice(&[0, 160, 0, 30]);
    object.extend_from_slice(&raster);
    packet(&mut encoded, on, 0x15, &object);
    packet(&mut encoded, on, 0x80, &[]);
    packet(
        &mut encoded,
        off,
        0x16,
        &[2, 128, 1, 104, 16, 0, 1, 0, 0, 0, 0],
    );
    packet(&mut encoded, off, 0x80, &[]);
    let file = root.join("example.sup");
    fs::write(&file, encoded).unwrap();
    file
}

async fn fixtures(root: &Path) -> Vec<(&'static str, Value, &'static str)> {
    let encoders = capture("ffmpeg", &["-hide_banner", "-encoders"], None).await;
    let encoders = String::from_utf8(encoders).unwrap();
    let original = root.join("Original (2024).mp4");
    for (name, pattern) in [
        ("Original (2024).mp4", "testsrc2=s=854x480:r=12:d=14"),
        ("Large (2025).mp4", "color=blue:s=3840x2160:r=12:d=14"),
    ] {
        ffmpeg(
            &[
                "-f",
                "lavfi",
                "-i",
                pattern,
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=14",
                "-c:v",
                "libx264",
                "-threads:v",
                "2",
                "-preset",
                "ultrafast",
                "-g",
                "48",
                "-c:a",
                "aac",
            ],
            &root.join(name),
        )
        .await;
    }
    let srt = root.join("example.srt");
    fs::write(&srt, "1\n00:00:00,000 --> 00:00:02,000\nHello Heya\n").unwrap();
    ffmpeg(
        &[
            "-i",
            original.to_str().unwrap(),
            "-i",
            srt.to_str().unwrap(),
            "-map",
            "0",
            "-map",
            "1",
            "-t",
            "14",
            "-c:v",
            "copy",
            "-c:a",
            "ac3",
            "-c:s",
            "srt",
        ],
        &root.join("Surround (2024).mkv"),
    )
    .await;
    fs::remove_file(srt).unwrap();
    let pgs = subtitle(root);
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=black:s=640x360:r=12:d=12",
            "-itsoffset",
            "3.5",
            "-i",
            pgs.to_str().unwrap(),
            "-c:v",
            "libx264",
            "-threads:v",
            "2",
            "-c:s",
            "copy",
            "-disposition:s:0",
            "forced",
        ],
        &root.join("Bitmap (2024).mkv"),
    )
    .await;
    fs::remove_file(pgs).unwrap();
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=black:s=640x360:r=12:d=15",
            "-c:v",
            "libx264",
            "-threads:v",
            "2",
            "-g",
            "360",
            "-sc_threshold",
            "0",
        ],
        &root.join("Sparse (2024).mkv"),
    )
    .await;
    let mut cases = vec![
        ("Original", json!({"containers":["mkv"]}), "remux"),
        (
            "Surround",
            json!({"containers":["mkv"],"subtitle_stream":2}),
            "convert_audio",
        ),
        (
            "Original",
            json!({"max_height":240,"max_kbps":1000}),
            "transcode",
        ),
        (
            "Large",
            json!({"max_height":1080,"max_kbps":4000}),
            "transcode",
        ),
    ];
    if encoders.contains("libx265 ") {
        for (name, transfer, metadata) in [
            (
                "HDR",
                "smpte2084",
                "hevc_metadata=colour_primaries=9:transfer_characteristics=16:matrix_coefficients=9",
            ),
            (
                "HLG",
                "arib-std-b67",
                "hevc_metadata=colour_primaries=9:transfer_characteristics=18:matrix_coefficients=9",
            ),
        ] {
            encode(
                root,
                name,
                &[
                    "-c:v",
                    "libx265",
                    "-preset",
                    "ultrafast",
                    "-pix_fmt",
                    "yuv420p10le",
                    "-x265-params",
                    "pools=2:frame-threads=2:log-level=error",
                    "-bsf:v",
                    metadata,
                    "-color_primaries",
                    "bt2020",
                    "-colorspace",
                    "bt2020nc",
                    "-color_trc",
                    transfer,
                ],
            )
            .await;
            cases.push((name, json!({"max_height":240}), "transcode"));
        }
    }
    if encoders.contains("libsvtav1 ") {
        encode(
            root,
            "AV1",
            &[
                "-c:v",
                "libsvtav1",
                "-preset",
                "10",
                "-svtav1-params",
                "lp=2",
            ],
        )
        .await;
        cases.push(("AV1", json!({"max_height":240}), "transcode"));
    }
    cases
}

async fn encode(root: &Path, name: &str, options: &[&str]) {
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=640x360:r=12:d=10",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=10",
        "-c:a",
        "aac",
    ];
    args.extend(options);
    ffmpeg(&args, &root.join(format!("{name} (2024).mp4"))).await;
}

struct Player<'a> {
    owner: Api<'a>,
    guest: Api<'a>,
    origin: String,
}

impl Player<'_> {
    async fn post(&self, path: &str, body: &Value, status: u16) -> Value {
        self.owner
            .request(Method::POST, path, Some(body), status)
            .await
    }

    async fn stop(&self, path: &str) {
        self.owner.request(Method::DELETE, path, None, 204).await;
    }

    async fn unavailable(&self, path: &str) {
        self.guest.transfer(Method::GET, path, None, 404).await;
    }

    async fn playlist(&self, path: &str) -> String {
        String::from_utf8(self.guest.media(path).await).unwrap()
    }

    fn relative(&self, parent: &str, child: &str) -> String {
        let base = Url::parse(&format!("{}{parent}", self.origin)).unwrap();
        let next = base.join(child).unwrap();
        assert_eq!(next.origin(), base.origin());
        next.as_str()[self.origin.len()..].to_owned()
    }

    async fn decode(&self, url: &str, start: &str, duration: &str, video_only: bool) {
        let mut command = Command::new("ffmpeg");
        command.args([
            "-nostdin",
            "-v",
            "error",
            "-ss",
            start,
            "-i",
            &format!("{}{url}", self.origin),
        ]);
        if video_only {
            command.args(["-map", "0:v:0", "-an"]);
        }
        command.args(["-t", duration, "-f", "null", "-"]);
        stdout(
            command_output(command, Duration::from_secs(35)).await,
            "seek and decode HLS playback",
            true,
        );
    }
}

fn session(play: &Value) -> String {
    format!("/v1/playback/{}", text(&play["id"]))
}

async fn direct(player: &Player<'_>, other: &Api<'_>, base: &str, source: &Path) {
    let endpoint = format!("{base}/playback");
    let plan = format!("{base}/plan");
    player
        .guest
        .request(Method::POST, &endpoint, Some(&json!({})), 401)
        .await;
    player.post(&plan, &json!({"audio_stream":0}), 422).await;
    let plan = player.post(&plan, &json!({}), 200).await;
    assert_eq!(plan["action"], "direct");
    assert!(rows(&plan["reasons"]).is_empty());
    assert_eq!(plan["output"]["container"], "mp4");
    assert_eq!(plan["output"]["height"], 480);
    let play = player.post(&endpoint, &json!({}), 201).await;
    let path = session(&play);
    let url = text(&play["url"]);
    player.guest.request(Method::GET, &path, None, 401).await;
    other.request(Method::GET, &path, None, 404).await;
    player.owner.request(Method::GET, &path, None, 204).await;
    player.guest.transfer(Method::HEAD, url, None, 200).await;
    assert_eq!(
        player.owner.get("/v1/admin/playback").await[0]["delivered_bytes"],
        0
    );
    assert_eq!(
        player.guest.range(url, "bytes=0-9").await,
        fs::read(source).unwrap()[..10]
    );
    assert_eq!(
        player.owner.get("/v1/admin/playback").await[0]["delivered_bytes"],
        10
    );
    player.stop(&path).await;
    player.owner.request(Method::GET, &path, None, 404).await;
    player.unavailable(url).await;
    assert!(
        player
            .owner
            .media(&format!("{base}/preview?at_ms=6000"))
            .await
            .starts_with(b"\xff\xd8")
    );
}

async fn hls(player: &Player<'_>, base: &str, title: &str, profile: Value, action: &str) {
    let endpoint = format!("{base}/playback");
    let hdr = matches!(title, "HDR" | "HLG");
    if hdr {
        let native = player
            .post(
                &endpoint,
                &json!({"preset":"native","hdr":false,"client_tone_mapping":true}),
                201,
            )
            .await;
        assert_eq!(native["plan"]["action"], "direct");
        assert_eq!(native["plan"]["client_tone_mapping"], true);
        assert_eq!(native["plan"]["tone_map"], false);
        player
            .guest
            .transfer(Method::GET, text(&native["url"]), Some("bytes=0-63"), 206)
            .await;
        player.stop(&session(&native)).await;
        let portable = player
            .post(
                &format!("{base}/plan"),
                &json!({"preset":"portable","client_tone_mapping":true}),
                200,
            )
            .await;
        assert_eq!(portable["client_tone_mapping"], false);
        assert_eq!(portable["tone_map"], true);
    }
    let play = player.post(&endpoint, &profile, 201).await;
    let plan = &play["plan"];
    assert_eq!(plan["action"], action, "{plan}");
    let expected = &plan["output"];
    for (key, value) in [
        ("container", "mpegts"),
        ("video_codec", "h264"),
        ("audio_codec", "aac"),
    ] {
        assert_eq!(expected[key], value);
    }
    if title == "Surround" {
        assert!(
            player
                .playlist(text(&play["subtitle_url"]))
                .await
                .contains("Hello Heya")
        );
    }
    let url = text(&play["url"]);
    let (_, query) = url.split_once('?').unwrap();
    player.unavailable(&format!("{base}/content?{query}")).await;
    let playlist = player.playlist(url).await;
    let parts: Vec<_> = playlist
        .lines()
        .filter(|line| line.starts_with("segments/"))
        .collect();
    assert!(parts.len() >= 3 && playlist.contains("#EXT-X-ENDLIST"));
    let part = player.relative(url, parts[2]);
    let segment = player.guest.media(&part).await;
    let list = streams(&segment).await;
    assert_eq!(
        rows(&list)
            .iter()
            .map(|stream| text(&stream["codec_name"]))
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["h264", "aac"])
    );
    let video = rows(&list)
        .iter()
        .find(|stream| stream["codec_type"] == "video")
        .unwrap();
    assert_eq!(
        video["height"].as_u64().unwrap(),
        profile["max_height"].as_u64().unwrap_or(480)
    );
    if hdr || title == "AV1" {
        assert!(
            rows(&list)
                .iter()
                .all(|stream| (time(stream) - 8.0).abs() < 0.1),
            "{list}"
        );
    }
    if hdr {
        assert_eq!(plan["tone_map"], true);
        assert!(rows(&plan["reasons"]).contains(&json!("bit_depth")));
        assert_eq!(video["pix_fmt"], "yuv420p");
        assert_eq!(video["color_transfer"], "bt709");
    }
    if title == "AV1" {
        assert_eq!(plan["video_codec"], "av1");
    }
    assert_eq!(player.guest.media(&part).await, segment);
    player.decode(url, "5", "4", false).await;
    let status = player.owner.get("/v1/admin/playback").await;
    let row = rows(&status)
        .iter()
        .find(|row| row["id"] == play["id"])
        .unwrap();
    assert_eq!(row["client_name"], "Test player");
    assert_eq!(row["title"], title);
    assert!(row["last_segment_kbps"].as_f64().unwrap() > 0.0);
    assert_eq!(row["plan"]["output"]["height"], video["height"]);
    assert!(row["seeks"].as_u64().unwrap() >= 1);
    assert!(row["delivered_bytes"].as_u64().unwrap() >= segment.len() as u64 * 2);
    let path = session(&play);
    player.owner.request(Method::GET, &path, None, 204).await;
    player
        .stop(&format!("/v1/admin/playback/{}", text(&play["id"])))
        .await;
    player.owner.request(Method::GET, &path, None, 404).await;
    player.unavailable(&part).await;
}

async fn adaptive(player: &Player<'_>, base: &str) {
    let play = player
        .post(
            &format!("{base}/playback"),
            &json!({"preset":"native","max_width":1920,"max_kbps":4000,"adaptive":true}),
            201,
        )
        .await;
    let url = text(&play["url"]);
    let master = player.playlist(url).await;
    assert!(master.contains("#EXT-X-INDEPENDENT-SEGMENTS"));
    assert!(!master.contains("#EXTINF:"));
    let renditions = rows(&play["plan"]["renditions"]);
    assert_eq!(
        renditions
            .iter()
            .map(|r| r["height"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [1080, 720, 480]
    );
    assert!(
        renditions
            .iter()
            .all(|r| r["kbps"].as_u64().unwrap() < 4000)
    );
    let variants: Vec<_> = master
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| player.relative(url, line))
        .collect();
    assert_eq!(variants.len(), renditions.len());
    for line in master
        .lines()
        .filter(|line| line.starts_with("#EXT-X-STREAM-INF"))
    {
        let value = line
            .split_once("BANDWIDTH=")
            .unwrap()
            .1
            .split(',')
            .next()
            .unwrap();
        assert!(value.parse::<u32>().unwrap() <= 4_000_000);
    }
    let mut timelines = Vec::new();
    let mut segments = Vec::new();
    for (path, rendition) in variants.iter().zip(renditions) {
        let playlist = player.playlist(path).await;
        timelines.push(
            playlist
                .lines()
                .filter(|line| line.starts_with("#EXTINF:"))
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        );
        let part = playlist
            .lines()
            .filter(|line| line.starts_with("segments/"))
            .nth(1)
            .unwrap();
        let part = player.relative(path, part);
        let data = player.guest.media(&part).await;
        assert_eq!(player.guest.media(&part).await, data);
        let list = streams(&data).await;
        let video = rows(&list)
            .iter()
            .find(|stream| stream["codec_type"] == "video")
            .unwrap();
        assert_eq!(video["width"], rendition["width"]);
        assert_eq!(video["height"], rendition["height"]);
        assert!((time(video) - 4.0).abs() < 0.1, "{video}");
        segments.push(part);
    }
    assert_eq!(timelines[0], timelines[1]);
    assert_eq!(timelines[1], timelines[2]);
    let last = variants.last().unwrap().rsplit_once('=').unwrap().0;
    player.unavailable(&format!("{last}=3")).await;
    player
        .unavailable(segments.last().unwrap().rsplit_once('&').unwrap().0)
        .await;
    let first = variants[0].split_once('?').unwrap().0;
    player
        .unavailable(&format!("{first}?ticket={}&rendition=0", "0".repeat(64)))
        .await;
    player.decode(url, "4.5", "0.5", true).await;
    player.stop(&session(&play)).await;
    for part in segments {
        player.unavailable(&part).await;
    }
}

async fn bitmap(player: &Player<'_>, base: &str) {
    let plan = player
        .post(
            &format!("{base}/plan"),
            &json!({"preset":"native","forced_subtitles":true}),
            200,
        )
        .await;
    assert_eq!(plan["action"], "direct");
    assert_eq!(plan["subtitle"], 1);
    let play = player
        .post(
            &format!("{base}/playback"),
            &json!({"forced_subtitles":true}),
            201,
        )
        .await;
    assert_eq!(play["plan"]["burn_subtitle"], true);
    assert_eq!(play["plan"]["subtitle"], 1);
    assert!(play["subtitle_url"].is_null());
    let url = text(&play["url"]);
    player
        .unavailable(&url.replace("/index.m3u8?", "/subtitles.vtt?"))
        .await;
    let playlist = player.playlist(url).await;
    let part = playlist
        .lines()
        .find(|line| line.starts_with("segments/1.ts"))
        .unwrap();
    let segment = player.guest.media(&player.relative(url, part)).await;
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("bitmap.ts");
    fs::write(&file, segment).unwrap();
    for (position, bright) in [("1", true), ("3.8", false)] {
        let raster = capture(
            "ffmpeg",
            &[
                "-nostdin",
                "-v",
                "error",
                "-i",
                file.to_str().unwrap(),
                "-ss",
                position,
                "-frames:v",
                "1",
                "-vf",
                "crop=8:8:80:74,format=gray",
                "-f",
                "rawvideo",
                "pipe:1",
            ],
            None,
        )
        .await;
        assert_eq!(raster.len(), 64);
        assert_eq!(
            raster.iter().copied().map(u32::from).sum::<u32>() > 200 * 64,
            bright
        );
    }
    player.stop(&session(&play)).await;
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn playback_hls_delivery_and_seeking() {
    let pg = Postgres::start().await;
    let (url, _) = pg.database("backend").await;
    let service = Service::new(url);
    let directory = tempfile::tempdir().unwrap();
    let media = directory.path();
    let cases = fixtures(media).await;
    service.cli(&["migrate"]).await;
    service
        .cli(&["library", "add", "test", "movies", media.to_str().unwrap()])
        .await;
    service.cli(&["library", "scan", "test"]).await;
    let files = service.json(&["library", "files", "test"]).await;
    let files: BTreeMap<_, _> = rows(&files)
        .iter()
        .filter(|row| row["class"] == "primary")
        .map(|row| {
            let title = text(&row["path"]).split_whitespace().next().unwrap();
            (title, format!("/v1/files/{}", text(&row["id"])))
        })
        .collect();
    let mut credentials = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "test"]).await;
    let server = service.start("serve").await;
    credentials["client_name"] = json!("Test player");
    let player = Player {
        owner: Api::login(&service, &server, &credentials).await,
        guest: Api::public(&service, &server),
        origin: server.url(""),
    };
    credentials["client_name"] = json!("Second player");
    let other = Api::login(&service, &server, &credentials).await;
    direct(
        &player,
        &other,
        &files["Original"],
        &media.join("Original (2024).mp4"),
    )
    .await;
    for (title, profile, action) in cases {
        hls(&player, &files[title], title, profile, action).await;
    }
    adaptive(&player, &files["Large"]).await;
    bitmap(&player, &files["Bitmap"]).await;
    let sparse = &files["Sparse"];
    assert_eq!(
        player
            .post(&format!("{sparse}/plan"), &json!({"adaptive":true}), 200)
            .await["action"],
        "remux"
    );
    let fallback = player
        .post(
            &format!("{sparse}/playback"),
            &json!({"adaptive":true}),
            201,
        )
        .await;
    assert_eq!(fallback["plan"]["action"], "transcode");
    assert!(rows(&fallback["plan"]["reasons"]).contains(&json!("keyframe_spacing")));
    assert_eq!(rows(&fallback["plan"]["renditions"]).len(), 2);
    player.stop(&session(&fallback)).await;
    if let Some(hdr) = files.get("HDR") {
        let path = format!("{hdr}/plan");
        assert_eq!(
            player
                .post(&path, &json!({"preset":"native","hdr":true}), 200)
                .await["action"],
            "direct"
        );
        let mapped = player
            .post(
                &path,
                &json!({"preset":"native","hdr":true,"max_height":240}),
                200,
            )
            .await;
        assert_eq!(mapped["action"], "transcode");
        assert_eq!(mapped["tone_map"], true);
    }
    assert!(rows(&player.owner.get("/v1/admin/playback").await).is_empty());
    let diagnostics = player.owner.get("/v1/admin/hardware").await;
    let benchmarks = diagnostics["benchmarks"].as_object().unwrap();
    assert!(benchmarks.len() >= 2);
    assert!(
        diagnostics["active"]
            .as_object()
            .unwrap()
            .values()
            .all(|value| value == false)
    );
    assert!(
        benchmarks
            .values()
            .flat_map(rows)
            .any(|row| row["usable"] == true)
    );
    server.stop().await;
}
