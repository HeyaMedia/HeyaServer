//! Guests in a credit such as "N, X, Y" on an album by N: a name is linked only
//! when it can mean one artist, or when only one of the name shares a credit
//! with N. An unproven one is looked at again.

use std::{
    collections::HashMap,
    fs,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::{Path, Query},
    http::StatusCode,
    routing,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::play_tracks::ffmpeg;
use super::support::{Postgres, Service};

const NORTH: &str = "11111111-aaaa-4aaa-8aaa-111111111111";
const HARBOUR: &str = "22222222-aaaa-4aaa-8aaa-222222222222";
const TIDE: &str = "33333333-aaaa-4aaa-8aaa-333333333333";
const OTHER_TIDE: &str = "44444444-aaaa-4aaa-8aaa-444444444444";

/// The artists of this name. Two are named "Tide".
fn hits(name: &str) -> Vec<Value> {
    let ids: &[&str] = match name.to_lowercase().as_str() {
        "north" => &[NORTH],
        "harbour" => &[HARBOUR],
        "tide" => &[TIDE, OTHER_TIDE],
        _ => &[],
    };
    ids.iter()
        .map(|id| json!({"id":id,"musicbrainz":id,"kind":"artist","title":name}))
        .collect()
}

/// The artists named "Tide" that share a credit with North. None: the service
/// does not know the question yet.
type Shared = Arc<Mutex<Option<Vec<&'static str>>>>;

/// A metadata service that only answers searches and who is a guest, and has no
/// changes.
async fn catalogue(shared: Shared) -> String {
    let feed = |list: &'static str| {
        let stream = Uuid::new_v4();
        routing::get(move || async move {
            let mut page = json!({"stream_id":stream,"head":0,"next":0});
            page[list] = json!([]);
            Json(page)
        })
    };
    let search = routing::get(|Query(sent): Query<HashMap<String, String>>| async move {
        Json(hits(&sent["q"]))
    });
    let guests = routing::get(
        move |Path(artist): Path<String>, Query(sent): Query<HashMap<String, String>>| async move {
            assert_eq!((artist.as_str(), sent["name"].as_str()), (NORTH, "Tide"));
            let found = shared
                .lock()
                .unwrap()
                .clone()
                .ok_or(StatusCode::NOT_FOUND)?;
            Ok::<_, StatusCode>(Json(json!({"artist_id":artist,"guests":found})))
        },
    );
    let app = Router::new()
        .route("/v1/artists/{id}/guests", guests)
        .route("/v1/changes", feed("changes"))
        .route("/v1/completions", feed("completions"))
        .route("/v1/search", search);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

/// Match an artist of the library, as a lookup would.
async fn matched(db: &PgPool, name: &str, id: &str) {
    let entity: Uuid =
        sqlx::query_scalar("SELECT id FROM entities WHERE kind='artist' AND title=$1")
            .bind(name)
            .fetch_one(db)
            .await
            .unwrap();
    sqlx::query(
        "UPDATE entity_metadata SET match_state='ready',provider_entity_key=$2::uuid,
             refreshed_at=now(),next_retry_at=NULL WHERE entity_id=$1",
    )
    .bind(entity)
    .bind(id)
    .execute(db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO entities_details(entity_id,key,value) VALUES($1,'musicbrainz',$2)")
        .bind(entity)
        .bind(id)
        .execute(db)
        .await
        .unwrap();
}

/// The split credit of the song: each name, its join phrase and its ID.
async fn credit(db: &PgPool) -> Vec<(String, String, Option<String>)> {
    sqlx::query_as(
        "SELECT c.name,coalesce(c.join_phrase,''),c.musicbrainz_key::text
         FROM music_contributors c JOIN entities e ON e.id=c.entity_id AND e.title='Guests'
         WHERE c.source='local' AND c.label='joint_artist' ORDER BY c.ordinal",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

/// The names that wait for proof, and whether one was seen and proved nothing.
async fn waiting(db: &PgPool) -> Vec<(String, bool)> {
    sqlx::query_as("SELECT name,seen FROM credit_guests ORDER BY name")
        .fetch_all(db)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn a_guest_is_linked_when_one_artist_has_the_name() {
    let pg = Postgres::with_storage("512m").await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let root = data.path().join("music");
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    let shared = Shared::default();
    service.setting("HEYA_METADATA_URL", catalogue(shared.clone()).await);
    service.setting("HEYA_METADATA_TOKEN", "guest-fixture");
    service.cli(&["migrate"]).await;
    // Tags without a track number are not trusted.
    for (number, (owner, title, artist)) in [
        ("North", "Alone", "North"),
        ("North", "Guests", "North, Harbour, Tide"),
        ("Harbour", "Pier", "Harbour"),
        ("Tide", "Low", "Tide"),
    ]
    .into_iter()
    .enumerate()
    {
        let folder = root.join(owner).join(format!("{owner} Album"));
        fs::create_dir_all(&folder).unwrap();
        let tags = [
            format!("title={title}"),
            format!("artist={artist}"),
            format!("album_artist={owner}"),
            format!("album={owner} Album"),
            format!("track={}", number + 1),
        ];
        let mut args = vec!["-f", "lavfi", "-i", "sine", "-t", "1"];
        for tag in &tags {
            args.extend(["-metadata", tag]);
        }
        ffmpeg(&args, &folder.join(format!("{title}.flac"))).await;
    }
    service
        .json(&["library", "add", "Music", "music", root.to_str().unwrap()])
        .await;
    service
        .json(&["library", "scan", "Music", "--probe-limit", "0"])
        .await;
    service
        .json(&["library", "probe", "Music", "--limit", "10"])
        .await;
    let song = "SELECT id FROM entities WHERE kind='track' AND title='Guests'";
    let before: Uuid = sqlx::query_scalar(song).fetch_one(&db).await.unwrap();

    // Every lookup is over, and only the album artist was found.
    sqlx::query(
        "INSERT INTO entity_metadata(entity_id,kind,match_state,refreshed_at)
         SELECT id,kind,'no_match',now() FROM entities
         ON CONFLICT(entity_id) DO UPDATE SET match_state='no_match',next_retry_at=NULL,
             refreshed_at=now()",
    )
    .execute(&db)
    .await
    .unwrap();
    matched(&db, "North", NORTH).await;
    service.cli(&["metadata", "sync"]).await;
    let id = |id: &str| Some(id.to_owned());
    let part = |name: &str, join: &str, mbid| (name.to_owned(), join.to_owned(), mbid);
    assert_eq!(
        credit(&db).await,
        [part("North", ", Harbour, Tide", id(NORTH))]
    );
    let names = |harbour, tide| [("harbour".to_owned(), harbour), ("tide".to_owned(), tide)];
    assert_eq!(waiting(&db).await, names(false, false));

    // Both guests are matched later. "Tide" can still mean two artists.
    matched(&db, "Harbour", HARBOUR).await;
    matched(&db, "Tide", TIDE).await;
    service.cli(&["metadata", "sync"]).await;
    let linked = [
        part("North", ", ", id(NORTH)),
        part("Harbour", ", Tide", id(HARBOUR)),
    ];
    assert_eq!(credit(&db).await, linked);
    assert_eq!(waiting(&db).await, [("tide".to_owned(), true)]);
    let after: Uuid = sqlx::query_scalar(song).fetch_one(&db).await.unwrap();
    assert_eq!(after, before);

    // Another look long after changes nothing, and its time is noted. Neither
    // both artists of the name nor the other one prove the one we have.
    let look = async || {
        sqlx::query("UPDATE credit_guests SET checked_at='-infinity'")
            .execute(&db)
            .await
            .unwrap();
        service.cli(&["metadata", "sync"]).await;
    };
    for found in [
        None,
        Some(vec![TIDE, OTHER_TIDE]),
        Some(vec![OTHER_TIDE]),
        Some(vec![]),
    ] {
        *shared.lock().unwrap() = found.clone();
        look().await;
        assert_eq!(credit(&db).await, linked, "{found:?}");
        let fresh: bool = sqlx::query_scalar(
            "SELECT bool_and(checked_at>now()-interval '1 hour') FROM credit_guests",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(fresh, "{found:?}");
    }

    // Only ours shares a credit with North.
    *shared.lock().unwrap() = Some(vec![TIDE]);
    look().await;
    assert_eq!(
        credit(&db).await,
        [
            part("North", ", ", id(NORTH)),
            part("Harbour", ", ", id(HARBOUR)),
            part("Tide", "", id(TIDE)),
        ]
    );
    assert_eq!(waiting(&db).await, []);
    let after: Uuid = sqlx::query_scalar(song).fetch_one(&db).await.unwrap();
    assert_eq!(after, before);
}
