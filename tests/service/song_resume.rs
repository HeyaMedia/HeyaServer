use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

/// Start a song and report that it has played to 3 s.
async fn heard(api: &Api<'_>, db: &sqlx::PgPool, item: &str, queue: bool) {
    let mut extra = json!({});
    if queue {
        extra["context"] = json!("queue");
    }
    let song = play(api, item, "start", extra).await;
    // A play is recorded from 5 s of listening.
    super::play_audio::age(db, &song["playback"]).await;
    let report = json!({"file_id":song["file_id"],"playback_id":song["playback"]["id"],
        "unit":"ms","position":3000,"finished":false,"observed_at":chrono::Utc::now(),
        "listened_ms":6000});
    let path = format!("/v1/items/{item}/progress");
    api.request(Method::PUT, &path, Some(&report), 204).await;
}

async fn play(api: &Api<'_>, item: &str, intent: &str, extra: Value) -> Value {
    let mut body = json!({"item":item,"intent":intent,
        "profile":{"preset":"native","hls":false,"exclusive":true}});
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    api.request(Method::POST, "/v1/play/audio", Some(&body), 201)
        .await
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn a_song_starts_at_zero_unless_the_queue_waits_in_it() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    super::play_audio::album(&root.path().join("music")).await;
    let path = root.path().join("music");
    let path = path.to_str().unwrap();
    service
        .cli(&["library", "add", "music", "music", path])
        .await;
    service.cli(&["library", "scan", "music"]).await;
    let album: String = sqlx::query_scalar("SELECT id::text FROM entities WHERE kind='album'")
        .fetch_one(&db)
        .await
        .unwrap();
    let songs: Vec<String> = sqlx::query_scalar(
        "SELECT e.id::text FROM entities e JOIN entity_specs t ON t.kind='track' AND t.id=e.id ORDER BY t.track_number",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    let (one, two) = (&songs[0], &songs[1]);
    let account = service.account("listener", "music").await;
    let running = service.start("serve").await;
    let api = Api::login(&service, &running, &account).await;
    let at = |answer: &Value| answer["position_ms"].as_i64().unwrap();
    let waiting =
        async || api.get("/v1/profile/queue").await["entries"]["active"]["position_ms"].clone();
    let queued =
        async |item: &str| at(&play(&api, item, "resume", json!({"context":"queue"})).await);

    // Stopped in a song. Nothing remembers the place for it.
    heard(&api, &db, one, false).await;
    assert_eq!(at(&play(&api, one, "resume", json!({})).await), 0);
    let whole = play(&api, &album, "resume", json!({})).await;
    assert_eq!(
        (&whole["item"]["id"], at(&whole)),
        (&json!(one), 0),
        "{whole}"
    );
    let item = api.get(&format!("/v1/items/{one}")).await;
    assert!(!item.to_string().contains("\"in_progress\""), "{item}");
    let (stored, last): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT position FROM account_items WHERE position_unit IS NOT NULL AND entity_id=$1),
                (SELECT last_position_ms FROM play_events WHERE entity_id=$1)",
    )
    .bind(one.parse::<Uuid>().unwrap())
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!((stored, last), (0, 3000));

    // The queue, opened again while it waits in that song.
    let revision = api.get("/v1/profile/queue").await["revision"].take();
    let set = json!({"revision":revision,"set":{"active":{"items":[one,two],"index":0}}});
    api.request(Method::PATCH, "/v1/profile/queue", Some(&set), 200)
        .await;
    assert_eq!(waiting().await, 0);
    heard(&api, &db, one, true).await;
    assert_eq!(waiting().await, 3000);
    assert_eq!(queued(one).await, 3000);
    // A song that counts as played but goes on keeps its place until its end.
    for (place, waits) in [(140_000, 140_000), (175_000, 0)] {
        sqlx::query(
            "WITH song AS (UPDATE entities SET duration_ms=180000 WHERE id=$1 RETURNING id)
             UPDATE play_events p SET completed=true,last_position_ms=$2 FROM song
             WHERE p.entity_id=song.id",
        )
        .bind(one.parse::<Uuid>().unwrap())
        .bind(place)
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(waiting().await, waits);
    }
    // Another song of the queue is not the waiting one.
    assert_eq!(queued(two).await, 0);

    // Chosen again, it starts at the beginning.
    let choose = json!({"op":"select","item":one,"op_id":Uuid::now_v7()});
    api.request(Method::POST, "/v1/profile/queue/ops", Some(&choose), 200)
        .await;
    assert_eq!(waiting().await, 0);
    assert_eq!(queued(one).await, 0);

    // Another song in between, and the place is gone.
    heard(&api, &db, one, true).await;
    assert_eq!(waiting().await, 3000);
    heard(&api, &db, two, false).await;
    assert_eq!(waiting().await, 0);
    assert_eq!(queued(one).await, 0);

    // The order of an artist's Play, for the next pages of its queue. With no
    // chart from the service it is release and track order.
    let artist: Uuid = sqlx::query_scalar("SELECT id FROM entities WHERE kind='artist'")
        .fetch_one(&db)
        .await
        .unwrap();
    let path = format!("/v1/browse?view=library&group=songs&sort=popular&id={artist}");
    let page = api.get(&path).await;
    // The page also carries the songs' album and artist; the shelf is the list.
    assert_eq!(page["shelves"]["results"], json!(songs), "{page}");
    running.stop().await;
}
