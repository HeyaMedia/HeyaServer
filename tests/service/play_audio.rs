use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::process::Command;
use uuid::Uuid;

use super::clean_up::clean;
use super::reading_fixtures::{make_audio, observe};
use super::support::{Api, Postgres, RunningService, Service, command_output, stdout};

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}
fn id(value: &Value) -> Uuid {
    Uuid::parse_str(text(value)).unwrap()
}
pub(super) fn native() -> Value {
    json!({"preset":"native","max_channels":32,"max_opus_channels":2,"hls":false,"exclusive":true})
}

pub(super) async fn album(root: &Path) {
    let folder = root.join("Sine/Waves");
    fs::create_dir_all(&folder).unwrap();
    for number in 1..=3 {
        let mut command = Command::new("ffmpeg");
        command
            .args([
                "-v",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                &format!(
                    "sine=frequency={}:duration=6:sample_rate=96000",
                    250 * number
                ),
                "-c:a",
                "flac",
                "-sample_fmt",
                "s32",
                "-metadata",
                &format!("track={number}"),
                "-metadata",
                "artist=Sine",
                "-metadata",
                "album=Waves",
                "-metadata",
                "REPLAYGAIN_TRACK_GAIN=-4.5 dB",
                "-metadata",
                "REPLAYGAIN_ALBUM_GAIN=-2 dB",
                "-metadata",
                "R128_ALBUM_GAIN=-256",
            ])
            .arg(folder.join(format!("{number:02} - Tone {number}.flac")));
        stdout(
            command_output(command, Duration::from_secs(30)).await,
            "generate an album track",
            true,
        );
    }
    fs::write(folder.join("01 - Tone 1.lrc"), "[00:00.01]Hello").unwrap();
}

async fn play(api: &Api<'_>, item: &str, intent: &str, extra: Value, code: u16) -> Value {
    let mut body = json!({"item":item,"intent":intent,"profile":native()});
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    api.request(Method::POST, "/v1/play/audio", Some(&body), code)
        .await
}

async fn start(api: &Api<'_>, item: &str, extra: Value) -> Value {
    play(api, item, "start", extra, 201).await
}
/// A browser names what it reads. What it does not gets converted.
async fn browser(api: &Api<'_>, db: &PgPool, song: &str, book: &str) {
    let profile = |container: &str, codec: &str, extra: Value| {
        let mut profile = json!({"preset":"portable","hls":false,"max_channels":2,
            "containers":["mp4","mp3",container],"audio_codecs":["aac","mp3",codec]});
        let fields = extra.as_object().unwrap().clone();
        profile.as_object_mut().unwrap().extend(fields);
        json!({"profile":profile})
    };
    let original = start(api, song, profile("flac", "flac", json!({}))).await;
    assert_eq!(original["quality"]["original_audio"], true);
    assert!(!text(&original["playback"]["url"]).contains("/audio.m4a"));

    for (most, bits) in [(None, 320_000), (Some(200), 192_000), (Some(64), 128_000)] {
        let wish = json!({"max_kbps":most});
        let copy = start(api, song, profile("wav", "opus", wish)).await;
        let delivered = &copy["quality"]["delivered"];
        assert_eq!(copy["quality"]["original_audio"], false);
        assert_eq!(copy["quality"]["source"]["codec"], "flac");
        assert_eq!(delivered["codec"], "aac");
        assert_eq!(delivered["bit_rate"], bits);
        assert_eq!(delivered["sample_rate"], 48_000);
        let url = text(&copy["playback"]["url"]);
        assert!(url.contains("/audio.m4a?ticket="), "{url}");
        assert_eq!(api.range(url, "bytes=4-7").await, b"ftyp");
        // The ticket opens the copy only.
        let ticket = url.split_once("?ticket=").unwrap().1;
        let file = text(&copy["file_id"]);
        let content = format!("/v1/files/{file}/content?ticket={ticket}");
        assert_eq!(api.send_status(Method::GET, &content, None).await, 404);
        finish(api, &copy["playback"]).await;
    }
    // Who wants the original sound, or reads no AAC, is told so.
    for extra in [
        json!({"bit_perfect":true}),
        json!({"exclusive":true}),
        json!({"audio_codecs":["mp3"]}),
        json!({"containers":["mp3"]}),
        json!({"audio_codecs":null}),
    ] {
        let refused = play(api, song, "start", profile("wav", "opus", extra), 422).await;
        assert_eq!(refused["code"], "no_compatible_output");
    }

    // A song to keep on the disk is converted too.
    let mut keep = profile("wav", "opus", json!({}));
    keep["items"] = json!([{"item_id":song}]);
    let mut kept = Value::Null;
    for _ in 0..60 {
        let path = "/v1/play/audio/prepare";
        let mut answer = api.request(Method::POST, path, Some(&keep), 200).await;
        kept = answer["items"][0].take();
        if kept["status"] != "preparing" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(kept["status"], "ready", "{kept}");
    assert_eq!(kept["kbps"], 320);
    assert_eq!(api.range(text(&kept["url"]), "bytes=4-7").await, b"ftyp");

    // A book in one file whose codec the browser does not read: the chapter
    // keeps its place in the copy.
    let change = async |statement: &'static str| {
        let book = Uuid::parse_str(book).unwrap();
        let changed = sqlx::query(statement).bind(book).execute(db).await.unwrap();
        assert_eq!(changed.rows_affected(), 1);
    };
    change(
        "UPDATE file_streams SET codec='alac' WHERE kind='audio'
         AND file_id=(SELECT file_id FROM entity_files WHERE entity_id=$1)",
    )
    .await;
    let chapters = api
        .get(&format!("/v1/items/{book}/chapters?offset=200"))
        .await["items"]
        .take();
    let member = &chapters[1]["id"];
    let mut request = profile("wav", "opus", json!({}));
    request["member"] = member.clone();
    let chapter = start(api, book, request.clone()).await;
    assert_eq!(chapter["file_position_ms"], 201_000);
    assert!(text(&chapter["playback"]["url"]).contains("/audio.m4a?ticket="));
    finish(api, &chapter["playback"]).await;
    change(
        "UPDATE library_files SET duration_ms=40000000
         WHERE id=(SELECT file_id FROM entity_files WHERE entity_id=$1)",
    )
    .await;
    let refused = play(api, book, "start", request, 422).await;
    assert_eq!(refused["code"], "too_long_to_convert");
    change(
        "UPDATE library_files SET duration_ms=213000
         WHERE id=(SELECT file_id FROM entity_files WHERE entity_id=$1)",
    )
    .await;
    change(
        "UPDATE file_streams SET codec='aac' WHERE kind='audio'
         AND file_id=(SELECT file_id FROM entity_files WHERE entity_id=$1)",
    )
    .await;
}

async fn finish(api: &Api<'_>, playback: &Value) {
    api.request(
        Method::DELETE,
        &format!("/v1/playback/{}", text(&playback["id"])),
        None,
        204,
    )
    .await;
}

async fn count(db: &PgPool, statement: &'static str) -> i64 {
    sqlx::query_scalar(statement).fetch_one(db).await.unwrap()
}

struct Clients<'a> {
    player: Api<'a>,
    second: Api<'a>,
    other: Api<'a>,
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn audio_sequences_and_private_play_counts() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    album(&root.path().join("music")).await;
    make_audio(&root.path().join("spoken")).await;
    for (name, kind) in [("music", "music"), ("spoken", "audiobooks")] {
        service
            .cli(&[
                "library",
                "add",
                name,
                kind,
                root.path().join(name).to_str().unwrap(),
            ])
            .await;
        assert_eq!(
            service.json(&["library", "scan", name]).await["invalid_media"],
            0
        );
    }
    let parent: String = sqlx::query_scalar("SELECT id::text FROM entities WHERE kind='album'")
        .fetch_one(&db)
        .await
        .unwrap();
    let tracks: Vec<String> = sqlx::query_scalar(
        "SELECT e.id::text FROM entities e JOIN entity_specs t ON t.kind='track' AND t.id=e.id ORDER BY t.track_number,e.title",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    let tracks = tracks
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .try_into()
        .expect("three tracks");
    let books = sqlx::query_as::<_, (String, String)>(
        "SELECT title,id::text FROM entities WHERE kind='audiobook'",
    )
    .fetch_all(&db)
    .await
    .unwrap()
    .into_iter()
    .collect::<BTreeMap<_, _>>();
    let owner = service.account("listener", "music").await;
    service.cli(&["user", "grant", "listener", "spoken"]).await;
    let stranger = service.account("stranger", "spoken").await;
    let server = service.start("serve").await;
    play(
        &Api::public(&service, &server),
        &parent,
        "start",
        json!({}),
        401,
    )
    .await;
    let clients = Clients {
        player: Api::login(&service, &server, &owner).await,
        second: Api::login(&service, &server, &owner).await,
        other: Api::login(&service, &server, &stranger).await,
    };
    music(&clients, &db, &server, &parent, tracks).await;
    queue(&clients, &db, tracks).await;
    spoken(
        &clients,
        &db,
        &books["Long Story"],
        &books["Separately Spoken"],
    )
    .await;
    play_counts(&clients, &db, tracks).await;
    service.cli(&["user", "grant", "stranger", "music"]).await;
    for group in ["songs", "albums", "music"] {
        let path = format!("/v1/browse?view=library&sort=plays&group={group}");
        let page = clients.second.get(&path).await;
        assert!(
            page["options"]["sorts"]
                .as_array()
                .unwrap()
                .contains(&json!("plays"))
        );
        let top = &page["shelves"]["results"][0];
        let row = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == *top)
            .unwrap();
        assert_eq!(row["play_count"], if group == "songs" { 2 } else { 3 });
        // A short page is found from the plays alone, and names the same titles.
        let short = clients.second.get(&format!("{path}&limit=1")).await;
        assert_eq!(short["shelves"]["results"], json!([top]));
        assert_eq!(short["total"], page["total"]);
        assert!(row["last_played_at"].as_str().is_some());
        if group == "songs" {
            assert_eq!(top, tracks[0]);
            assert_eq!(
                clients.second.get(&format!("{path}&order=asc")).await["shelves"]["results"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap(),
                top
            );
        }
        assert!(
            clients.other.get(&path).await["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["play_count"] == 0)
        );
    }
    browser(&clients.player, &db, tracks[0], &books["Long Story"]).await;
    let ticket = start(&clients.player, &parent, json!({})).await["playback"]["url"].take();
    replace(&clients.player, &[tracks[0], &books["Long Story"]], None).await;
    service.cli(&["user", "revoke", "listener", "music"]).await;
    play(
        &clients.second,
        tracks[0],
        "start",
        json!({"context":"queue"}),
        404,
    )
    .await;
    clients
        .other
        .request(Method::GET, text(&ticket), None, 404)
        .await;
    assert_eq!(
        start(
            &clients.second,
            &books["Long Story"],
            json!({"context":"queue"})
        )
        .await["total"],
        1
    );
    server.stop().await;
}

async fn music(
    clients: &Clients<'_>,
    db: &PgPool,
    server: &RunningService,
    parent: &str,
    [one, two, three]: [&str; 3],
) {
    let Clients {
        player: api,
        second,
        other,
    } = clients;
    for item in [parent, one] {
        play(other, item, "start", json!({}), 404).await;
    }
    play(api, one, "start", json!({"member":two}), 404).await;
    play(api, parent, "start", json!({"member":Uuid::new_v4()}), 404).await;
    let mut restricted = native();
    restricted["max_sample_rate"] = json!(10);
    play(api, one, "start", json!({"profile":restricted}), 422).await;
    assert_eq!(count(db, "SELECT count(*) FROM playbacks").await, 0);
    let first = start(api, parent, json!({})).await;
    assert_eq!(first["item"]["id"], one);
    assert_eq!(first["item"]["album_playback"], true);
    assert_eq!(first["item"]["has_lyrics"], true);
    assert_eq!(first["index"], 0);
    assert_eq!(first["total"], 3);
    assert_eq!(first["next_id"], two);
    assert!(first["previous_id"].is_null());
    assert_eq!(first["context"]["purpose"], "album_playback");
    assert_eq!(first["loudness"]["mode"], "album");
    assert_eq!(first["loudness"]["gain_db"].as_f64(), Some(-2.0));
    assert_eq!(
        first["loudness"]["album"]["r128_gain_db"].as_f64(),
        Some(-1.0)
    );
    assert_eq!(first["playback"]["plan"]["action"], "direct");
    assert_eq!(first["playback"]["expires_in_seconds"], 14_400);
    let quality = &first["quality"];
    assert_eq!(quality["source"]["label"], "FLAC 24/96");
    assert_eq!(quality["delivered"], quality["source"]);
    assert_eq!(quality["original_audio"], true);
    assert_eq!(quality["source"]["sample_rate"], 96_000);
    let preload = start(api, parent, json!({"member":two,"preload":true})).await;
    assert_eq!(preload["index"], 1);
    assert_eq!(preload["previous_id"], one);
    assert_eq!(preload["next_id"], three);
    assert_eq!(count(db, "SELECT count(*) FROM playbacks").await, 2);
    assert_eq!(
        count(
            db,
            "SELECT count(*) FROM account_items WHERE position_unit IS NOT NULL"
        )
        .await,
        0
    );
    for deck in [&first, &preload] {
        assert_eq!(
            other
                .range(text(&deck["playback"]["url"]), "bytes=0-3")
                .await,
            b"fLaC"
        );
    }
    // A song that was loaded ahead plays once the player says so.
    sqlx::query("UPDATE accounts SET may_see_activity=true WHERE username='listener'")
        .execute(db)
        .await
        .unwrap();
    let playing = async || {
        let list = api.get("/v1/admin/playback").await;
        let entries = list.as_array().unwrap().iter();
        entries
            .map(|p| (p["entity_id"].clone(), p["position_ms"].clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(playing().await, [(json!(one), Value::Null)]);
    finish(api, &first["playback"]).await;
    assert!(playing().await.is_empty());
    let player = json!({"item":two,"position_ms":61_000,"paused":true,"volume":1.0});
    api.request(Method::PUT, "/v1/players/current", Some(&player), 204)
        .await;
    assert_eq!(playing().await, [(json!(two), json!(61_000))]);
    // A player that says nothing for 30 seconds is gone, whatever its ticket
    // allows. It is there again with its next word.
    let silence = async || {
        sqlx::query("UPDATE playbacks SET heard_at=heard_at-interval '31 seconds'")
            .execute(db)
            .await
            .unwrap();
    };
    silence().await;
    assert!(playing().await.is_empty());
    api.request(Method::PUT, "/v1/players/current", Some(&player), 204)
        .await;
    let entry = &api.get("/v1/admin/playback").await[0];
    assert_eq!(
        (&entry["entity_id"], &entry["paused"]),
        (&json!(two), &json!(true))
    );
    // The next song of the same player takes the place of this one at once.
    let next = start(api, one, json!({})).await;
    assert_eq!(playing().await, [(json!(one), Value::Null)]);
    finish(api, &next["playback"]).await;
    assert_eq!(playing().await, [(json!(two), json!(61_000))]);
    let idle = json!({"volume":1.0});
    api.request(Method::PUT, "/v1/players/current", Some(&idle), 204)
        .await;
    assert!(playing().await.is_empty());
    other
        .request(Method::GET, text(&first["playback"]["url"]), None, 404)
        .await;
    assert_eq!(
        other
            .range(text(&preload["playback"]["url"]), "bytes=0-3")
            .await,
        b"fLaC"
    );
    let solo = start(api, one, json!({})).await;
    assert_ne!(solo["item"]["album_playback"], true);
    assert_eq!(solo["total"], 1);
    assert_eq!(solo["loudness"]["mode"], "track");
    assert_eq!(solo["loudness"]["gain_db"], -4.5);
    assert!(solo["next_id"].is_null());
    let mut bit_perfect = native();
    bit_perfect["bit_perfect"] = json!(true);
    let untouched = start(api, one, json!({"profile":bit_perfect})).await;
    assert_eq!(untouched["quality"]["original_audio"], true);
    assert!(untouched["loudness"]["gain_db"].is_null());
    // A resume point alone cannot advance the album. The second track
    // was delivered above and must qualify as a listen.
    age(db, &preload["playback"]).await;
    let played = observe(
        api,
        two,
        3456,
        "ms",
        json!({
            "file_id":preload["file_id"], "playback_id":preload["playback"]["id"],
            "observed_at":chrono::Utc::now(), "listened_ms":3456
        }),
    )
    .await;
    assert_eq!(played["play_count"], 1);
    let heard: (i64, bool) =
        sqlx::query_as("SELECT played_ms,completed FROM play_events WHERE playback_id=$1")
            .bind(id(&preload["playback"]["id"]))
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(heard, (3456, true));
    let stats = api.get("/v1/profile/stats?days=30").await;
    let kinds: Vec<_> = stats["top"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| text(&row["kind"]))
        .collect();
    assert_eq!(kinds, ["album", "artist", "track"]);
    let resume = play(second, parent, "resume", json!({}), 201).await;
    // A song has no place, and an album of songs starts at its first.
    assert_eq!(resume["index"], 0);
    assert_eq!(resume["position_ms"], 0);
    assert_eq!(resume["file_position_ms"], 0);
    assert_eq!(
        play(second, two, "resume", json!({}), 201).await["position_ms"],
        0
    );
    assert_eq!(
        start(second, parent, json!({"member":two})).await["position_ms"],
        0
    );
    observe(api, two, 6000, "ms", json!({"finished":true})).await;
    assert_eq!(
        play(second, parent, "resume", json!({}), 201).await["item"]["id"],
        one
    );
    assert_eq!(
        start(api, parent, json!({"member":three,"repeat":"all"})).await["next_id"],
        one
    );
    assert_eq!(
        start(api, parent, json!({"member":two,"repeat":"one"})).await["next_id"],
        two
    );
    let mut limited = native();
    limited["max_sample_rate"] = json!(48_000);
    limited["max_bit_depth"] = json!(16);
    assert_eq!(
        play(api, one, "start", json!({"profile":limited}), 422).await["code"],
        "no_compatible_output"
    );
    limited["hls"] = json!(true);
    limited["bit_perfect"] = json!(true);
    play(api, one, "start", json!({"profile":limited}), 422).await;
    limited.as_object_mut().unwrap().remove("bit_perfect");
    let converted = start(api, one, json!({"profile":limited})).await;
    assert_eq!(converted["playback"]["plan"]["action"], "convert_audio");
    let reasons = converted["playback"]["plan"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(text)
        .collect::<BTreeSet<_>>();
    assert_eq!(
        reasons,
        BTreeSet::from(["audio_sample_rate", "audio_bit_depth"])
    );
    assert_eq!(converted["quality"]["original_audio"], false);
    let delivered = &converted["quality"]["delivered"];
    assert_eq!(delivered["codec"], "aac");
    assert_eq!(delivered["sample_rate"], 48_000);
    assert!(delivered["bit_depth"].is_null());
    let mut probe = Command::new("ffprobe");
    probe
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_name,sample_rate",
            "-of",
            "csv=p=0",
        ])
        .arg(server.url(text(&converted["playback"]["url"])));
    assert!(
        stdout(
            command_output(probe, Duration::from_secs(20)).await,
            "inspect loopback audio stream",
            true
        )
        .contains("aac,48000")
    );
    // A named file is played, or none.
    let own = start(api, one, json!({})).await["file_id"].take();
    let foreign = start(api, three, json!({})).await["file_id"].take();
    let named = json!({"file_id":foreign});
    play(api, one, "start", named.clone(), 404).await;
    play(other, three, "start", named.clone(), 404).await;
    let link = "INSERT INTO entity_files(entity_id,file_id,part_number,library_id)
         SELECT id,$2,2,library_id FROM entities WHERE id=$1";
    sqlx::query(link)
        .bind(Uuid::parse_str(one).unwrap())
        .bind(id(&foreign))
        .execute(db)
        .await
        .unwrap();
    for file in [&own, &foreign] {
        let played = start(api, one, json!({"file_id":file})).await;
        assert_eq!(&played["file_id"], file);
        assert_eq!(played["item"]["id"], one);
    }
    sqlx::query("DELETE FROM entity_files WHERE entity_id=$1 AND file_id=$2")
        .bind(Uuid::parse_str(one).unwrap())
        .bind(id(&foreign))
        .execute(db)
        .await
        .unwrap();
}

async fn replace(api: &Api<'_>, items: &[&str], purpose: Option<&str>) -> Value {
    let path = "/v1/profile/queue";
    let revision = api.get(path).await["revision"].take();
    api.request(Method::PATCH,path,Some(&json!({"revision":revision,"set":{"active":{"items":items,"index":0,"purpose":purpose}}})),200).await["revision"].take()
}

async fn order(api: &Api<'_>, item: &str, extra: Value, code: u16) -> Value {
    let mut body = json!({"item":item,"intent":"start","context":"queue"});
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    api.request(Method::POST, "/v1/play/audio/order", Some(&body), code)
        .await
}

async fn queue(clients: &Clients<'_>, db: &PgPool, [one, two, three]: [&str; 3]) {
    let Clients {
        player: api,
        second,
        ..
    } = clients;
    let revision = replace(api, &[three, one, two], None).await;
    let selected = start(second, one, json!({"context":"queue","member":one})).await;
    assert_eq!(selected["index"], 1);
    assert_eq!(selected["previous_id"], three);
    assert_eq!(selected["next_id"], two);
    assert_eq!(
        selected["context"],
        json!({"kind":"queue","id":null,"purpose":null,"revision":revision})
    );
    let tickets = count(db, "SELECT count(*) FROM playbacks").await;
    let expected = [
        "context",
        "index",
        "total",
        "previous_id",
        "next_id",
        "member",
    ]
    .into_iter()
    .map(|key| (key.to_owned(), selected[key].clone()))
    .collect();
    assert_eq!(
        order(api, one, json!({}), 200).await,
        Value::Object(expected)
    );
    assert_eq!(
        order(api, two, json!({"repeat":"all"}), 200).await["next_id"],
        three
    );
    order(api, two, json!({"member":one}), 404).await;
    assert_eq!(count(db, "SELECT count(*) FROM playbacks").await, tickets);
    assert_ne!(selected["item"]["album_playback"], true);
    assert_eq!(selected["loudness"]["gain_db"], -4.5);
    assert_eq!(
        start(second, two, json!({"context":"queue","repeat":"all"})).await["next_id"],
        three
    );
    assert_eq!(
        start(second, three, json!({"context":"queue","repeat":"all"})).await["previous_id"],
        two
    );
    assert_eq!(
        api.get("/v1/profile/queue").await["entries"]["active"]["index"],
        0
    );
    play(
        api,
        two,
        "start",
        json!({"context":"queue","member":one}),
        404,
    )
    .await;
    replace(api, &[one, three], Some("album_playback")).await;
    assert_eq!(order(api, one, json!({}), 200).await["next_id"], three);
    order(api, two, json!({}), 404).await;
    play(api, two, "start", json!({"context":"queue"}), 404).await;
    assert_eq!(
        start(api, one, json!({"context":"queue"})).await["loudness"]["gain_db"].as_f64(),
        Some(-2.0)
    );
    assert_eq!(
        count(
            db,
            "SELECT count(*) FROM account_items WHERE position_unit IS NOT NULL"
        )
        .await,
        1
    );
}

async fn spoken(clients: &Clients<'_>, db: &PgPool, long: &str, parts: &str) {
    let Clients {
        player: api,
        second,
        other,
    } = clients;
    let first = start(api, long, json!({})).await;
    assert_eq!(first["chapter"]["number"], 1);
    assert_eq!(first["total"], 213);
    let chapters = api
        .get(&format!("/v1/items/{long}/chapters?offset=200"))
        .await["items"]
        .take();
    let current = &chapters[1]["id"];
    observe(api, long, 370, "ms", json!({"chapter_id":current})).await;
    let resumed = play(second, long, "resume", json!({}), 201).await;
    assert_eq!(resumed["chapter"]["id"], *current);
    assert_eq!(resumed["index"], 201);
    assert_eq!(resumed["position_ms"], 370);
    assert_eq!(resumed["file_position_ms"], 201_370);
    assert_eq!(resumed["previous_id"], chapters[0]["id"]);
    assert_eq!(resumed["next_id"], chapters[2]["id"]);
    assert_eq!(resumed["file_id"], first["file_id"]);
    assert_eq!(
        start(api, long, json!({"member":current})).await["file_position_ms"],
        201_000
    );
    assert_eq!(
        play(other, long, "resume", json!({}), 201).await["index"],
        0
    );
    play(api, parts, "start", json!({"member":current}), 404).await;
    let chapter = start(api, parts, json!({})).await;
    let last = start(api, parts, json!({"member":chapter["next_id"]})).await;
    assert_ne!(last["file_id"], chapter["file_id"]);
    assert_eq!(last["file_position_ms"], 0);
    assert!(last["next_id"].is_null());
    assert_eq!(last["previous_id"], chapter["chapter"]["id"]);
    replace(api, &[text(&last["chapter"]["id"]), text(current)], None).await;
    assert_eq!(
        start(api, long, json!({"context":"queue","member":current})).await["previous_id"],
        last["chapter"]["id"]
    );
    let order = api
        .request(
            Method::POST,
            "/v1/play/audio/order",
            Some(&json!({"item":long,"intent":"resume"})),
            200,
        )
        .await;
    assert_eq!(order["member"], *current);
    assert_eq!(order["next_id"], resumed["next_id"]);
    api.request(
        Method::POST,
        "/v1/play/audio/order",
        Some(&json!({"item":parts,"member":current,"intent":"resume","context":"queue"})),
        404,
    )
    .await;
    assert_eq!(
        count(
            db,
            "SELECT count(*) FROM account_items WHERE position_unit IS NOT NULL"
        )
        .await,
        2
    );
}

struct Reports<'a> {
    ticket: &'a Value,
    file: &'a Value,
    route: String,
    stamps: &'a [String],
}
impl Reports<'_> {
    async fn save(
        &self,
        api: &Api<'_>,
        sample: (usize, i64, i64),
        extra: Value,
        code: u16,
    ) -> Value {
        let (seq, heard, position) = sample;
        let mut body = json!({"file_id":self.file,"playback_id":self.ticket,"unit":"ms","observed_at":self.stamps[seq],"position":position,"listened_ms":heard});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        api.request(Method::PUT, &self.route, Some(&body), code)
            .await
    }
}

pub(super) async fn age(db: &PgPool, playback: &Value) {
    sqlx::query("UPDATE playbacks SET created_at=now()-interval '10 seconds' WHERE id=$1")
        .bind(id(&playback["id"]))
        .execute(db)
        .await
        .unwrap();
}

async fn play_counts(clients: &Clients<'_>, db: &PgPool, [one, two, _]: [&str; 3]) {
    let Clients {
        player: api,
        second,
        ..
    } = clients;
    let stamps: Vec<String> = sqlx::query_scalar(
        r#"SELECT to_char((now()-interval '10 seconds'+make_interval(secs=>i)) AT TIME ZONE 'UTC',
        'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') FROM generate_series(0,7) i ORDER BY i"#,
    )
    .fetch_all(db)
    .await
    .unwrap();
    let song = start(api, one, json!({})).await;
    let playback = &song["playback"];
    let route = format!("/v1/items/{one}/progress?return_item=true");
    let reports = Reports {
        ticket: &playback["id"],
        file: &song["file_id"],
        route: route.clone(),
        stamps: &stamps,
    };
    reports.save(second, (1, 2000, 1000), json!({}), 404).await;
    reports
        .save(api, (1, 2000, 1000), json!({"file_id":Uuid::new_v4()}), 404)
        .await;
    reports.save(api, (1, -1, 2000), json!({}), 400).await;
    api.request(Method::PUT,&format!("/v1/items/{two}/progress"),Some(&json!({"file_id":song["file_id"],"playback_id":playback["id"],"unit":"ms","position":5,"observed_at":stamps[0],"listened_ms":0})),404).await;
    age(db, playback).await;
    assert_eq!(
        reports.save(api, (1, 0, 5900), json!({}), 200).await["play_count"],
        0
    );
    assert_eq!(
        reports.save(api, (2, 2900, 5600), json!({}), 200).await["play_count"],
        0
    );
    api.media(text(&playback["url"])).await;
    assert_eq!(
        reports.save(api, (3, 2999, 5900), json!({}), 200).await["play_count"],
        0
    );
    let report = || reports.save(api, (4, 3000, 3200), json!({}), 200);
    let (a, b) = tokio::join!(report(), report());
    assert_eq!(a["play_count"], 1);
    assert_eq!(b["play_count"], 1);
    assert_eq!(
        reports.save(api, (3, 3500, 200), json!({}), 200).await["position"],
        0
    );
    assert_eq!(
        reports
            .save(api, (5, 4000, 6000), json!({"finished":true}), 200)
            .await["play_count"],
        1
    );
    let history = second.get("/v1/profile/history").await;
    let record = history["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == one)
        .unwrap();
    assert_eq!(record["play_count"], 1);
    assert!(record["last_played_at"].as_str().is_some());
    finish(api, playback).await;
    reports.save(api, (6, 4300, 5000), json!({}), 404).await;
    let song = start(api, one, json!({})).await;
    let playback = &song["playback"];
    age(db, playback).await;
    api.media(text(&playback["url"])).await;
    observe(second, one, 1400, "ms", json!({})).await;
    let reports = Reports {
        ticket: &playback["id"],
        file: &song["file_id"],
        route,
        stamps: &stamps,
    };
    let late = reports.save(api, (7, 3300, 4500), json!({}), 200).await;
    assert_eq!(late["play_count"], 2);
    assert_eq!(late["position"], 0);
}

const FIRST_PRESSING: &str = "11111111-1111-4111-8111-111111111111";
const REMASTER: &str = "22222222-2222-4222-8222-222222222222";

async fn tone(path: &Path, number: usize, release: &str, depth: &str, rate: u32, gain: i32) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut command = Command::new("ffmpeg");
    command
        .args(["-v", "error", "-nostdin", "-f", "lavfi", "-i"])
        .arg(format!(
            "sine=frequency={}:duration=3:sample_rate={rate}",
            250 * number
        ))
        .args(["-c:a", "flac", "-sample_fmt", depth]);
    for tag in [
        format!("track={number}"),
        format!("title=Tone {number}"),
        "artist=Sine".into(),
        "album=Waves".into(),
        format!("MUSICBRAINZ_ALBUMID={release}"),
        format!("REPLAYGAIN_ALBUM_GAIN={gain} dB"),
    ] {
        command.arg("-metadata").arg(tag);
    }
    command.arg(path);
    stdout(
        command_output(command, Duration::from_secs(30)).await,
        "generate an edition track",
        true,
    );
}

async fn queue_op(api: &Api<'_>, op: &str, mut fields: Value, code: u16) -> Value {
    if op == "replace" {
        fields["expected_revision"] =
            api.get("/v1/profile/queue?format=operations").await["revision"].take();
    }
    fields["op"] = json!(op);
    fields["op_id"] = json!(Uuid::now_v7());
    api.request(Method::POST, "/v1/profile/queue/ops", Some(&fields), code)
        .await
}

/// The chosen file of each queued track, as stored.
async fn chosen(db: &PgPool) -> BTreeMap<Uuid, Uuid> {
    sqlx::query_as(
        "SELECT i.entity_id,i.bookmark_file_id FROM list_items i JOIN lists l ON l.origin='saved' AND l.id=i.list_id
         JOIN entities e ON e.id=i.entity_id AND e.kind='track'
         WHERE i.origin='saved' AND l.type='queue' AND i.bookmark_file_id IS NOT NULL AND NOT i.queue_removed",
    )
    .fetch_all(db)
    .await
    .unwrap()
    .into_iter()
    .collect()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn editions_play_their_own_files() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let workers = Service::new(url.clone());
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let music = root.path().join("music");
    // The first pressing sounds better. The remaster has every track, so the
    // album page lists it first.
    let folder = music.join("Sine/Waves");
    let pressing = |number: usize| folder.join(format!("{number:02} - Tone {number}.flac"));
    let remaster = |number: usize| folder.join(format!("{number:02} - Tone {number} (2).flac"));
    for number in 1..=3 {
        tone(&remaster(number), number, REMASTER, "s16", 44_100, -5).await;
        if number < 3 {
            tone(&pressing(number), number, FIRST_PRESSING, "s32", 96_000, -2).await;
        }
    }
    make_audio(&root.path().join("spoken")).await;
    tone(
        &root.path().join("private/Other/Else/01 - Tone 1.flac"),
        1,
        REMASTER,
        "s16",
        44_100,
        0,
    )
    .await;
    for (name, kind) in [
        ("music", "music"),
        ("spoken", "audiobooks"),
        ("private", "music"),
    ] {
        let path = root.path().join(name);
        service
            .cli(&["library", "add", name, kind, path.to_str().unwrap()])
            .await;
        service.cli(&["library", "scan", name]).await;
    }
    let owner = service.account("listener", "music").await;
    service.cli(&["user", "grant", "listener", "spoken"]).await;
    let manager = service.create_account("manager", true).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let second = Api::login(&service, &server, &owner).await;
    let admin = Api::login(&service, &server, &manager).await;

    let files: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT x.entity_id,f.id,f.path FROM entity_files x JOIN library_files f ON f.id=x.file_id
         JOIN libraries l ON l.id=f.library_id WHERE l.name='music' AND f.class='primary'
         ORDER BY f.path",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(files.len(), 5, "{files:?}");
    let find = |number: usize, second_pressing: bool| {
        let prefix = format!("{number:02} - ");
        files
            .iter()
            .find(|row| row.2.contains(&prefix) && row.2.ends_with("(2).flac") == second_pressing)
            .map(|row| (row.0, row.1))
            .unwrap()
    };
    let [one, two, three] = [1, 2, 3].map(|number| find(number, true).0);
    assert_eq!(find(1, false).0, one, "editions share their tracks");
    assert_eq!(find(2, false).0, two, "editions share their tracks");
    let new = [1, 2, 3].map(|number| find(number, true).1);
    let old = [1, 2].map(|number| find(number, false).1);

    let parent: Uuid = sqlx::query_scalar("SELECT parent_id FROM entities WHERE id=$1")
        .bind(one)
        .fetch_one(&db)
        .await
        .unwrap();
    let detail = api.get(&format!("/v1/items/{parent}")).await;
    let editions = detail["music"]["editions"].as_array().unwrap();
    assert_eq!(editions.len(), 2);
    assert_eq!(editions[0]["preferred"], true);
    assert_eq!(editions[0]["release_id"], REMASTER);

    let plays = async |api: &Api<'_>, track: Uuid, file: Uuid, gain: f64| {
        let extra = json!({"context":"queue"});
        let played = start(api, &track.to_string(), extra).await;
        assert_eq!(id(&played["file_id"]), file, "{played}");
        assert_eq!(played["loudness"]["mode"], "album");
        assert_eq!(played["loudness"]["gain_db"], gain);
        finish(api, &played["playback"]).await;
    };

    // Without a choice the best file of each track plays, in the queue and in
    // the album. The preferred edition lacks it for the first two.
    queue_op(
        &api,
        "replace",
        json!({"items":[one,two,three],"index":0,"purpose":"album_playback"}),
        200,
    )
    .await;
    for (track, file, gain) in [
        (one, old[0], -2.0),
        (two, old[1], -2.0),
        (three, new[2], -5.0),
    ] {
        plays(&api, track, file, gain).await;
        let played = start(&api, &parent.to_string(), json!({"member":track})).await;
        assert_eq!(id(&played["file_id"]), file);
        finish(&api, &played["playback"]).await;
    }

    // Only a playable file of a track in the same operation can be chosen.
    let foreign: Uuid = sqlx::query_scalar(
        "SELECT f.id FROM library_files f JOIN libraries l ON l.id=f.library_id
         WHERE l.name='private' AND f.class='primary'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let spoken: Uuid = sqlx::query_scalar(
        "SELECT f.id FROM library_files f JOIN libraries l ON l.id=f.library_id
         WHERE l.name='spoken' AND f.path LIKE '%Chapter 02%'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    for files in [
        json!([Uuid::new_v4()]),
        json!([foreign]),
        json!([spoken]),
        json!([new[2]]),
        json!([old[0], new[0]]),
        json!(vec![old[0]; 501]),
    ] {
        let refused = queue_op(&api, "append", json!({"items":[one],"files":files}), 400).await;
        assert_eq!(refused["code"], "invalid_input");
    }

    // A chosen edition wins over better files, on both devices.
    queue_op(
        &api,
        "replace",
        json!({"items":[one,two,three],"index":0,"purpose":"album_playback","files":new}),
        200,
    )
    .await;
    for device in [&api, &second] {
        for (track, file) in [one, two, three].into_iter().zip(new) {
            plays(device, track, file, -5.0).await;
        }
    }
    queue_op(
        &api,
        "replace",
        json!({"items":[one,two,three],"index":0,"purpose":"album_playback","files":old}),
        200,
    )
    .await;
    let both = BTreeMap::from([(one, old[0]), (two, old[1])]);
    assert_eq!(chosen(&db).await, both);
    for device in [&api, &second] {
        plays(device, one, old[0], -2.0).await;
        plays(device, two, old[1], -2.0).await;
        // The chosen edition lacks the third track.
        plays(device, three, new[2], -5.0).await;
    }
    let shown = api.get("/v1/profile/queue?format=operations").await;
    assert!(!shown.to_string().contains(&old[0].to_string()), "{shown}");

    // The choice follows its track through queue edits.
    queue_op(&api, "move", json!({"item":three,"before":two}), 200).await;
    assert_eq!(chosen(&db).await, both);
    queue_op(&api, "remove", json!({"item":three}), 200).await;
    queue_op(&api, "append", json!({"items":[three,two]}), 200).await;
    queue_op(
        &api,
        "shuffle_upcoming",
        json!({"seed":7,"expected_current":one}),
        200,
    )
    .await;
    queue_op(
        &api,
        "unshuffle_upcoming",
        json!({"expected_current":one}),
        200,
    )
    .await;
    assert_eq!(chosen(&db).await, both);
    queue_op(
        &api,
        "insert_next",
        json!({"items":[two],"expected_current":one}),
        200,
    )
    .await;
    assert_eq!(chosen(&db).await, BTreeMap::from([(one, old[0])]));
    plays(&api, two, old[1], -2.0).await;
    let changed = queue_op(&api, "append", json!({"items":[two],"files":[old[1]]}), 200).await;
    assert_eq!(changed["unchanged"], false);
    assert_eq!(chosen(&db).await, both);
    queue_op(&api, "replace", json!({"items":[one,two],"index":0}), 200).await;
    assert!(chosen(&db).await.is_empty());

    // Audiobook chapters keep their own use of the column.
    let chapters: Vec<Uuid> = sqlx::query_scalar(
        "SELECT f.id FROM library_files f JOIN libraries l ON l.id=f.library_id
         WHERE l.name='spoken' AND f.path LIKE '%Chapter%' ORDER BY f.path",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    queue_op(
        &api,
        "replace",
        json!({"items":[one,two,chapters[1]],"index":0,"purpose":"album_playback",
               "files":[old[0],old[1]]}),
        200,
    )
    .await;
    let book: Uuid =
        sqlx::query_scalar("SELECT x.entity_id FROM entity_files x WHERE x.file_id=$1")
            .bind(chapters[1])
            .fetch_one(&db)
            .await
            .unwrap();
    let chapter = async || {
        let extra = json!({"context":"queue","member":chapters[1]});
        let played = start(&second, &book.to_string(), extra).await;
        assert_eq!(id(&played["chapter"]["id"]), chapters[1]);
        assert_eq!(id(&played["file_id"]), chapters[1]);
        finish(&second, &played["playback"]).await;
    };
    chapter().await;

    // A file that is gone falls back, before and after the scan notices.
    fs::remove_file(pressing(1)).unwrap();
    plays(&api, one, new[0], -5.0).await;
    service.cli(&["library", "scan", "music"]).await;
    plays(&api, one, new[0], -5.0).await;
    plays(&api, two, old[1], -2.0).await;

    // The scan forgot the replaced file and keeps the track queued.
    let missing = async |library: &str| -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM library_files f JOIN libraries l ON l.id=f.library_id
             WHERE l.name=$1 AND f.status='missing'",
        )
        .bind(library)
        .fetch_one(&db)
        .await
        .unwrap()
    };
    assert_eq!(missing("music").await, 0);
    assert_eq!(chosen(&db).await, BTreeMap::from([(two, old[1])]));
    assert_eq!(
        api.get("/v1/profile/queue?format=operations").await["entries"]["active"]["items"],
        json!([one, two, chapters[1]])
    );
    plays(&api, one, new[0], -5.0).await;
    chapter().await;

    // A queued chapter still keeps its missing file.
    fs::remove_file(root.path().join("spoken/Separately Spoken/Chapter 02.m4a")).unwrap();
    service.cli(&["library", "scan", "spoken"]).await;
    let worker = workers.start("worker").await;
    clean(&admin, "missing_files").await;
    worker.stop().await;
    assert_eq!(missing("spoken").await, 1);

    // Of two files of a song, the one that opens plays. When none opens, the
    // answer is that of a song with one file.
    queue_op(
        &api,
        "replace",
        json!({"items":[two],"index":0,"purpose":"album_playback"}),
        200,
    )
    .await;
    // A scan and an analysis hold the library while they write. A start does not
    // wait for that.
    let mut writing = db.begin().await.unwrap();
    sqlx::query("SELECT id FROM libraries FOR NO KEY UPDATE")
        .execute(&mut *writing)
        .await
        .unwrap();
    let started = plays(&api, two, old[1], -2.0);
    tokio::time::timeout(Duration::from_secs(10), started)
        .await
        .expect("a start beside a scan");
    writing.rollback().await.unwrap();
    fs::rename(pressing(2), root.path().join("away.flac")).unwrap();
    plays(&api, two, new[1], -5.0).await;
    fs::rename(remaster(2), root.path().join("gone.flac")).unwrap();
    let extra = json!({"context":"queue"});
    let refused = play(&api, &two.to_string(), "start", extra, 409).await;
    assert_eq!(refused["code"], "rescan_required");
    server.stop().await;
}
