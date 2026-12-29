//! Pieces of a converted film, joined as a player joins them.
use std::{fs, path::Path, time::Duration};

use reqwest::{Method, Url};
use serde_json::{Value, json};
use tokio::process::Command;

use super::support::{Api, Postgres, Service, command_output};

/// Every picture is one gray, which counts from 0 to 19, and the sound a sine.
async fn film(path: &Path, rate: &str, seconds: u32, keyframes: &str, sound: &[&str]) {
    let picture = format!(
        "color=black:s=16x16:r={rate},format=gray,geq=lum='20+10*mod(N,20)',\
         scale=640:360:flags=neighbor:in_range=tv:out_range=tv,format=yuv420p"
    );
    let length = seconds.to_string();
    let mut args = vec![
        "-nostdin", "-v", "error", "-f", "lavfi", "-i", &picture, "-f", "lavfi", "-i",
    ];
    args.extend(["sine=frequency=440:sample_rate=48000", "-t", &length]);
    args.extend(["-ac", "2", "-c:v", "libx264", "-preset", "ultrafast"]);
    args.extend(["-g", keyframes, "-bf", "2", "-strict", "-2", "-c:a"]);
    args.extend(sound);
    args.push(path.to_str().unwrap());
    run("ffmpeg", &args).await;
}

async fn run(program: &str, args: &[&str]) -> Vec<u8> {
    let mut command = Command::new(program);
    command.args(args);
    let output = command_output(command, Duration::from_secs(180)).await;
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{program}: {said}");
    output.stdout
}

/// Times of a stream's packets, in 1/90000 of a second and in playing order.
async fn times(file: &str, stream: &str) -> Vec<i64> {
    let show = ["-show_entries", "packet=pts", "-of", "csv=p=0", file];
    let args = [&["-v", "error", "-select_streams", stream], &show[..]].concat();
    let text = String::from_utf8(run("ffprobe", &args).await).unwrap();
    let mut times: Vec<i64> = text
        .split_whitespace()
        .map(|line| line.trim_matches(',').parse().unwrap())
        .collect();
    if stream == "v" {
        times.sort_unstable();
    } else {
        assert!(times.is_sorted());
    }
    times
}

/// How a stream may step from one packet to the next.
type Steps = std::ops::RangeInclusive<i64>;

async fn check(what: &str, stream: &[u8], rate: f64, sound: Steps) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("joined.ts");
    fs::write(&path, stream).unwrap();
    let file = path.to_str().unwrap();
    let (video, audio) = (times(file, "v").await, times(file, "a").await);
    let picture = 90_000.0 / rate;
    for (name, times, steps) in [
        ("picture", &video, picture as i64 - 91..=picture as i64 + 92),
        ("sound", &audio, sound),
    ] {
        for pair in times.windows(2) {
            let step = pair[1] - pair[0];
            assert!(steps.contains(&step), "{what}: {name} {pair:?}");
        }
    }
    let apart = |a: i64, b: i64| (a - b).abs() as f64 / 90_000.0;
    let begins = apart(video[0], audio[0]);
    assert!(begins < 0.045, "{what}: begins {begins}");

    let base = ["-v", "error", "-i", file, "-map"];
    let gray = [&base[..], &["0:v", "-vf", "scale=1:1,format=gray"]].concat();
    let raw = ["-fps_mode", "passthrough", "-f", "rawvideo", "pipe:1"];
    let gray = run("ffmpeg", &[&gray[..], &raw].concat()).await;
    assert_eq!(gray.len(), video.len(), "{what}");
    let number = |luma: u8| (f64::from(luma.saturating_sub(20)) / 10.0).round() as u32 % 20;
    // The filter that makes one pixel can stretch the range.
    let exact = |luma: u8| number(((f64::from(luma) * 219.0 / 255.0) + 16.0).round() as u8);
    let counts = |read: &dyn Fn(u8) -> u32| {
        gray.windows(2)
            .all(|pair| (read(pair[0]) + 1) % 20 == read(pair[1]))
    };
    assert!(counts(&number) || counts(&exact), "{what}: {gray:?}");

    let sound = [&base[..], &["0:a", "-ac", "1", "-f", "f32le", "pipe:1"]].concat();
    let sound = run("ffmpeg", &sound).await;
    let samples: Vec<f32> = sound
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| f32::from_le_bytes(*bytes).abs())
        .collect();
    let inner = &samples[2048..samples.len() - 4096];
    let peaks = inner
        .chunks(240)
        .map(|part| part.iter().copied().fold(0.0, f32::max));
    let (quiet, loud) = peaks.fold((f32::MAX, 0.0_f32), |(a, b), peak| {
        (a.min(peak), b.max(peak))
    });
    assert!(quiet > 0.8 * loud, "{what}: {quiet} beside {loud}");
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn nobody_hears_or_sees_where_pieces_join() {
    let pg = Postgres::start().await;
    let (url, _db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let media = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    let low = json!({"max_height": 240, "max_kbps": 900});
    let copied = json!({"max_height": 240, "passthrough": ["ac3"]});
    let picture = json!({"containers": ["mkv"]});
    let other = json!({"containers": ["mp4"]});
    let aac: Steps = 1919..=1921;
    let ac3: Steps = 2790..=2970;
    let ten_kbps = ["aac", "-b:a", "96k"];
    let cases = [
        // Twenty minutes, where a small error for each piece would add up.
        (
            "Long",
            "mkv",
            "24000/1001",
            1200,
            "250",
            &ten_kbps[..],
            &low,
            "transcode",
            &aac,
        ),
        // A recording: no index, and keyframes far apart.
        (
            "Recording",
            "ts",
            "25",
            22,
            "250",
            &["aac"],
            &low,
            "transcode",
            &aac,
        ),
        (
            "Fast",
            "mkv",
            "60",
            14,
            "250",
            &["dca", "-ar", "48000"],
            &low,
            "transcode",
            &aac,
        ),
        (
            "Music",
            "mp4",
            "25",
            14,
            "250",
            &["aac", "-ar", "44100"],
            &low,
            "transcode",
            &aac,
        ),
        (
            "Surround",
            "mp4",
            "30000/1001",
            14,
            "250",
            &["ac3"],
            &copied,
            "transcode",
            &ac3,
        ),
        (
            "Sound",
            "mkv",
            "24000/1001",
            22,
            "48",
            &["ac3"],
            &picture,
            "convert_audio",
            &aac,
        ),
        (
            "Copy",
            "mkv",
            "24000/1001",
            22,
            "48",
            &["aac"],
            &other,
            "remux",
            &(1800..=2040),
        ),
    ];
    for (name, kind, rate, seconds, keyframes, sound, ..) in &cases {
        let path = media.path().join(format!("{name} (2024).{kind}"));
        film(&path, rate, *seconds, keyframes, sound).await;
    }
    service.cli(&["migrate"]).await;
    let root = media.path().to_str().unwrap();
    let add = ["library", "add", "movies", "movies", root];
    service.cli(&add).await;
    service.cli(&["library", "scan", "movies"]).await;
    let files = service.json(&["library", "files", "movies"]).await;
    let credentials = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "movies"]).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &credentials).await;

    for (name, _, rate, _, _, _, profile, action, sound) in &cases {
        let file = files.as_array().unwrap().iter().find(|file| {
            let path = file["path"].as_str().unwrap();
            path.contains(&format!("{name} (2024)"))
        });
        let id = file.unwrap()["id"].as_str().unwrap();
        let path = format!("/v1/files/{id}/playback");
        let play = api.request(Method::POST, &path, Some(profile), 201).await;
        assert_eq!(&play["plan"]["action"], action, "{name}: {}", play["plan"]);
        let copies = play["plan"]["copy_audio"] == true;
        assert_eq!(copies, *name == "Surround" || *name == "Copy", "{name}");
        let index = play["url"].as_str().unwrap();
        let playlist = String::from_utf8(api.media(index).await).unwrap();
        assert!(!playlist.contains("DISCONTINUITY"), "{playlist}");
        let base = Url::parse("http://heya.test").unwrap();
        let base = base.join(index).unwrap();
        let parts: Vec<String> = playlist
            .lines()
            .filter(|line| line.starts_with("segments/"))
            .map(|line| {
                let part = base.join(line).unwrap();
                format!("{}?{}", part.path(), part.query().unwrap())
            })
            .collect();
        let rate = rate.split_once('/').map_or_else(
            || rate.parse().unwrap(),
            |(a, b)| a.parse::<f64>().unwrap() / b.parse::<f64>().unwrap(),
        );
        let last = parts.len();
        let runs = if last > 100 {
            vec![0..3, 150..153, last - 3..last]
        } else {
            std::iter::once(0..last).collect()
        };
        for run in runs {
            let mut joined = Vec::new();
            for part in &parts[run.clone()] {
                joined.extend(api.media(part).await);
            }
            check(&format!("{name} {run:?}"), &joined, rate, (*sound).clone()).await;
        }
        let ended = format!("/v1/playback/{}", play["id"].as_str().unwrap());
        let none: Option<&Value> = None;
        api.request(Method::DELETE, &ended, none, 204).await;
    }
    server.stop().await;
}
