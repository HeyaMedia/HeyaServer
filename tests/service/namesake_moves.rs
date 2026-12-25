//! A whole entry moves to another artist of its name only on the word of
//! releases that MusicBrainz holds, and it can be taken back.

use axum::{
    Json, Router,
    extract::{Path as Segment, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::json;
use sqlx::PgPool;
use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use uuid::Uuid;

use super::support::{Postgres, Service};

// Not padded with one digit: such an ID counts as no MusicBrainz ID.
const BOUND: Uuid = Uuid::from_u128(0x3b1c9f42_7a15_4c8e_9d21_5f6a8b2e41a1);
const OTHER: Uuid = Uuid::from_u128(0x8e42d7a9_1c36_4b5f_a274_c9031d6f52b2);
const ALBUM: Uuid = Uuid::from_u128(0x5a9f13c8_6d27_4e90_8b45_2e7c4a10d3c3);
const OWN: Uuid = Uuid::from_u128(0x6c1e8a52_4b9d_4f37_a1c6_8d20e5b7f914);

async fn record(Segment(id): Segment<Uuid>) -> Response {
    if id != BOUND && id != OTHER {
        return (StatusCode::NOT_FOUND, Json(json!({"code":"not_found"}))).into_response();
    }
    let document = json!({"revision":1,"record":{
        "id":id,"title":"Same Name","language":"en-US","detail":{"kind":"artist","data":{}},
        "ids":{"musicbrainz":id},"aliases":[],"genres":[],"ratings":[],"artwork":[],
        "counts":{},"evidence":{},"policy":1
    }});
    (
        [("etag", "\"fixture\""), ("x-heya-freshness", "fresh")],
        Json(document),
    )
        .into_response()
}

async fn metadata(proof: Arc<AtomicBool>) -> String {
    let stream = Uuid::new_v4();
    let app =
        Router::new()
            .route(
                "/v1/changes",
                get(move || async move {
                    Json(json!({"stream_id":stream,"head":0,"next":0,"changes":[]}))
                }),
            )
            .route(
                "/v1/completions",
                get(move || async move {
                    Json(json!({"stream_id":stream,"head":0,"next":0,"completions":[]}))
                }),
            )
            .route("/v1/catalog/{id}", get(record))
            .route(
                "/v1/catalog/{id}/links",
                get(|| async { Json(json!({"revision":1,"links":[],"next":null})) }),
            )
            .route(
                "/v1/catalog/{id}/discography",
                get(|Segment(id): Segment<Uuid>| async move {
                    Json(json!({"artist_id":id,"items":[]}))
                }),
            )
            .route(
                "/v1/artists/{id}/memberships",
                get(|Segment(id): Segment<Uuid>| async move {
                    Json(json!({"artist_id":id,"kind":null,"members":[],"groups":[]}))
                }),
            )
            .route(
                "/v1/artists/{id}/move-proof",
                get(
                    |State(proof): State<Arc<AtomicBool>>, Segment(id): Segment<Uuid>| async move {
                        Json(json!({"artist_id":id,"credited":false,
                        "page_proven":proof.load(Ordering::Relaxed),"page_disputed":false}))
                    },
                ),
            )
            .fallback(|uri: axum::http::Uri| async move {
                eprintln!("the fixture has no {uri}");
                StatusCode::NOT_FOUND
            })
            // What was asked and answered, shown when the test fails.
            .layer(axum::middleware::from_fn(
                |request: axum::extract::Request, next: axum::middleware::Next| async move {
                    let asked = format!("{} {}", request.method(), request.uri());
                    let answer = next.run(request).await;
                    eprintln!("{asked} {}", answer.status().as_u16());
                    answer
                },
            ))
            .with_state(proof);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

/// The ID that the entry is bound to, and the marks on its album.
async fn state(db: &PgPool) -> (Option<String>, Vec<String>) {
    sqlx::query_as(
        "SELECT (SELECT string_agg(d.value,',') FROM entities_details d
              WHERE d.entity_id=e.id AND d.key='musicbrainz' AND d.ordinal>=10000),
           array(SELECT d.key FROM entities_details d WHERE d.entity_id=a.id
              AND d.key LIKE 'namesake%' ORDER BY d.key)
         FROM entities a JOIN entities e ON e.id=a.parent_id WHERE a.kind='album'",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_whole_entry_moves_on_proof_and_can_be_taken_back() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let cache = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("Same Name/2020 - Only Album");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("01 - Song.flac"), "song").unwrap();
    let path = root.path().to_str().unwrap();
    service
        .cli(&["library", "add", "music", "music", path])
        .await;
    service.cli(&["library", "scan", "music"]).await;
    service
        .cli(&["library", "configure", "music", "--enrich", "true"])
        .await;

    // The entry is bound to one artist, and its only album is by the other.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO entity_metadata(entity_id,provider_entity_key,match_state,language,refreshed_at)
             SELECT id,CASE kind WHEN 'artist' THEN '{BOUND}'::uuid ELSE '{ALBUM}'::uuid END,
                 'ready','en-US',now() FROM entities WHERE kind IN ('artist','album')
             ON CONFLICT(entity_id) DO UPDATE SET provider_entity_key=excluded.provider_entity_key,
                 match_state='ready',refreshed_at=now();
         INSERT INTO entities_details(entity_id,key,ordinal,value)
             SELECT id,'musicbrainz',10000,'{BOUND}' FROM entities WHERE kind='artist';
         INSERT INTO library_files_details(file_id,key,value)
             SELECT id,'probe_music_tag_musicbrainz_albumid','{ALBUM}' FROM library_files;
         INSERT INTO artist_credit_reads SELECT '{ALBUM}',id FROM entities WHERE kind='album';
         INSERT INTO artist_credits(record,position,artist_record,name,mbid,featured)
             VALUES('{ALBUM}',0,'{OTHER}','Same Name','{OTHER}',false);"
    )))
    .execute(&db)
    .await
    .unwrap();

    let proof = Arc::new(AtomicBool::new(false));
    service.setting("HEYA_METADATA_URL", metadata(proof.clone()).await);
    service.setting("HEYA_METADATA_TOKEN", "namesake-fixture");
    service.setting("HEYA_DATA_DIR", cache.path().to_str().unwrap());

    // The checks run in the worker, or in a sync that is asked for.
    let sync = async || service.cli_log(&["metadata", "sync"]).await;

    // Without proof the check looks at the entry and leaves it.
    let log = sync().await;
    let looked: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM background_checks WHERE job='artist_albums:1')",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let waiting: Vec<(String, String)> =
        sqlx::query_as("SELECT job,state FROM background_checks ORDER BY 1")
            .fetch_all(&db)
            .await
            .unwrap();
    let kept: Vec<(String, String)> = sqlx::query_as(
        "SELECT job,due_at::text FROM background_checks
         UNION ALL SELECT 'round '||job,marked_at::text FROM background_rounds
         UNION ALL SELECT 'credit read',record::text FROM artist_credit_reads
         UNION ALL SELECT 'album '||match_state,coalesce(provider_entity_key::text,'-')
             FROM entity_metadata ORDER BY 1",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(looked, "not looked at: {waiting:?}\n{kept:?}\n{log}");
    assert_eq!(state(&db).await, (Some(BOUND.to_string()), vec![]), "{log}");

    proof.store(true, Ordering::Relaxed);
    sqlx::raw_sql(
        "DELETE FROM background_checks WHERE job='artist_albums:1';
         UPDATE entities SET changed_at=now() WHERE kind='artist';",
    )
    .execute(&db)
    .await
    .unwrap();
    let log = sync().await;
    let marks = vec!["namesake_artist".to_owned(), "namesake_from".to_owned()];
    assert_eq!(state(&db).await, (Some(OTHER.to_string()), marks), "{log}");

    sqlx::query(
        "INSERT INTO background_checks(job,entity_id,state,due_at,waited)
         SELECT 'namesake_undo:1',id,'',now(),0 FROM entities WHERE kind='album'",
    )
    .execute(&db)
    .await
    .unwrap();
    let log = sync().await;
    assert_eq!(state(&db).await, (Some(BOUND.to_string()), vec![]), "{log}");

    // The album that was taken back is all of the entry, so nothing waits.
    let in_line = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM background_checks WHERE job='kept_split'")
            .fetch_one(&db)
            .await
            .unwrap()
    };
    assert_eq!(in_line().await, 0, "{log}");

    // With an album of its own beside that one, a check settles the entry and
    // the next round finds it as it was.
    let own = root.path().join("Same Name/2021 - Own Album");
    fs::create_dir_all(&own).unwrap();
    fs::write(own.join("01 - Own Song.flac"), "own song").unwrap();
    service.cli(&["library", "scan", "music"]).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO entity_metadata(entity_id,provider_entity_key,match_state,language,refreshed_at)
             SELECT id,'{OWN}','ready','en-US',now() FROM entities
             WHERE kind='album' AND title LIKE '%Own Album%'
             ON CONFLICT(entity_id) DO UPDATE SET provider_entity_key=excluded.provider_entity_key,
                 match_state='ready',refreshed_at=now();
         INSERT INTO artist_credit_reads SELECT '{OWN}',id FROM entities
             WHERE kind='album' AND title LIKE '%Own Album%';
         INSERT INTO artist_credits(record,position,artist_record,name,mbid,featured)
             VALUES('{OWN}',0,'{BOUND}','Same Name','{BOUND}',false);"
    )))
    .execute(&db)
    .await
    .unwrap();
    service.cli_log(&["metadata", "sync"]).await;
    let log = service.cli_log(&["metadata", "sync"]).await;
    assert_eq!(in_line().await, 0, "{log}");
    let settled: i64 =
        sqlx::query_scalar("SELECT count(*) FROM background_checks WHERE job='artist_albums:1'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(settled, 1, "{log}");
}

/// Three held albums and a new one, all credited to the other artist. Without
/// the holds the entry would move whole.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_entry_with_held_albums_stays_and_only_its_other_album_moves() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let cache = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    for n in 1..=4 {
        let folder = root.path().join(format!("Same Name/201{n} - Album {n}"));
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join(format!("01 - Song {n}.flac")),
            format!("song {n}"),
        )
        .unwrap();
    }
    let path = root.path().to_str().unwrap();
    service
        .cli(&["library", "add", "music", "music", path])
        .await;
    service.cli(&["library", "scan", "music"]).await;
    service
        .cli(&["library", "configure", "music", "--enrich", "true"])
        .await;

    let mut facts = format!(
        "INSERT INTO entity_metadata(entity_id,provider_entity_key,match_state,language,refreshed_at)
             SELECT id,'{BOUND}','ready','en-US',now() FROM entities WHERE kind='artist'
             ON CONFLICT(entity_id) DO UPDATE SET provider_entity_key=excluded.provider_entity_key,
                 match_state='ready',refreshed_at=now();
         INSERT INTO entities_details(entity_id,key,ordinal,value)
             SELECT id,'musicbrainz',10000,'{BOUND}' FROM entities WHERE kind='artist';"
    );
    for n in 1..=4u128 {
        let record = Uuid::from_u128(ALBUM.as_u128() + n);
        facts += &format!(
            "INSERT INTO entity_metadata(entity_id,provider_entity_key,match_state,language,refreshed_at)
                 SELECT id,'{record}','ready','en-US',now() FROM entities
                 WHERE kind='album' AND title LIKE '%Album {n}'
                 ON CONFLICT(entity_id) DO UPDATE SET provider_entity_key=excluded.provider_entity_key,
                     match_state='ready',refreshed_at=now();
             INSERT INTO library_files_details(file_id,key,value)
                 SELECT id,'probe_music_tag_musicbrainz_albumid','{record}' FROM library_files
                 WHERE path LIKE '%Album {n}/%';
             INSERT INTO artist_credit_reads SELECT '{record}',id FROM entities
                 WHERE kind='album' AND title LIKE '%Album {n}';
             INSERT INTO artist_credits(record,position,artist_record,name,mbid,featured)
                 VALUES('{record}',0,'{OTHER}','Same Name','{OTHER}',false);"
        );
    }
    facts += "INSERT INTO background_checks(job,entity_id,state,due_at,waited)
        SELECT 'namesake_undo:1',a.id,m.provider_entity_key::text,now()+interval '1 day',1
        FROM entities a JOIN entity_metadata m ON m.entity_id=a.id
        WHERE a.kind='album' AND a.title NOT LIKE '%Album 4';";
    sqlx::raw_sql(sqlx::AssertSqlSafe(facts))
        .execute(&db)
        .await
        .unwrap();
    let entry: Uuid = sqlx::query_scalar("SELECT id FROM entities WHERE kind='artist'")
        .fetch_one(&db)
        .await
        .unwrap();

    service.setting(
        "HEYA_METADATA_URL",
        metadata(Arc::new(AtomicBool::new(true))).await,
    );
    service.setting("HEYA_METADATA_TOKEN", "namesake-fixture");
    service.setting("HEYA_DATA_DIR", cache.path().to_str().unwrap());
    let log = service.cli_log(&["metadata", "sync"]).await;

    let bound: (Option<Uuid>, Option<String>) = sqlx::query_as(
        "SELECT (SELECT provider_entity_key FROM entity_metadata WHERE entity_id=$1),
            (SELECT string_agg(value,',') FROM entities_details
             WHERE entity_id=$1 AND key='musicbrainz' AND ordinal>=10000)",
    )
    .bind(entry)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(bound, (Some(BOUND), Some(BOUND.to_string())), "{log}");
    let marked: Vec<(String, String)> = sqlx::query_as(
        "SELECT right(a.title,7),d.key||'='||d.value FROM entities_details d
         JOIN entities a ON a.id=d.entity_id AND a.kind='album'
         WHERE d.key LIKE 'namesake%' ORDER BY 1,2",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        marked,
        [("Album 4".to_owned(), format!("namesake_artist={OTHER}"))],
        "{log}"
    );
}
