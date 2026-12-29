//! Playback on a speaker with `AirPlay` 2. A stand-in on this computer keeps what
//! it would have played.
use std::time::Duration;

use heya_airplay::{RATE, testing::StandIn};
use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    casting::{command, player, titles},
    play_audio::album,
    support::{Api, Postgres, Service, eventually},
};

fn seconds(there: &StandIn) -> f64 {
    let heard = there.heard().stretches();
    heard.iter().map(Vec::len).sum::<usize>() as f64 / f64::from(RATE * 2)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn a_speaker_plays_an_album_and_loses_nothing_in_a_pause() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_TEST_CAST_STANDIN", "1");
    let (music, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    album(music.path()).await;
    // A cover that such speakers cannot read as it is.
    let cover = image::RgbImage::from_pixel(900, 900, image::Rgb([200, 30, 90]));
    let path = music.path().join("Sine/Waves/cover.png");
    cover.save(path).unwrap();
    service.cli(&["migrate"]).await;
    let root = music.path().to_str().unwrap();
    service
        .cli(&["library", "add", "songs", "music", root])
        .await;
    service.cli(&["library", "scan", "songs"]).await;
    let songs = titles(&db, "track").await;
    let owner = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "songs"]).await;
    let there = StandIn::start().await.unwrap();
    let nearby = "/v1/players/nearby";
    let report = |server: &str| {
        json!({"server": server, "devices": [{"kind": "airplay", "key": "AA:BB:CC", "name": "Den",
            "model": "A speaker", "address": "127.0.0.1", "port": there.speaker.port(),
            "video": false}]})
    };

    // Without a clock no such speaker is offered.
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let near = report(&server.url(""));
    api.request(Method::PUT, nearby, Some(&near), 204).await;
    let players = api.get("/v1/players").await["players"].take();
    assert!(!players.to_string().contains("A speaker"), "{players}");
    server.stop().await;

    service.setting("HEYA_CLOCK", there.clock.to_string());
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let near = report(&server.url(""));
    api.request(Method::PUT, nearby, Some(&near), 204).await;
    let own = player(&api, |_| true).await;
    assert_eq!(
        (&own["name"], &own["video"]),
        (&json!("Den"), &json!(false))
    );
    let id = own["id"].as_str().unwrap().to_owned();
    let start = async || {
        let queue = api.get("/v1/profile/queue?format=operations").await;
        let queue = json!({"op_id": Uuid::now_v7(), "op": "replace", "items": songs, "index": 0,
            "purpose": "album_playback", "expected_revision": queue["revision"]});
        let path = "/v1/profile/queue/ops";
        api.request(Method::POST, path, Some(&queue), 200).await;
        command(&api, &id, json!({"command": "start", "position_ms": 0})).await;
    };
    let sounds = |song: Uuid| {
        move |p: &Value| p["item"] == json!(song) && p["paused"] == false && p["state"] == "ready"
    };

    // It begins as loud as the speaker says that it is.
    start().await;
    let first = player(&api, sounds(songs[0])).await;
    assert!(
        (first["volume"].as_f64().unwrap() - 0.2).abs() < 0.01,
        "{first}"
    );
    command(&api, &id, json!({"command": "volume", "level": 0.5})).await;
    eventually("the speaker is louder", async || {
        (there.heard().volume == -15.0).then_some(())
    })
    .await;

    // A pause is silent at once, though the speaker had more, and nothing of
    // that is lost or heard twice.
    eventually("two seconds are heard", async || {
        (seconds(&there) > 2.0).then_some(())
    })
    .await;
    // Its screen says what is heard.
    eventually("the screen shows the song", async || {
        let heard = there.heard();
        let (kind, bytes) = heard.picture.as_ref()?;
        let place = heard.place()?;
        assert_eq!(heard.song.title, "Tone 1");
        assert_eq!(
            (heard.song.artist.as_str(), heard.song.album.as_str()),
            ("Sine", "Waves")
        );
        assert_eq!(kind, "image/jpeg");
        let picture = image::load_from_memory(bytes).unwrap();
        assert_eq!((picture.width(), picture.height()), (480, 480));
        assert!((place.1 - 6.0).abs() < 0.1, "{place:?}");
        Some(())
    })
    .await;
    let shown = there.heard().place().unwrap().0;
    let sounds_at = seconds(&there);
    assert!((shown - sounds_at).abs() < 0.6, "{shown} {sounds_at}");
    command(&api, &id, json!({"command": "pause"})).await;
    let rests = player(&api, |p| p["paused"] == true).await;
    let heard = seconds(&there);
    let place = rests["position_ms"].as_f64().unwrap() / 1000.0;
    assert!((place - heard).abs() < 0.6, "{place} {heard}");
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!((seconds(&there) - heard).abs() < 0.1);
    command(&api, &id, json!({"command": "play"})).await;
    for (number, song) in songs.iter().enumerate() {
        player(&api, sounds(*song)).await;
        // The speaker gets one stream, and yet each name.
        let title = format!("Tone {}", number + 1);
        eventually("the name changes with the song", async || {
            (there.heard().song.title == title).then_some(())
        })
        .await;
    }
    player(&api, |p| p["item"].is_null()).await;
    let whole = seconds(&there);
    assert!((17.95..18.1).contains(&whole), "{whole}");
    let stretches = there.heard().stretches();
    assert!(stretches.len() <= 2);
    // Packets may still arrive when the deck runs out of samples.
    for samples in &stretches {
        for block in samples.as_chunks::<{ RATE as usize / 10 * 2 }>().0 {
            assert!(block.iter().any(|s| s.unsigned_abs() > 64), "silent audio");
        }
    }
    eventually("the speaker is free", async || {
        (!there.heard().open).then_some(())
    })
    .await;
    let plays = "SELECT count(*) FROM play_events WHERE completed";
    let plays: i64 = sqlx::query_scalar(plays).fetch_one(&db).await.unwrap();
    assert_eq!(plays, 3);

    // Whoever takes the speaker keeps it.
    start().await;
    player(&api, sounds(songs[0])).await;
    let before = there.heard().connections;
    there.hang_up();
    player(&api, |p| p["item"].is_null()).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(there.heard().connections, before);

    // A server that starts goes on where the song was.
    start().await;
    player(&api, sounds(songs[0])).await;
    let before = there.heard().connections;
    server.stop().await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    player(&api, |p| p["state"] == "ready" && !p["item"].is_null()).await;
    assert_eq!(there.heard().connections, before + 1);
    server.stop().await;
}
