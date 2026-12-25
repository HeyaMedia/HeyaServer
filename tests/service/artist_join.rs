//! Which artist entries of one record become one artist.

use std::{fs, path::Path, time::Duration};

use axum::{Json, Router, routing};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    play_tracks::ffmpeg,
    support::{Postgres, Service},
};

const RECORD: &str = "44444444-4444-4444-4444-444444444444";

/// A metadata service that knows the one record and its two names. Its aliases
/// hold a misspelling too, which proves nothing.
async fn catalogue() -> String {
    let record = json!({"revision":1,"record":{
        "id":RECORD,"language":"en-US","ids":{},"title":"Night Band",
        "aliases":["Nite Band"],"names":["Night Band","Harbour Lights"],
        "detail":{"kind":"artist","data":{}},"genres":[],"ratings":[],"artwork":[],
        "counts":{},"evidence":{},"policy":1
    }});
    // The worker asks in batches. A record that is too large for one is read
    // by itself.
    let batch = routing::post(|Json(sent): Json<Value>| async move {
        let each = |key: &str, status: u16| {
            vec![json!({"status":status}); sent[key].as_array().map_or(0, Vec::len)]
        };
        Json(json!({
            "receipts":each("receipts", 404),
            "lookups":each("lookups", 404),
            "records":each("records", 413),
        }))
    });
    let single = routing::get(move || {
        let record = record.clone();
        let headers = [("etag", "\"1\""), ("x-heya-freshness", "fresh")];
        async move { (headers, Json(record)) }
    });
    let app = Router::new()
        .route("/v1/exchange", batch)
        .route("/v1/catalog/{id}", single);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

async fn song(root: &Path, artist: &str, album: &str) {
    let folder = root.join(artist).join(album);
    fs::create_dir_all(&folder).unwrap();
    let artist = format!("artist={artist}");
    let album = format!("album={album}");
    let args = [
        "-f",
        "lavfi",
        "-i",
        "sine",
        "-t",
        "1",
        "-metadata",
        &artist,
        "-metadata",
        &album,
        "-metadata",
        "title=Song",
        "-metadata",
        "track=1",
    ];
    ffmpeg(&args, &folder.join("01 Song.mp3")).await;
}

/// Give every artist entry the record, as matching would, and these entries a
/// provider's credit that names it.
async fn matched(db: &PgPool, proven: &[&str]) {
    sqlx::query(
        "INSERT INTO entity_metadata(entity_id,kind,match_state,provider_entity_key,refreshed_at)
         SELECT id,'artist','ready',$1,now() FROM entities WHERE kind='artist'
         ON CONFLICT(entity_id) DO UPDATE SET match_state='ready',
             provider_entity_key=excluded.provider_entity_key,refreshed_at=now()",
    )
    .bind(Uuid::parse_str(RECORD).unwrap())
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO music_contributors
             (entity_id,source,ordinal,role,label,name,artist_id,musicbrainz_key)
         SELECT t.id,'provider',0,'performer','artist',r.title,r.id,$1
         FROM entities r JOIN entities a ON a.parent_id=r.id
         JOIN entities t ON t.parent_id=a.id WHERE r.title=ANY($2)
         ON CONFLICT DO NOTHING",
    )
    .bind(Uuid::parse_str(RECORD).unwrap())
    .bind(proven)
    .execute(db)
    .await
    .unwrap();
}

async fn artists(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT title FROM entities WHERE kind='artist' ORDER BY title")
        .fetch_all(db)
        .await
        .unwrap()
}

/// Run a worker until the artists are these.
async fn joined(service: &Service, db: &PgPool, expected: &[&str]) {
    let worker = service.start("worker").await;
    for _ in 0..300 {
        if artists(db).await == expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    worker.stop().await;
    assert_eq!(artists(db).await, expected);
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn entries_of_one_record_join_by_their_names_and_a_new_folder_follows() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let music = data.path().join("music");
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.setting("HEYA_METADATA_URL", &catalogue().await);
    service.setting("HEYA_METADATA_TOKEN", "join-fixture");
    service.cli(&["migrate"]).await;
    song(&music, "Night Band", "First").await;
    song(&music, "Night Band", "Second").await;
    // Another name of the record, and a misspelling that is only an alias.
    song(&music, "Harbour Lights", "Third").await;
    song(&music, "Nite Band", "Fourth").await;
    service
        .json(&["library", "add", "Music", "music", music.to_str().unwrap()])
        .await;
    service.cli(&["library", "scan", "Music"]).await;

    // The misspelling is proven by its credit and still stays apart.
    matched(&db, &["Night Band", "Harbour Lights", "Nite Band"]).await;
    joined(&service, &db, &["Night Band", "Nite Band"]).await;

    // A later scan adds two folders. A spelling of the artist that is there
    // joins it when proven. The other name, back with no proof, does not.
    song(&music, "The Night Band", "Fifth").await;
    song(&music, "Harbour Lights", "Sixth").await;
    service.cli(&["library", "scan", "Music"]).await;
    matched(&db, &["Night Band", "Nite Band", "The Night Band"]).await;
    joined(
        &service,
        &db,
        &["Harbour Lights", "Night Band", "Nite Band"],
    )
    .await;
    let albums: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM entities a JOIN entities r ON r.id=a.parent_id
         WHERE r.title='Night Band'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(albums, 4);
}
