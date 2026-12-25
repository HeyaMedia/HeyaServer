use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::{Method, Url};
use serde_json::{Value, json};
use tokio::process::Command;
use uuid::Uuid;

use super::support::{Api, Postgres, Service, command_output, stdout};

pub(super) async fn ffmpeg(args: &[&str], file: &Path) {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-nostdin", "-v", "error"])
        .args(args)
        .arg(file);
    stdout(
        command_output(command, Duration::from_secs(30)).await,
        "generate tracks fixture",
        true,
    );
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}

pub(super) async fn fixture(root: &Path) -> PathBuf {
    let scratch = tempfile::tempdir().unwrap();
    let media = scratch.path().join("source.mp4");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x480:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "14",
            "-c:v",
            "libx264",
            "-c:a",
            "aac",
        ],
        &media,
    )
    .await;
    let subtitle = scratch.path().join("English.srt");
    fs::write(
        &subtitle,
        "1\n00:00:00,000 --> 00:00:03,000\nEmbedded English\n",
    )
    .unwrap();
    ffmpeg(
        &[
            "-i",
            path(&media),
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=330:sample_rate=48000:duration=14",
            "-i",
            path(&subtitle),
            "-map",
            "0:v:0",
            "-map",
            "0:a:0",
            "-map",
            "1:a:0",
            "-map",
            "2:s:0",
            "-t",
            "14",
            "-c:v",
            "copy",
            "-c:a",
            "aac",
            "-c:s",
            "mov_text",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:1",
            "language=dan",
            "-metadata:s:s:0",
            "language=eng",
            "-disposition:a:0",
            "default",
            "-disposition:a:1",
            "0",
        ],
        &root.join("Multilingual (2024).mp4"),
    )
    .await;
    let external = root.join("Multilingual (2024).da.forced.srt");
    fs::write(
        &external,
        "1\n00:00:01,000 --> 00:00:03,000\nExternal Danish\n",
    )
    .unwrap();
    fs::write(
        root.join("Unrelated.srt"),
        "1\n00:00:00,000 --> 00:00:03,000\nPrivate unrelated cue\n",
    )
    .unwrap();
    let sup = scratch.path().join("example.sup");
    fs::write(&sup, bitmap_cue()).unwrap();
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=black:s=640x360:r=12:d=12",
            "-itsoffset",
            "3.5",
            "-i",
            path(&sup),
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
    ffmpeg(
        &[
            "-i",
            path(&media),
            "-f",
            "lavfi",
            "-i",
            "anullsrc=channel_layout=5.1:sample_rate=48000",
            "-t",
            "14",
            "-map",
            "0:v:0",
            "-map",
            "1:a",
            "-c:v",
            "copy",
            "-c:a",
            "ac3",
        ],
        &root.join("Receiver (2024).mkv"),
    )
    .await;
    external
}

fn bitmap_cue() -> Vec<u8> {
    fn packet(result: &mut Vec<u8>, at: u32, kind: u8, payload: &[u8]) {
        result.extend_from_slice(b"PG");
        result.extend_from_slice(&at.to_be_bytes());
        result.extend_from_slice(&at.to_be_bytes());
        result.push(kind);
        result.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_be_bytes());
        result.extend_from_slice(payload);
    }
    fn composition(number: u16, state: u8, objects: &[u8]) -> Vec<u8> {
        let mut result = Vec::new();
        result.extend_from_slice(&640_u16.to_be_bytes());
        result.extend_from_slice(&360_u16.to_be_bytes());
        result.push(0x10);
        result.extend_from_slice(&number.to_be_bytes());
        result.extend_from_slice(&[state, 0, 0]);
        result.extend_from_slice(objects);
        result
    }
    // The synthetic 160 × 30 cue spans the four-second segment boundary.
    let (on, off) = (315_000, 675_000);
    let window = [1, 0, 0, 64, 0, 64, 0, 160, 0, 30];
    let refs = [1, 0, 1, 0, 0, 0, 64, 0, 64];
    let palette = [0, 0, 1, 235, 128, 128, 255];
    let raster = [0, 0xC0, 160, 1, 0, 0].repeat(30);
    let mut object = vec![0, 1, 0, 0xC0];
    let length = u32::try_from(raster.len() + 4).unwrap().to_be_bytes();
    object.extend_from_slice(&length[1..]);
    object.extend_from_slice(&[0, 160, 0, 30]);
    object.extend(raster);
    let mut result = Vec::new();
    for (time, kind, payload) in [
        (on, 0x16, composition(0, 0x80, &refs).as_slice()),
        (on, 0x17, &window),
        (on, 0x14, &palette),
        (on, 0x15, &object),
        (on, 0x80, &[]),
        (off, 0x16, composition(1, 0, &[0]).as_slice()),
        (off, 0x80, &[]),
    ] {
        packet(&mut result, time, kind, payload);
    }
    result
}

pub(super) async fn start(api: &Api<'_>, item: &Value, profile: Value, tracks: Value) -> Value {
    let mut body = json!({"item":item,"intent":"start","profile":profile});
    body.as_object_mut()
        .unwrap()
        .extend(tracks.as_object().unwrap().clone());
    api.request(Method::POST, "/v1/play", Some(&body), 201)
        .await
}

pub(super) fn selected<'a>(play: &'a Value, field: &str) -> Option<&'a Value> {
    let tracks = play[field]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["selected"] == true)
        .collect::<Vec<_>>();
    assert!(tracks.len() <= 1, "{tracks:?}");
    tracks.first().copied()
}

fn string(value: &Value) -> &str {
    value.as_str().unwrap()
}

async fn segment(guest: &Api<'_>, playback: &Value) -> Vec<Value> {
    let next = |from: &str, line: &str| {
        let url = Url::parse("http://127.0.0.1")
            .unwrap()
            .join(from)
            .unwrap()
            .join(line)
            .unwrap();
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        url.query().map_or_else(
            || url.path().to_owned(),
            |query| format!("{}?{query}", url.path()),
        )
    };
    let read = async |path: &str| String::from_utf8(guest.media(path).await).unwrap();
    let mut path = string(&playback["url"]).to_owned();
    let mut playlist = read(&path).await;
    // Copied video has a playlist before the one of its segments.
    if let Some(line) = playlist.lines().find(|line| line.starts_with("index.m3u8")) {
        path = next(&path, line);
        playlist = read(&path).await;
    }
    let mut data = Vec::new();
    // Segments in MP4 need the part that describes them.
    if let Some(init) = playlist
        .lines()
        .find_map(|line| line.strip_prefix("#EXT-X-MAP:URI=\"")?.strip_suffix('"'))
    {
        data = guest.media(&next(&path, init)).await;
    }
    let line = playlist
        .lines()
        .find(|line| line.starts_with("segments/"))
        .unwrap();
    data.extend(guest.media(&next(&path, line)).await);
    let scratch = tempfile::tempdir().unwrap();
    let file = scratch.path().join("segment.ts");
    fs::write(&file, data).unwrap();
    let mut probe = Command::new("ffprobe");
    probe
        .args(["-v", "error", "-show_streams", "-of", "json", "-i"])
        .arg(file);
    let content = stdout(
        command_output(probe, Duration::from_secs(20)).await,
        "inspect HLS segment",
        true,
    );
    serde_json::from_str::<Value>(&content).unwrap()["streams"]
        .as_array()
        .unwrap()
        .clone()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn playback_track_preferences_and_delivery() {
    let pg = Postgres::start().await;
    let (url, _db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let temporary = tempfile::tempdir().unwrap();
    let external = fixture(temporary.path()).await;
    service
        .cli(&[
            "library",
            "add",
            "track-fixture",
            "movies",
            path(temporary.path()),
        ])
        .await;
    let report = service.json(&["library", "scan", "track-fixture"]).await;
    assert_eq!(report["identified"], 3, "{report}");
    assert_eq!(report["invalid_media"], 0, "{report}");
    let items = service.json(&["library", "items", "track-fixture"]).await;
    let items = items
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (string(&row["title"]), &row["id"]))
        .collect::<BTreeMap<_, _>>();
    let credentials = service.account("tracks-viewer", "track-fixture").await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &credentials).await;
    let guest = Api::public(&service, &server);
    let codes = api.get("/v1/languages").await;
    for (track, code, label) in [
        ("audio", "original", "Original"),
        ("subtitles", "dan", "Danish"),
        ("subtitles", "forced", "Forced"),
    ] {
        assert!(
            codes[track]
                .as_array()
                .unwrap()
                .contains(&json!({"code":code,"label":label}))
        );
    }
    let preferences = "/v1/profile/preferences";
    let prefs = json!({"audioLanguage":"Danish","subtitles":"eng"});
    api.request(
        Method::PATCH,
        preferences,
        Some(&json!({"revision":"0","set":prefs})),
        200,
    )
    .await;
    let multi = items["Multilingual"];
    let native = json!({"preset":"native","hdr":false});
    let first = start(&api, multi, native.clone(), json!({})).await;
    let audio = selected(&first, "audio_tracks").unwrap();
    assert_eq!(audio["language"], "dan");
    let eng = selected(&first, "subtitle_tracks").unwrap();
    assert_eq!(eng["language"], "eng");
    assert_eq!(eng["external"], false);
    let library = api.get("/v1/libraries").await[0]["id"].clone();
    let rule = format!("/v1/languages/rules/{}", string(&library));
    for (change, status) in [
        (json!({"audio":"eng","subtitles":"dan"}), 204),
        (json!({"audio":"Klingon"}), 400),
    ] {
        api.request(Method::PUT, &rule, Some(&change), status).await;
    }
    // A film has its own rule, which comes before the one of its library.
    let film = format!("/v1/languages/rules/{}", string(multi));
    let danish = json!({"audio":"dan"});
    api.request(Method::PUT, &film, Some(&danish), 204).await;
    let own = start(&api, multi, native.clone(), json!({})).await;
    assert_eq!(selected(&own, "audio_tracks").unwrap()["language"], "dan");
    api.request(Method::PUT, &film, Some(&json!({})), 204).await;
    // Neither an unknown ID nor a film that the account cannot see takes one.
    let unknown = format!("/v1/languages/rules/{}", uuid::Uuid::new_v4());
    api.request(Method::PUT, &unknown, Some(&danish), 404).await;
    let stranger = service.create_account("tracks-stranger", false).await;
    let stranger = Api::login(&service, &server, &stranger).await;
    stranger
        .request(Method::PUT, &film, Some(&danish), 404)
        .await;
    assert_eq!(
        api.get("/v1/languages/rules").await,
        json!([{"id":library,"kind":"library","title":"track-fixture","audio":"eng","subtitles":"dan",
            "subtitles_foreign_only":null,"commentary":null}])
    );
    let own = start(&api, multi, native.clone(), json!({})).await;
    assert_eq!(selected(&own, "audio_tracks").unwrap()["language"], "eng");
    assert_eq!(
        selected(&own, "subtitle_tracks").unwrap()["language"],
        "dan"
    );
    api.request(Method::PUT, &rule, Some(&json!({})), 204).await;
    assert_eq!(api.get("/v1/languages/rules").await, json!([]));
    let first = start(&api, multi, native.clone(), json!({})).await;
    assert_eq!(selected(&first, "audio_tracks").unwrap()["language"], "dan");
    let initial = &first["playback"];
    assert_eq!(initial["plan"]["action"], "direct");
    assert!(initial["subtitle_url"].is_null());
    assert!(
        first["languages"]["audio"]
            .as_array()
            .unwrap()
            .contains(&json!({"code":"eng","label":"English"}))
    );
    assert!(
        first["languages"]["subtitles"]
            .as_array()
            .unwrap()
            .contains(&json!({"code":"dan","label":"Danish"}))
    );
    assert!(
        first["summary"]["video"]
            .as_str()
            .is_some_and(|summary| !summary.is_empty())
    );
    assert!(
        first["summary"]["audio"]
            .as_str()
            .is_some_and(|summary| !summary.is_empty())
    );
    let default = first["audio_tracks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["default"] == true)
        .unwrap();
    let subtitles = first["subtitle_tracks"].as_array().unwrap();
    let dan = subtitles
        .iter()
        .find(|row| row["external"] == true)
        .unwrap();
    assert_eq!(dan["forced"], true);
    assert_eq!(dan["language"], "dan");
    assert!(
        subtitles
            .iter()
            .all(|row| !string(&row["label"]).contains("Unrelated"))
    );
    let tracks = format!("/v1/play/{}/tracks", string(&initial["id"]));
    let switched = api
        .request(
            Method::POST,
            &tracks,
            Some(&json!({"audio_track":default["id"],"subtitle_track":-1,"part_position_ms":1000})),
            200,
        )
        .await;
    assert_eq!(switched["reused"], true);
    assert!(switched["replacement"].is_null());
    assert_eq!(switched["plan"]["audio"], default["id"]);
    assert!(
        switched["plan"]["subtitle"].is_null() && selected(&switched, "subtitle_tracks").is_none()
    );
    guest
        .transfer(Method::HEAD, string(&initial["url"]), None, 200)
        .await;
    assert_eq!(api.get(preferences).await["entries"], prefs);

    let web = json!({"preset":"portable","subtitle_codecs":[]});
    let direct = start(
        &api,
        multi,
        web.clone(),
        json!({"audio_track":default["id"],"subtitle_track":eng["id"]}),
    )
    .await;
    let playback = &direct["playback"];
    assert_eq!(playback["plan"]["action"], "direct");
    assert!(
        String::from_utf8(guest.media(string(&playback["subtitle_url"])).await)
            .unwrap()
            .contains("Embedded English")
    );
    let web_audio = start(
        &api,
        multi,
        web.clone(),
        // The film remembers the track of the start before, so this one asks.
        json!({"audio_track":audio["id"],"subtitle_track":eng["id"]}),
    )
    .await["playback"]
        .take();
    assert_eq!(web_audio["plan"]["action"], "remux");
    assert_eq!(web_audio["plan"]["audio"], audio["id"]);
    assert_eq!(
        segment(&guest, &web_audio)
            .await
            .iter()
            .filter(|row| row["codec_type"] == "audio")
            .count(),
        1
    );
    assert!(
        String::from_utf8(guest.media(string(&web_audio["subtitle_url"])).await)
            .unwrap()
            .contains("Embedded English")
    );

    let changed = api
        .request(
            Method::POST,
            &tracks,
            Some(&json!({"subtitle_track":dan["id"],"part_position_ms":1000})),
            200,
        )
        .await;
    assert_eq!(changed["reused"], false);
    let replacement = &changed["replacement"];
    assert_eq!(
        selected(replacement, "subtitle_tracks").unwrap()["id"],
        dan["id"]
    );
    let sidecar = string(&replacement["playback"]["subtitle_url"]);
    let keys = replacement["playback"]["plan"]["external_subtitle"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    assert_eq!(keys, BTreeSet::from(["file_id", "revision"]));
    assert!(
        String::from_utf8(guest.media(sidecar).await)
            .unwrap()
            .contains("External Danish")
    );
    let mut cues = web.clone();
    cues["subtitle_delivery"] = json!("cues");
    let cues = start(
        &api,
        multi,
        cues,
        json!({"audio_track":default["id"],"subtitle_track":dan["id"]}),
    )
    .await;
    assert_eq!(selected(&cues, "subtitle_tracks").unwrap()["forced"], true);
    let plan = &cues["playback"]["plan"];
    assert_eq!(plan["action"], "direct");
    assert!(plan["subtitle"].is_null());
    assert!(plan["external_subtitle"]["file_id"].as_str().is_some());
    let plain = string(&cues["playback"]["subtitle_url"]);
    assert_eq!(
        guest.get(plain).await,
        json!([{"start_ms":1000,"end_ms":3000,"text":"External Danish"}])
    );
    guest
        .transfer(
            Method::GET,
            string(&initial["url"]),
            Some("bytes=0-31"),
            404,
        )
        .await;
    fs::write(
        external,
        "1\n00:00:01,000 --> 00:00:03,000\nChanged from another observation\n",
    )
    .unwrap();
    for url in [sidecar, plain] {
        assert_eq!(
            guest.request(Method::GET, url, None, 409).await["code"],
            "rescan_required"
        );
    }
    service.cli(&["library", "scan", "track-fixture"]).await;
    assert_eq!(
        guest.request(Method::GET, sidecar, None, 409).await["code"],
        "rescan_required"
    );
    let files = service.json(&["library", "files", "track-fixture"]).await;
    let unrelated = files
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["path"] == "Unrelated.srt")
        .unwrap();
    let id = Uuid::parse_str(string(&unrelated["id"])).unwrap().as_u128();
    let invalid_track = -2 - i64::try_from(id % ((1 << 31) - 1)).unwrap();
    api.request(
        Method::POST,
        "/v1/play",
        Some(
            &json!({"item":multi,"intent":"start","profile":native,"subtitle_track":invalid_track}),
        ),
        422,
    )
    .await;

    let bitmap = items["Bitmap"];
    let direct = start(
        &api,
        bitmap,
        json!({"preset":"native","hdr":false,"subtitle_codecs":["hdmv_pgs_subtitle"]}),
        json!({"subtitle_track":1}),
    )
    .await["playback"]
        .take();
    assert_eq!(direct["plan"]["action"], "direct");
    assert_eq!(direct["plan"]["burn_subtitle"], false);
    assert_eq!(direct["plan"]["subtitle"], 1);
    assert!(direct["subtitle_url"].is_null());
    let burn = start(
        &api,
        bitmap,
        json!({"preset":"native","hdr":false,"subtitle_codecs":[]}),
        json!({"subtitle_track":1}),
    )
    .await["playback"]
        .take();
    assert_eq!(burn["plan"]["action"], "transcode");
    assert_eq!(burn["plan"]["burn_subtitle"], true);
    assert!(burn["subtitle_url"].is_null());

    let receiver = items["Receiver"];
    let mut profile =
        json!({"preset":"native","hdr":false,"audio_codecs":["aac"],"passthrough":["ac3"]});
    let no_subtitles = json!({"subtitle_track":-1});
    let bitstream = start(&api, receiver, profile.clone(), no_subtitles.clone()).await["playback"]
        ["plan"]
        .take();
    assert_eq!(bitstream["action"], "direct");
    assert_eq!(bitstream["passthrough"], true);
    assert_eq!(bitstream["output"]["audio_codec"], "ac3");
    let mut remux = profile.clone();
    remux["containers"] = json!(["mp4"]);
    let remux = start(&api, receiver, remux, no_subtitles.clone()).await["playback"].take();
    assert_eq!(remux["plan"]["action"], "remux");
    assert_eq!(remux["plan"]["passthrough"], true);
    assert!(
        segment(&guest, &remux)
            .await
            .iter()
            .any(|row| row["codec_name"] == "ac3")
    );
    profile["passthrough"] = json!([]);
    let fallback = start(&api, receiver, profile, no_subtitles).await["playback"]["plan"].take();
    assert_eq!(fallback["action"], "convert_audio");
    assert_eq!(fallback["passthrough"], false);
    assert_eq!(fallback["output"]["audio_codec"], "aac");
    service
        .cli(&["user", "revoke", "tracks-viewer", "track-fixture"])
        .await;
    guest
        .request(Method::GET, string(&playback["subtitle_url"]), None, 404)
        .await;
    server.stop().await;
}
