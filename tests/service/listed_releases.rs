//! A release that the service knows only from a list comes to a batch read as a
//! name. It must not take the place of what was saved of the release.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{Postgres, Service};

const RELEASE: Uuid = Uuid::from_u128(77);

#[derive(Default)]
struct Stub {
    /// The full answer is gone: the service has the name from a list only.
    listed: bool,
    /// Its shop cannot answer.
    down: bool,
    /// How often the record was asked for by itself.
    alone: usize,
}

type Shared = Arc<Mutex<Stub>>;

fn record(listed: bool) -> Value {
    let genres: &[&str] = if listed { &[] } else { &["Rock"] };
    json!({
        "id":RELEASE,"title":"Harbor Lights","language":"und","ids":{},"aliases":[],
        "genres":genres,"ratings":[],"artwork":[],"detail":{"kind":"release","data":{"media":[]}},
        "counts":{},"evidence":{},"policy":1,"listed":listed
    })
}

fn edition(listed: bool) -> Value {
    let revision = if listed { 2 } else { 1 };
    json!({"revision":revision,"available_languages":[],"record":record(listed)})
}

/// A batch read. It never asks a provider, so it gives what is stored.
async fn bulk(State(stub): State<Shared>) -> Json<Value> {
    let listed = stub.lock().unwrap().listed;
    let tag = if listed { "\"name\"" } else { "\"full\"" };
    Json(json!({
        "items":[{"etag":tag,"links":[],"edition":edition(listed)}],
        "pending":{},"busy":[],"unavailable":[],"deferred":[]
    }))
}

/// The record by itself, which is where the service asks a shop for it.
async fn catalog(State(stub): State<Shared>) -> axum::response::Response {
    let mut stub = stub.lock().unwrap();
    stub.alone += 1;
    if stub.down {
        let refusal = json!({"code":"operator_retry_required"});
        return (StatusCode::CONFLICT, Json(refusal)).into_response();
    }
    let tag = if stub.listed { "\"name\"" } else { "\"full\"" };
    (
        [("etag", tag), ("x-heya-freshness", "fresh")],
        Json(edition(stub.listed)),
    )
        .into_response()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_name_from_a_list_keeps_the_saved_release() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let stub = Shared::default();
    let stream = Uuid::new_v4();
    let app =
        Router::new()
            .route("/v1/catalog/bulk", post(bulk))
            .route("/v1/catalog/{id}", get(catalog))
            .route(
                "/v1/catalog/{id}/links",
                get(|| async { Json(json!({"revision":1,"links":[],"next":null})) }),
            )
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
            .with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.setting("HEYA_METADATA_URL", origin);
    service.setting("HEYA_METADATA_TOKEN", "listed-fixture");
    service.cli(&["migrate"]).await;
    let folder = data.path().join("Music");
    std::fs::create_dir_all(&folder).unwrap();
    let folder = folder.to_str().unwrap();
    service
        .json(&["library", "add", "Music", "music", folder])
        .await;
    service
        .cli(&["library", "configure", "Music", "--enrich", "true"])
        .await;
    sqlx::query(
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
         SELECT $1,id,'artist','Band','band','Band','artist' FROM libraries",
    )
    .bind(Uuid::from_u128(2))
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
         SELECT $1,id,'album','Harbor Lights','harbor lights','Harbor Lights','album',$2
         FROM libraries",
    )
    .bind(Uuid::from_u128(1))
    .bind(Uuid::from_u128(2))
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key,next_retry_at,language)
         VALUES($1,'ready',$2,now(),'en-US')",
    )
    .bind(Uuid::from_u128(1))
    .bind(RELEASE)
    .execute(&db)
    .await
    .unwrap();
    let saved = async || -> Option<String> {
        sqlx::query_scalar("SELECT document_key FROM entity_metadata")
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let due = async || {
        sqlx::query("UPDATE entity_metadata SET next_retry_at=now()")
            .execute(&db)
            .await
            .unwrap();
    };
    service.cli(&["metadata", "sync"]).await;
    let full = saved().await;
    assert!(full.is_some(), "the full release was not saved");

    // The service has only the name left, and the shop no longer has the album:
    // the record is asked for by itself, and what was saved stays.
    {
        let mut stub = stub.lock().unwrap();
        stub.listed = true;
        stub.alone = 0;
    }
    due().await;
    service.cli(&["metadata", "sync"]).await;
    assert!(
        stub.lock().unwrap().alone > 0,
        "the release was not asked for"
    );
    assert_eq!(saved().await, full);

    // The shop cannot answer.
    {
        let mut stub = stub.lock().unwrap();
        stub.down = true;
        stub.alone = 0;
    }
    due().await;
    service.cli(&["metadata", "sync"]).await;
    assert!(
        stub.lock().unwrap().alone > 0,
        "the release was not asked for"
    );
    assert_eq!(saved().await, full);
    upstream.abort();
}
