use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};
use reqwest::{Method, header};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::process::Command;
use uuid::Uuid;
use zip::{ZipWriter, write::SimpleFileOptions};

use super::play_tracks::ffmpeg;
use super::reading_fixtures::{make_pdf, png};
use super::support::{Api, Postgres, Service, command_output, eventually};

#[track_caller]
fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

fn id(value: &Value) -> Uuid {
    Uuid::parse_str(text(value)).unwrap()
}

async fn add(service: &Service, name: &str, kind: &str, root: &Path) {
    service
        .cli(&["library", "add", name, kind, root.to_str().unwrap()])
        .await;
}

async fn scan(service: &Service, name: &str) -> Value {
    service.json(&["library", "scan", name]).await
}

async fn revoke(service: &Service, owner: &str, library: &str) {
    service.cli(&["user", "revoke", owner, library]).await;
}

async fn sign_out(api: &Api<'_>) {
    api.request(Method::DELETE, "/v1/sessions/current", None, 204)
        .await;
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, and FFmpeg"]
async fn sessions_file_identity_and_authenticated_media_delivery() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let movies = folder.path().join("Films");
    let books = folder.path().join("Reading");
    fs::create_dir(&movies).unwrap();
    fs::create_dir(&books).unwrap();
    let original = movies.join("Local Feature (2022).mp4");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=480x360:r=2",
            "-t",
            "40",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
        ],
        &original,
    )
    .await;
    let expected = fs::read(&original).unwrap();
    fs::write(movies.join("Other (2023).mp4"), b"fixture\n").unwrap();
    let mut poster = Vec::new();
    JpegEncoder::new(&mut poster)
        .encode(
            &[232, 60, 30].repeat(32 * 48),
            32,
            48,
            ExtendedColorType::Rgb8,
        )
        .unwrap();
    fs::write(movies.join("Local Feature (2022)-poster.jpg"), &poster).unwrap();
    add(&service, "films", "movies", &movies).await;
    add(&service, "reading", "books", &books).await;
    for count in [1, 0] {
        assert_eq!(
            service
                .json(&["library", "scan", "films", "--verify"])
                .await["decode_checks"],
            count
        );
    }
    let credentials = service.account("alice", "films").await;
    let second = service.account("bob", "reading").await;
    let running = service.start("serve").await;
    let guest = Api::public(&service, &running);
    let wrong = json!({"username":"alice","password":"incorrect"});
    guest.request(Method::GET, "/v1/libraries", None, 401).await;
    guest
        .request(Method::POST, "/v1/sessions", Some(&wrong), 401)
        .await;
    let alice = Api::login(&service, &running, &credentials).await;
    let bob = Api::login(&service, &running, &second).await;
    let libraries = alice.get("/v1/libraries").await;
    assert_eq!(
        rows(&libraries)
            .iter()
            .map(|row| text(&row["name"]))
            .collect::<Vec<_>>(),
        ["films"]
    );
    assert!(rows(&bob.get("/v1/items?q=feature").await).is_empty());
    let item = alice.get("/v1/items?q=feature").await[0].take();
    let path = format!("/v1/items/{}", text(&item["id"]));
    bob.request(Method::GET, &path, None, 404).await;
    let detail = alice.get(&path).await;
    let root = folder.path().to_str().unwrap();
    assert!(!detail.to_string().contains(root));
    let file = &detail["sources"][0];
    assert_eq!(file["available"], true);
    assert_eq!(file["probe"]["sample_decoded"], true);
    assert!(
        rows(&file["probe"]["streams"])
            .iter()
            .any(|stream| stream["codec_name"] == "h264")
    );
    let file = id(&file["id"]);
    let artwork = text(&item["artwork"]["poster"]);
    assert!(artwork.starts_with("/v1/items/") && artwork.contains("/artwork/poster?w="));
    // A sized picture may be kept by the client, unlike the other answers.
    let fetch = async |api: &Api<'_>| {
        let request = reqwest::Client::new().get(api.url(artwork));
        let request = match api.session_token() {
            "" => request,
            token => request.bearer_auth(token),
        };
        request.send().await.unwrap()
    };
    assert_eq!(fetch(&guest).await.status(), 401);
    assert_eq!(fetch(&bob).await.status(), 404);
    let image = fetch(&alice).await;
    assert_eq!(image.status(), 200);
    assert_eq!(image.headers()[header::CONTENT_TYPE], "image/webp");
    assert!(!image.bytes().await.unwrap().is_empty());
    alice
        .request(Method::GET, &format!("/v1/files/{file}/artwork"), None, 404)
        .await;
    let flat = alice.get("/v1/items?flat=true&limit=200").await;
    let card = rows(&flat)
        .iter()
        .find(|row| row["id"] == item["id"])
        .unwrap();
    assert_eq!(card["artwork"]["poster"], artwork);
    assert_eq!(card["files"][0]["id"], json!(file));
    assert!(card["files"][0].get("path").is_none());
    assert!(!flat.to_string().contains(root));
    assert!(rows(&bob.get("/v1/items?flat=true&q=feature").await).is_empty());
    deferred_plan(&service, &db, &alice, &bob, file, &path).await;
    let link = media_transfer(
        &alice,
        &bob,
        &guest,
        file,
        id(&item["id"]),
        &expected,
        &running.url(""),
    )
    .await;
    let progress = json!({"position":35678,"unit":"ms"});
    let route = format!("{path}/progress");
    alice
        .request(Method::PUT, &route, Some(&progress), 204)
        .await;
    alice
        .request(
            Method::PUT,
            &route,
            Some(&json!({"position":7,"unit":"page"})),
            400,
        )
        .await;
    bob.request(Method::PUT, &route, Some(&progress), 404).await;
    assert_eq!(
        alice.get("/v1/items?continuing=true").await[0]["position"],
        35678
    );
    service.cli(&["user", "grant", "bob", "films"]).await;
    assert!(bob.get(&path).await["item"]["position"].is_null());
    revoke(&service, "bob", "films").await;
    bob.request(Method::GET, &path, None, 404).await;
    let renamed = movies.join("Renamed (2022).mp4");
    fs::rename(original, &renamed).unwrap();
    guest.request(Method::GET, &link, None, 409).await;
    assert_eq!(scan(&service, "films").await["moved"], 1);
    let moved = alice.get(&path).await;
    assert_eq!(moved["item"]["position"], 35678);
    assert_eq!(moved["item"]["title"], "Renamed");
    assert_eq!(moved["sources"][0]["id"], json!(file));
    let replacement = folder.path().join("replacement.mp4");
    fs::write(&replacement, expected).unwrap();
    fs::rename(replacement, renamed).unwrap();
    let content = format!("/v1/files/{file}/content");
    alice.request(Method::GET, &content, None, 409).await;
    assert_eq!(scan(&service, "films").await["replaced"], 1);
    alice.request(Method::GET, &content, None, 404).await;
    // Another file for the same film keeps its entry and where one is in it.
    let replacements = alice.get("/v1/items?q=renamed").await;
    assert_eq!(rows(&replacements).len(), 1);
    assert_eq!(replacements[0]["id"], item["id"]);
    assert_eq!(replacements[0]["position"], 35678);
    let path = format!("/v1/items/{}", text(&replacements[0]["id"]));
    let fresh = id(&alice.get(&path).await["sources"][0]["id"]);
    assert_ne!(fresh, file);
    let link = ticket(&alice, fresh).await;
    revoke(&service, "alice", "films").await;
    alice.request(Method::GET, artwork, None, 404).await;
    guest.request(Method::GET, &link, None, 404).await;
    service.cli(&["user", "grant", "alice", "films"]).await;
    guest.request(Method::GET, &link, None, 404).await;
    let link = ticket(&alice, fresh).await;
    sign_out(&alice).await;
    guest.request(Method::GET, &link, None, 404).await;
    alice.request(Method::GET, &path, None, 401).await;
    service.cli(&["user", "disable", "bob"]).await;
    bob.request(Method::GET, "/v1/libraries", None, 401).await;
    // A revoked sign-in keeps its row until it expires. None stays usable.
    let sessions: (i64, i64) = sqlx::query_as(
        "SELECT count(*),count(*) FILTER (WHERE revoked_at IS NULL) FROM account_sessions",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(sessions, (2, 0));
    running.stop().await;
}

async fn deferred_plan(
    service: &Service,
    db: &PgPool,
    alice: &Api<'_>,
    bob: &Api<'_>,
    file: Uuid,
    item: &str,
) {
    sqlx::query("UPDATE library_files SET probed_at=NULL,duration_ms=NULL,inspection_pending=true WHERE id=$1")
        .bind(file)
        .execute(db)
        .await
        .unwrap();
    let plan = format!("/v1/files/{file}/plan");
    let profile = json!({"preset":"native"});
    bob.request(Method::POST, &plan, Some(&profile), 404).await;
    let probe = || {
        sqlx::query_scalar::<_, bool>("SELECT inspection_pending FROM library_files WHERE id=$1")
            .bind(file)
            .fetch_one(db)
    };
    assert!(probe().await.unwrap());
    assert!(
        alice
            .request(Method::POST, &plan, Some(&profile), 200)
            .await["duration_ms"]
            .as_u64()
            .unwrap()
            > 0
    );
    // Playback stores the inspection at once. The file stays pending until the
    // worker publishes the result to the catalog.
    let inspected = || {
        sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>(
            "SELECT probed_at FROM library_files WHERE id=$1 AND probed_at IS NOT NULL",
        )
        .bind(file)
        .fetch_one(db)
    };
    let first = inspected().await.unwrap();
    assert!(probe().await.unwrap());
    alice
        .request(Method::POST, &plan, Some(&profile), 200)
        .await;
    assert_eq!(inspected().await.unwrap(), first, "inspected only once");
    let worker = service.start("worker").await;
    eventually("inspection published", async || {
        (!probe().await.unwrap()).then_some(())
    })
    .await;
    worker.stop().await;
    let watched = format!("{item}/watched");
    alice
        .request(Method::PUT, &watched, Some(&json!({"finished":true})), 204)
        .await;
    assert_eq!(alice.get(item).await["item"]["finished"], true);
    bob.request(Method::PUT, &watched, Some(&json!({"finished":false})), 404)
        .await;
    alice
        .request(Method::PUT, &watched, Some(&json!({"finished":false})), 204)
        .await;
    assert_eq!(alice.get(item).await["item"]["finished"], false);
}

async fn ticket(viewer: &Api<'_>, file: Uuid) -> String {
    let grant = viewer
        .request(Method::POST, &format!("/v1/files/{file}/ticket"), None, 200)
        .await;
    text(&grant["url"]).into()
}

async fn media_transfer(
    alice: &Api<'_>,
    bob: &Api<'_>,
    guest: &Api<'_>,
    file: Uuid,
    item: Uuid,
    expected: &[u8],
    base: &str,
) -> String {
    let content = format!("/v1/files/{file}/content");
    guest.request(Method::GET, &content, None, 401).await;
    bob.request(Method::GET, &content, None, 404).await;
    bob.request(Method::POST, &format!("/v1/files/{file}/ticket"), None, 404)
        .await;
    let head = alice
        .exchange(Method::HEAD, &content, None, None, 200)
        .await;
    assert_eq!(
        head.headers()[header::CONTENT_LENGTH].to_str().unwrap(),
        expected.len().to_string()
    );
    assert!(head.bytes().await.unwrap().is_empty());
    assert_eq!(alice.media(&content).await, expected);
    let slice = alice
        .exchange(Method::GET, &content, None, Some("bytes=1024-2047"), 206)
        .await;
    assert_eq!(
        slice.headers()[header::CONTENT_RANGE].to_str().unwrap(),
        format!("bytes 1024-2047/{}", expected.len())
    );
    assert_eq!(&slice.bytes().await.unwrap()[..], &expected[1024..2048]);
    alice
        .exchange(Method::GET, &content, None, Some("bytes=999999999-"), 416)
        .await;
    let link = ticket(alice, file).await;
    let suffix = guest
        .exchange(Method::GET, &link, None, Some("bytes=-16"), 206)
        .await;
    assert_eq!(
        &suffix.bytes().await.unwrap()[..],
        &expected[expected.len() - 16..]
    );
    guest
        .request(
            Method::GET,
            &link.replace(&file.to_string(), &item.to_string()),
            None,
            404,
        )
        .await;
    let url = format!("{base}{link}");
    let mut decode = Command::new("ffmpeg");
    decode.args([
        "-v",
        "error",
        "-nostdin",
        "-ss",
        "35",
        "-i",
        &url,
        "-frames:v",
        "1",
        "-f",
        "null",
        "-",
    ]);
    assert!(
        command_output(decode, Duration::from_secs(15))
            .await
            .status
            .success(),
        "seek over the HTTP ticket"
    );
    if std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("mpv").is_file()))
    {
        let mut player = Command::new("mpv");
        player.args([
            "--no-config",
            "--vo=null",
            "--ao=null",
            "--frames=3",
            "--start=20",
            "--no-ytdl",
            &url,
        ]);
        assert!(
            command_output(player, Duration::from_secs(15))
                .await
                .status
                .success(),
            "play generated media over the HTTP ticket"
        );
    }
    link
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn filesystem_events_and_scheduled_scan_recovery() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    File::create(folder.path().join("Alpha (2005).mkv")).unwrap();
    add(&service, "events", "movies", folder.path()).await;
    service
        .cli(&["library", "configure", "events", "--scheduled", "true"])
        .await;
    let watch = async |enabled: bool| {
        sqlx::query("INSERT INTO libraries_config(library_id,key,value) SELECT id,'watch',$1 FROM libraries WHERE name='events' ON CONFLICT(library_id,library_path_id,key) DO UPDATE SET value=excluded.value")
            .bind(enabled.to_string()).execute(&db).await.unwrap();
    };
    watch(true).await;
    let observe = async |count: i64| {
        eventually(&format!("{count} indexed movies"),async || {
            let current = sqlx::query_scalar::<_,i64>("SELECT count(*) FROM entities i JOIN libraries l ON l.id=i.library_id WHERE l.name='events'").fetch_one(&db).await.unwrap();
            (current == count).then_some(())
        }).await;
    };
    let worker = service.start("worker").await;
    observe(1).await;
    for n in 0..10 {
        File::create(folder.path().join(format!("Beta {n} (2012).mkv"))).unwrap();
    }
    observe(11).await;
    worker.stop().await;
    watch(false).await;
    File::create(folder.path().join("Gamma (2024).mkv")).unwrap();
    sqlx::query("UPDATE config SET updated_at=now()-interval '1 day',value=CASE WHEN key='scan_enabled' THEN 'true' ELSE value END WHERE account_id IS NULL AND key IN ('scan_schedule','scan_enabled')")
        .execute(&db)
        .await
        .unwrap();
    service.cli(&["cron", "once"]).await;
    let worker = service.start("worker").await;
    observe(12).await;
    worker.stop().await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM river_job WHERE kind='library_scan' AND state='completed'"
        )
        .fetch_one(&db)
        .await
        .unwrap(),
        3
    );
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, and FFmpeg"]
async fn lyrics_sidecars_embedded_tags_and_privacy() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let album = root.path().join("Singer/Album");
    fs::create_dir_all(&album).unwrap();
    let audio = album.join("01 - Song.flac");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=duration=1:sample_rate=48000",
            "-c:a",
            "flac",
        ],
        &audio,
    )
    .await;
    let lrc = audio.with_extension("LRC");
    fs::write(
        &lrc,
        "[ar:Singer]\n[00:02.30][00:00.01]Verse\n[00:01.100]Chorus\n[offset:100]",
    )
    .unwrap();
    fs::write(album.join("02 - Other.lrc"), "Wrong song").unwrap();
    add(&service, "lyrics", "music", root.path()).await;
    // Only what lies beside or inside the files counts here.
    sqlx::query("UPDATE libraries_config SET value='false' WHERE key='metadata_lookups'")
        .execute(&db)
        .await
        .unwrap();
    scan(&service, "lyrics").await;
    let song = || {
        sqlx::query_scalar::<_,Uuid>("SELECT i.id FROM entities i JOIN libraries l ON l.id=i.library_id WHERE l.name='lyrics' AND i.kind='track' AND i.available").fetch_one(&db)
    };
    let item = format!("/v1/items/{}", song().await.unwrap());
    let lyric = format!("{item}/lyrics");
    let credentials = service.account("singer", "lyrics").await;
    let running = service.start("serve").await;
    Api::public(&service, &running)
        .request(Method::GET, &lyric, None, 401)
        .await;
    let api = Api::login(&service, &running, &credentials).await;
    assert_eq!(api.get(&item).await["item"]["has_lyrics"], true);
    assert_eq!(
        api.get(&lyric).await,
        json!([{"at_ms":0,"text":"Verse"},{"at_ms":1000,"text":"Chorus"},{"at_ms":2200,"text":"Verse"}])
    );
    fs::write(&lrc, "A completely new song.").unwrap();
    // A changed file has nothing to give until the next scan.
    api.request(Method::GET, &lyric, None, 404).await;
    scan(&service, "lyrics").await;
    assert_eq!(
        api.get(&lyric).await,
        json!([{"at_ms":null,"text":"A completely new song."}])
    );
    revoke(&service, "singer", "lyrics").await;
    api.request(Method::GET, &lyric, None, 404).await;
    service.cli(&["user", "grant", "singer", "lyrics"]).await;
    fs::remove_file(&lrc).unwrap();
    service.cli(&["library", "scan", "lyrics"]).await;
    api.request(Method::GET, &lyric, None, 404).await;
    assert_ne!(api.get(&item).await["item"]["has_lyrics"], true);

    ffmpeg(
        &[
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=1:sample_rate=96000",
            "-c:a",
            "flac",
            "-sample_fmt",
            "s32",
            "-metadata",
            "lyrics=[00:00.40]Embedded verse",
            "-metadata",
            "composer=Test composer",
            "-metadata",
            "R128_TRACK_GAIN=-1536",
            "-metadata",
            "REPLAYGAIN_ALBUM_PEAK=0.923",
            "-metadata",
            "ISRC=ZZAAA2400001",
            "-metadata",
            "TIDAL_TRACK_ID=123",
            "-metadata",
            "account_id=private-account",
            "-metadata",
            "COMMENT=private-comment",
        ],
        &audio,
    )
    .await;
    scan(&service, "lyrics").await;
    let item = format!("/v1/items/{}", song().await.unwrap());
    let lyric = format!("{item}/lyrics");
    let details = api.get(&item).await;
    assert_eq!(details["item"]["has_lyrics"], true);
    for secret in ["Embedded verse", "private-account", "private-comment"] {
        assert!(!details.to_string().contains(secret));
    }
    let probe = &details["sources"][0]["probe"];
    let tags = &probe["music"]["tags"];
    for (tag, value) in [
        ("composer", "Test composer"),
        ("isrc", "ZZAAA2400001"),
        ("r128_track_gain", "-1536"),
        ("replaygain_album_peak", "0.923"),
        ("tidal_track_id", "123"),
    ] {
        assert_eq!(tags[tag], json!([value]));
    }
    assert_eq!(probe["streams"][0]["bits_per_raw_sample"], "24");
    assert_eq!(details["item"]["quality"], "FLAC 24/96");
    let parent = text(&details["item"]["parent_id"]);
    assert_eq!(
        api.get(&format!("/v1/items/{parent}")).await["item"]["quality"],
        "FLAC 24/96"
    );
    assert_eq!(
        api.get(&lyric).await,
        json!([{"at_ms":400,"text":"Embedded verse"}])
    );
    fs::write(lrc, "Sidecar wins").unwrap();
    scan(&service, "lyrics").await;
    assert_eq!(
        api.get(&lyric).await,
        json!([{"at_ms":null,"text":"Sidecar wins"}])
    );
    revoke(&service, "singer", "lyrics").await;
    api.request(Method::GET, &lyric, None, 404).await;
    sign_out(&api).await;
    running.stop().await;
}

fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let mut zip = ZipWriter::new(File::create(path).unwrap());
    for (name, data) in entries {
        zip.start_file(*name, SimpleFileOptions::default()).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap();
}

fn documents(root: &Path) {
    make_pdf(&root.join("test.pdf"));
    let container = br#"<container><rootfile full-path="OPS/package.opf"/></container>"#;
    write_zip(&root.join("test.epub"),&[
        ("META-INF/container.xml",container),
        ("OPS/package.opf",br#"<package xmlns:dc="http://purl.org/dc/elements/1.1/"><metadata><dc:title>Test Book</dc:title></metadata><manifest><item id="a" media-type="application/xhtml+xml" href="A.xhtml"/></manifest><spine><itemref idref="a"/></spine></package>"#),
        ("OPS/A.xhtml",b"<html><body>First</body></html>"),
    ]);
    fs::write(root.join("Notes.txt"), "Plain text\n").unwrap();
    fs::write(root.join("Broken.epub"), b"bad").unwrap();
    fs::write(root.join("Broken.pdf"), b"%PDF-1.6\nbroken").unwrap();
    fs::write(root.join("Bad.cbz"), b"bad").unwrap();
    fs::write(
        root.join("Sample.fb2"),
        "<FictionBook><book-title>Example</book-title><body><section/></body></FictionBook>",
    )
    .unwrap();
    write_zip(&root.join("Comic.cbz"),&[
        ("ComicInfo.xml",b"<ComicInfo><Title>Series</Title><Writer>Artist</Writer><Number>8</Number></ComicInfo>"),
        ("001.png",&png(64,128)),
    ]);
    write_zip(&root.join("Spine.epub"),&[
        ("META-INF/container.xml",container),
        ("OPS/package.opf",br#"<package><manifest><item id="b" media-type="application/xhtml+xml" href="B.xhtml"/><item id="a" media-type="application/xhtml+xml" href="../A%20B.xhtml"/></manifest><spine><itemref idref="a"/><itemref idref="b"/></spine></package>"#),
        ("A B.xhtml","<html><body>Hi&nbsp;世界!</body></html>".as_bytes()),
        ("OPS/B.xhtml",b"<html><body>Second</body></html>"),
    ]);
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn document_inspection_and_reader_selection() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    documents(root.path());
    add(&service, "reading", "books", root.path()).await;
    assert_eq!(scan(&service, "reading").await["invalid_media"], 3);
    let files = service.json(&["library", "files", "reading"]).await;
    let files: BTreeMap<_, _> = rows(&files)
        .iter()
        .map(|row| (text(&row["path"]), row))
        .collect();
    let probe = |file| &files[file]["probe"];
    assert!(probe("test.pdf")["pages"].as_u64().unwrap() > 0);
    assert!(probe("test.pdf")["first_page_points"][0].as_f64().unwrap() > 0.0);
    assert_eq!(probe("test.epub")["sections"], 1);
    assert_eq!(probe("test.epub")["title"], "Test Book");
    assert_eq!(
        probe("Spine.epub")["spine"],
        json!([{"href":"A B.xhtml","chars":7},{"href":"OPS/B.xhtml","chars":7}])
    );
    assert_eq!(probe("Comic.cbz")["issue"], "8");
    assert_eq!(probe("Comic.cbz")["first_page_pixels"], json!([64, 128]));
    assert_eq!(probe("Notes.txt")["characters"], 11);
    assert_eq!(probe("Sample.fb2")["sections"], 1);
    assert_eq!(scan(&service, "reading").await["probes"], 0);
    let credentials = service.account("reader", "reading").await;
    let running = service.start("serve").await;
    let reader = Api::login(&service, &running, &credentials).await;
    let list = reader.get("/v1/browse?view=library&group=books").await;
    let selected: BTreeMap<_, _> = rows(&list["items"])
        .iter()
        .filter_map(|row| row["reader"]["file_id"].as_str().map(|id| (id, row)))
        .collect();
    let readable = ["test.epub", "test.pdf", "Comic.cbz", "Spine.epub"];
    assert_eq!(
        selected.keys().copied().collect::<BTreeSet<_>>(),
        readable
            .map(|name| text(&files[name]["id"]))
            .into_iter()
            .collect()
    );
    for name in readable {
        let file = text(&files[name]["id"]);
        let row = selected[file];
        assert_eq!(
            row["reader"],
            json!({"file_id":file,"format":probe(name)["reader"]})
        );
        let detail = reader.get(&format!("/v1/items/{}", text(&row["id"]))).await;
        assert_eq!(detail["item"]["reader"], row["reader"]);
        assert_eq!(detail["item"]["pages"], probe(name)["pages"]);
        assert!(!row.to_string().contains("spine"));
    }
    let epub = id(&files["Spine.epub"]["id"]);
    let pdf = id(&files["test.pdf"]["id"]);
    let book = id(&selected[epub.to_string().as_str()]["id"]);
    let route = format!("/v1/items/{book}");
    sqlx::query("INSERT INTO entity_files(entity_id,file_id,part_number,library_id) SELECT id,$2,99,library_id FROM entities WHERE id=$1")
        .bind(book)
        .bind(pdf)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        reader.get(&route).await["item"]["reader"]["file_id"],
        json!(epub)
    );
    let resize = |bytes: i64| {
        sqlx::query("UPDATE library_files SET size_bytes=$1 WHERE id=$2")
            .bind(bytes)
            .bind(epub)
            .execute(&db)
    };
    resize(268_435_457).await.unwrap();
    let fallback = reader.get(&route).await;
    assert_eq!(
        fallback["item"]["reader"],
        selected[pdf.to_string().as_str()]["reader"]
    );
    assert_eq!(fallback["item"]["pages"], probe("test.pdf")["pages"]);
    sqlx::query("UPDATE library_files SET status='encrypted' WHERE id=$1")
        .bind(pdf)
        .execute(&db)
        .await
        .unwrap();
    assert!(reader.get(&route).await["item"].get("reader").is_none());
    resize(268_435_456).await.unwrap();
    assert_eq!(
        reader.get(&route).await["item"]["reader"]["file_id"],
        json!(epub)
    );
    revoke(&service, "reader", "reading").await;
    reader.request(Method::GET, &route, None, 404).await;
    sign_out(&reader).await;
    running.stop().await;
}

/// Two available songs in one library. Only one is open to the younger listener.
async fn music_for_apps() -> (Postgres, Service, Value, Value) {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    sqlx::raw_sql(
        "INSERT INTO libraries(id,name,kind) VALUES(md5('music')::uuid,'music','music');
         INSERT INTO entities(id,library_id,entity_key,kind,title,sort_title,display_title,parent_id)
         SELECT md5(k)::uuid,md5('music')::uuid,k,kind,k,k,k,md5(parent)::uuid FROM (VALUES
             ('band','artist',NULL),('record','album','band'),
             ('one','track','record'),('two','track','record')) AS x(k,kind,parent);
         INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
         SELECT 'detail',id,'genre',0,CASE WHEN title='one' THEN 'Jazz' ELSE 'Folk' END
         FROM entities WHERE kind='track';
         SELECT set_explicit(ARRAY[md5('two')::uuid],ARRAY[md5('two')::uuid],'record');
         INSERT INTO config(key,value) VALUES ('subsonic_api','true'),('jellyfin_api','true')",
    ).execute(&db).await.unwrap();
    let grown = service.account("grown", "music").await;
    let child = service.account("child", "music").await;
    sqlx::query("UPDATE accounts SET max_age=16,show_unrated=true WHERE username='child'")
        .execute(&db)
        .await
        .unwrap();
    (pg, service, grown, child)
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn subsonic_counts_only_songs_the_listener_can_open() {
    let (_pg, service, grown, child) = music_for_apps().await;
    let server = service.start("serve").await;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    for (credentials, expected) in [(&grown, 2), (&child, 1)] {
        let api = Api::login(&service, &server, credentials).await;
        let key = api
            .request(
                Method::POST,
                "/v1/account/app-passwords",
                Some(&json!({"name":"phone"})),
                201,
            )
            .await;
        for call in ["getScanStatus", "startScan"] {
            let response = http
                .post(server.url(&format!("/rest/{call}?v=1.16.1&c=test&f=json")))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(format!("apiKey={}", text(&key["password"])))
                .send()
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
            assert_eq!(
                body["subsonic-response"]["scanStatus"]["count"], expected,
                "{call}"
            );
        }
    }
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn jellyfin_names_only_genres_the_listener_can_open() {
    let (_pg, service, grown, child) = music_for_apps().await;
    let server = service.start("serve").await;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    for (credentials, expected) in [(&grown, vec!["Folk", "Jazz"]), (&child, vec!["Jazz"])] {
        let signed: Value = http
            .post(server.url("/Users/AuthenticateByName"))
            .header(
                "X-Emby-Authorization",
                r#"MediaBrowser Client="test", Device="test", DeviceId="genres", Version="1""#,
            )
            .header("content-type", "application/json")
            .body(
                json!({"Username":credentials["username"],"Pw":credentials["password"]})
                    .to_string(),
            )
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .map(|b| serde_json::from_slice(&b).unwrap())
            .unwrap();
        for path in ["/MusicGenres", "/Genres?includeItemTypes=Audio"] {
            let found: Value = serde_json::from_slice(
                &http
                    .get(server.url(path))
                    .header("X-Emby-Token", text(&signed["AccessToken"]))
                    .send()
                    .await
                    .unwrap()
                    .bytes()
                    .await
                    .unwrap(),
            )
            .unwrap();
            let names: Vec<_> = found["Items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|genre| genre["Name"].as_str().unwrap())
                .collect();
            assert_eq!(names, expected, "{path}");
        }
    }
    server.stop().await;
}
