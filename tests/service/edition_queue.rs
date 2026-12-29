use std::time::Duration;

use axum::{Json, Router, routing::get};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Postgres, Service};

/// The queue row of an album: its state, and whether it is due within the next
/// quarter of an hour but not yet.
async fn queued(db: &PgPool, album: u128) -> Option<(String, bool)> {
    sqlx::query_as(
        "SELECT input_state,due_at>now() AND due_at<now()+interval '15 minutes'
         FROM steps WHERE family='check' AND step='album_edition:1' AND entity_id=$1",
    )
    .bind(Uuid::from_u128(album))
    .fetch_optional(db)
    .await
    .unwrap()
}

async fn until(db: &PgPool, album: u128) {
    for _ in 0..600 {
        if queued(db, album).await.is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("album {album} was not queued");
}

async fn song(db: &PgPool, album: u128, song: u128) {
    sqlx::query(
        "WITH song AS (
             INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,
                 kind,parent_id,duration_ms)
             SELECT $2,library_id,$2::text,'Song','song','Song','track',id,200000
             FROM entities WHERE id=$1 RETURNING id)
         INSERT INTO entity_specs(kind,disc_number,id) SELECT 'track',1,id FROM song",
    )
    .bind(Uuid::from_u128(album))
    .bind(Uuid::from_u128(song))
    .execute(db)
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn albums_are_queued_to_be_compared_when_their_songs_change() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    // Nothing but the queue is looked at: the service has nothing to say.
    let app = Router::new().route(
        "/v1/changes",
        get(|| async {
            Json(json!({"stream_id":Uuid::from_u128(9),"head":0,"next":0,"changes":[]}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.setting("HEYA_METADATA_URL", origin);
    service.cli(&["migrate"]).await;
    let folder = data.path().join("Music");
    std::fs::create_dir_all(&folder).unwrap();
    service
        .json(&["library", "add", "Music", "music", folder.to_str().unwrap()])
        .await;

    sqlx::raw_sql(
        "WITH artist AS (
             INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
             SELECT md5('artist')::uuid,id,'artist','Artist','artist','Artist','artist'
             FROM libraries RETURNING id)
         INSERT INTO entity_specs(kind,id) SELECT 'artist',id FROM artist",
    )
    .execute(&db)
    .await
    .unwrap();
    let [late, judged, kept, chosen] = [1u128, 2, 3, 4];
    for album in [late, judged, kept, chosen] {
        sqlx::query(
            "WITH album AS (
                 INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,
                     parent_id)
                 SELECT $1,id,$1::text,'Album','album','Album','album',md5('artist')::uuid
                 FROM libraries
                 RETURNING id,library_id),
             row AS (
                 INSERT INTO entity_specs(kind,id,primary_artist_id)
                 SELECT 'album',id,md5('artist')::uuid FROM album)
             INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key,
                 review_choice_key)
             SELECT id,'ready',$2,CASE WHEN $3 THEN $2 END FROM album
             ON CONFLICT(entity_id) DO UPDATE SET match_state=excluded.match_state,
                 provider_entity_key=excluded.provider_entity_key,
                 review_choice_key=excluded.review_choice_key",
        )
        .bind(Uuid::from_u128(album))
        .bind(Uuid::from_u128(100 + album))
        .bind(album == chosen)
        .execute(&db)
        .await
        .unwrap();
        song(&db, album, 10 * album).await;
    }
    // One was compared by other songs than it has now, one is kept as it is.
    sqlx::query(
        "INSERT INTO album_editions(album_id,songs,fitting,tied,state,files_version)
         VALUES($1,1,1,false,'all','before'),($2,1,0,false,'kept','before')",
    )
    .bind(Uuid::from_u128(judged))
    .bind(Uuid::from_u128(kept))
    .execute(&db)
    .await
    .unwrap();

    let running = service.start("worker").await;
    until(&db, late).await;
    until(&db, judged).await;
    running.stop().await;
    for album in [late, judged] {
        assert_eq!(queued(&db, album).await, Some((String::new(), true)));
    }
    assert_eq!(queued(&db, kept).await, None);
    assert_eq!(queued(&db, chosen).await, None);

    // A song that comes in later is seen by the next round, and the album waits
    // anew.
    sqlx::query("DELETE FROM steps WHERE family='check' AND step='album_edition:1'")
        .execute(&db)
        .await
        .unwrap();
    for (album, id) in [(judged, 21), (kept, 31)] {
        song(&db, album, id).await;
    }
    let running = service.start("worker").await;
    until(&db, judged).await;
    until(&db, late).await;
    running.stop().await;
    assert_eq!(queued(&db, judged).await, Some((String::new(), true)));
    assert_eq!(queued(&db, kept).await, None);
    upstream.abort();
}
