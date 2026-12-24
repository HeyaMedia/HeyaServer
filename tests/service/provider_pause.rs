use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Postgres, Service};

#[derive(Default)]
struct Stub {
    paused: bool,
    /// The titles asked for since the last look.
    asked: Vec<String>,
}

type Shared = Arc<Mutex<Stub>>;

/// The provider that knows "Waiting" is paused. "Other" is answered anyway.
fn answer(stub: &mut Stub, lookup: &Value) -> (StatusCode, Value) {
    let title = lookup["evidence"]["query"].as_str().unwrap_or_default();
    stub.asked.push(title.to_owned());
    if stub.paused && title.starts_with("Waiting") {
        let refusal = json!({"code":"provider_paused"});
        (StatusCode::SERVICE_UNAVAILABLE, refusal)
    } else {
        let result = json!({"request_id":Uuid::new_v4(),"state":"no_match"});
        (StatusCode::OK, result)
    }
}

/// A lookup that goes alone.
async fn lookup(State(stub): State<Shared>, Json(input): Json<Value>) -> (StatusCode, Json<Value>) {
    let (status, body) = answer(&mut stub.lock().unwrap(), &input);
    (status, Json(body))
}

/// Several in one request.
async fn exchange(State(stub): State<Shared>, Json(input): Json<Value>) -> Json<Value> {
    let mut stub = stub.lock().unwrap();
    let mut answers = Vec::new();
    for lookup in input["lookups"].as_array().into_iter().flatten() {
        let (status, body) = answer(&mut stub, lookup);
        answers.push(if status == StatusCode::OK {
            json!({"status":200,"result":body})
        } else {
            json!({"status":status.as_u16(),"code":body["code"]})
        });
    }
    Json(json!({"lookups":answers}))
}

async fn state(db: &PgPool, film: &str) -> (String, i32, Option<String>, bool) {
    sqlx::query_as(
        "SELECT match_state,attempts,last_error,
            coalesce(next_retry_at BETWEEN now()+interval '4 minutes' AND now()+interval '6 minutes',false)
         FROM entity_metadata WHERE entity_id=md5($1)::uuid",
    )
    .bind(film)
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_item_waits_while_its_provider_is_paused() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let stub = Shared::default();
    let stream = Uuid::new_v4();
    let app =
        Router::new()
            .route("/v1/exchange", post(exchange))
            .route("/v1/lookups", post(lookup))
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
    service.setting("HEYA_METADATA_TOKEN", "pause-fixture");
    service.cli(&["migrate"]).await;
    let folder = data.path().join("Films");
    std::fs::create_dir_all(&folder).unwrap();
    service
        .json(&[
            "library",
            "add",
            "Films",
            "movies",
            folder.to_str().unwrap(),
        ])
        .await;
    service
        .cli(&["library", "configure", "Films", "--enrich", "true"])
        .await;
    for film in ["Waiting", "Other"] {
        sqlx::query(
            "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
             SELECT md5($1)::uuid,id,$1,$1,lower($1),$1,'movie' FROM libraries",
        )
        .bind(film)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO entity_metadata(entity_id,match_state,next_retry_at,language)
             VALUES(md5($1)::uuid,'queued',now(),'en-US')",
        )
        .bind(film)
        .execute(&db)
        .await
        .unwrap();
    }

    // Many passes through the pause: no failure, no attempt used, and the other
    // film is not held up.
    stub.lock().unwrap().paused = true;
    for pass in 0..8 {
        sqlx::query("UPDATE entity_metadata SET next_retry_at=now() WHERE match_state='queued'")
            .execute(&db)
            .await
            .unwrap();
        service.cli(&["metadata", "sync"]).await;
        let asked = std::mem::take(&mut stub.lock().unwrap().asked);
        assert!(asked.iter().any(|title| title == "Waiting"), "{asked:?}");
        let paused = Some("provider_paused".to_owned());
        assert_eq!(
            state(&db, "Waiting").await,
            ("queued".into(), 0, paused, true),
            "pass {pass}"
        );
        assert_eq!(state(&db, "Other").await.0, "no_match");
    }
    // It is not asked again before its time.
    service.cli(&["metadata", "sync"]).await;
    assert!(stub.lock().unwrap().asked.is_empty());

    // The provider is back: the item goes on by itself.
    stub.lock().unwrap().paused = false;
    sqlx::query("UPDATE entity_metadata SET next_retry_at=now() WHERE match_state='queued'")
        .execute(&db)
        .await
        .unwrap();
    service.cli(&["metadata", "sync"]).await;
    let (matched, ..) = state(&db, "Waiting").await;
    assert_eq!(matched, "no_match");
    upstream.abort();
}
