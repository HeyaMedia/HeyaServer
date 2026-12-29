use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Postgres, Service};

#[derive(Default)]
struct Stub {
    paused: bool,
    polled: Vec<Vec<Uuid>>,
    selected: Vec<String>,
    /// The titles asked for since the last look.
    asked: Vec<String>,
}

type Shared = Arc<Mutex<Stub>>;

/// The provider that knows "Waiting" is paused. "Other" is answered anyway.
fn answer(stub: &mut Stub, lookup: &Value) -> (StatusCode, Value) {
    if let Some(selected) = lookup["entity_id"].as_str() {
        stub.selected.push(selected.to_owned());
    }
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
    let receipts: Vec<_> = input["receipts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|id| {
            if id == &json!(Uuid::from_u128(1)) {
                json!({"status":200,"result":{"state":"no_match","request_id":id}})
            } else {
                json!({"status":404,"code":"request_not_found"})
            }
        })
        .collect();
    if !receipts.is_empty() {
        let mut ids: Vec<Uuid> = serde_json::from_value(input["receipts"].clone()).unwrap();
        ids.sort_unstable();
        stub.polled.push(ids);
    }
    Json(json!({"lookups":answers, "receipts":receipts}))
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
            .with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.setting("HEYA_METADATA_URL", origin);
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

    // A restart finds two receipts from the old feed. One is still
    // readable, the other needs its original lookup again.
    // Each earlier lookup finished in its submission. None of those
    // receipts should also have gone through the batch poll.
    {
        let mut seen = stub.lock().unwrap();
        seen.asked.clear();
        assert!(seen.polled.is_empty(), "{:?}", seen.polled);
    }
    sqlx::query(
        "UPDATE entity_metadata SET match_state='pending',next_retry_at=now()+interval '1 hour',
        lookup_request_key=CASE WHEN entity_id=md5('Other')::uuid THEN $1 ELSE $2 END",
    )
    .bind(Uuid::from_u128(1))
    .bind(Uuid::from_u128(2))
    .execute(&db)
    .await
    .unwrap();
    service.cli(&["metadata", "sync"]).await;
    service.cli(&["metadata", "sync"]).await;
    assert_eq!(state(&db, "Other").await.0, "no_match");
    assert_eq!(state(&db, "Waiting").await.0, "no_match");
    {
        let seen = stub.lock().unwrap();
        assert_eq!(seen.polled, [vec![Uuid::from_u128(1), Uuid::from_u128(2)]]);
        assert_eq!(seen.asked, ["Waiting"]);
    }
    // A verified choice should be replayed by item ID, not replaced by a name search.
    let picked = Uuid::from_u128(42);
    sqlx::query(
        "UPDATE entity_metadata SET match_state='pending',next_retry_at=now()+interval '1 hour',
        lookup_request_key=$1, review_choice_key=$2 WHERE entity_id=md5('Other')::uuid",
    )
    .bind(Uuid::from_u128(3))
    .bind(format!("select:{picked}"))
    .execute(&db)
    .await
    .unwrap();
    service.cli(&["metadata", "sync"]).await;
    service.cli(&["metadata", "sync"]).await;
    assert_eq!(stub.lock().unwrap().selected, [picked.to_string()]);
    upstream.abort();
}

/// What a service in front of a proxy has seen: when it was first asked, the
/// tokens, and what came in while everybody should wait.
#[derive(Default)]
struct Crowded {
    first: Option<Instant>,
    tokens: BTreeSet<String>,
    refused: usize,
    early: usize,
}

const REFUSES: Duration = Duration::from_millis(1900);

/// Refuse everything for a while, as a proxy does it: without JSON.
async fn crowded(
    State(seen): State<Arc<Mutex<Crowded>>>,
    request: Request,
    next: Next,
) -> Response {
    {
        let mut seen = seen.lock().unwrap();
        if let Some(token) = request.headers().get("authorization") {
            seen.tokens.insert(token.to_str().unwrap().to_owned());
        }
        let since = seen.first.get_or_insert_with(Instant::now).elapsed();
        if since < REFUSES {
            seen.refused += 1;
            if since > Duration::from_millis(700) {
                seen.early += 1;
            }
            let wait = [("retry-after", "2")];
            return (StatusCode::TOO_MANY_REQUESTS, wait, "error code: 1015").into_response();
        }
    }
    next.run(request).await
}

/// An anonymous server respects the pause across a burst of lookups.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_server_stays_anonymous_and_waits_when_it_was_too_fast() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Crowded::default()));
    let stream = Uuid::new_v4();
    let page = move |list: &'static str| {
        get(move || async move { Json(json!({"stream_id":stream,"head":0,"next":0,list:[]})) })
    };
    let app = Router::new()
        .route("/v1/exchange", post(exchange))
        .route("/v1/lookups", post(lookup))
        .route("/v1/changes", page("changes"))
        .with_state(Shared::default())
        .layer(from_fn_with_state(seen.clone(), crowded));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.setting("HEYA_METADATA_URL", origin);
    service.cli(&["migrate"]).await;
    let folder = data.path().join("Films");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.to_str().unwrap();
    service
        .json(&["library", "add", "Films", "movies", path])
        .await;
    service
        .cli(&["library", "configure", "Films", "--enrich", "true"])
        .await;
    sqlx::raw_sql(
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
         SELECT md5(n::text)::uuid,id,n::text,'Film '||n,'film '||n,'Film '||n,'movie'
         FROM libraries,generate_series(1,40) n;
         INSERT INTO entity_metadata(entity_id,match_state,next_retry_at,language)
         SELECT id,'queued',now(),'en-US' FROM entities",
    )
    .execute(&db)
    .await
    .unwrap();

    for _ in 0..2 {
        let worker = service.start("worker").await;
        let started = Instant::now();
        loop {
            let (done, failed): (i64, i64) = sqlx::query_as(
                "SELECT count(*) FILTER (WHERE match_state='no_match'),
                        count(*) FILTER (WHERE match_state='failed' OR attempts>0
                            AND match_state='queued')
                 FROM entity_metadata",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            assert_eq!(failed, 0);
            if done == 40 {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(40), "{done} of 40");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        worker.stop().await;
        sqlx::query("UPDATE entity_metadata SET match_state='queued',next_retry_at=now()")
            .execute(&db)
            .await
            .unwrap();
    }
    let seen = seen.lock().unwrap();
    assert!(seen.refused > 0);
    assert_eq!(seen.early, 0, "asked again during the pause");
    assert!(seen.tokens.is_empty());
    upstream.abort();
}
