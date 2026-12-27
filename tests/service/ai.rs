use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use reqwest::Method;
use serde_json::{Value, json};

use crate::support::{Api, Postgres, Service};

const KEY: &str = "sk-test-0123456789abcdef";

/// A stand-in for the provider: what it was asked, and what it says next.
#[derive(Default)]
struct Told {
    asked: Vec<(String, Value)>,
    refuse: Option<(u16, &'static str)>,
    /// It ends without saying what it used.
    breaks: bool,
}
type Provider = Arc<Mutex<Told>>;

async fn responses(
    State(told): State<Provider>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let mut told = told.lock().unwrap();
    let key = headers
        .get(header::AUTHORIZATION)
        .map(|value| value.to_str().unwrap().to_owned())
        .unwrap_or_default();
    told.asked.push((key, body));
    if let Some((status, code)) = told.refuse {
        let status = StatusCode::from_u16(status).unwrap();
        return (status, Json(json!({"error": {"code": code}}))).into_response();
    }
    let mut events = vec![json!({"type": "response.output_text.delta", "delta": "yes"})];
    if !told.breaks {
        events.push(json!({"type": "response.completed", "response": {"usage": {
            "input_tokens": 1000, "input_tokens_details": {"cached_tokens": 0},
            "output_tokens": 100}}}));
    }
    let body: String = events
        .iter()
        .map(|event| format!("event: x\ndata: {event}\n\n"))
        .collect();
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_ai_provider_gets_a_key_and_a_limit() {
    let told = Provider::default();
    let app = Router::new()
        .route("/v1/responses", post(responses))
        .with_state(told.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let provider = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let other = service.create_account("other", false).await;
    let running = service.start("serve").await;
    let owner = Api::login(&service, &running, &owner).await;
    let other = Api::login(&service, &running, &other).await;
    let settings = "/v1/admin/ai";
    let micros = async || {
        sqlx::query_scalar::<_, i64>("SELECT coalesce(sum(micros),0)::bigint FROM ai_months")
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let test = async || {
        let said = owner
            .request(Method::POST, "/v1/admin/ai/test", None, 200)
            .await;
        said["result"].as_str().unwrap().to_owned()
    };

    // Off, with the address of OpenAI and a limit, and nobody else may look.
    let first = owner.get(settings).await;
    assert_eq!(
        (&first["on"], &first["state"], &first["has_key"]),
        (&json!(false), &json!("off"), &json!(false))
    );
    assert_eq!(first["address"], "https://api.openai.com/v1");
    assert_eq!(first["tasks"][0]["model"], "gpt-6.2-sol");
    other.request(Method::GET, settings, None, 403).await;
    assert_eq!(test().await, "no_key");

    let choose = |address: &str, cents: Value| json!({"on": true, "address": address, "cents_per_month": cents});
    for bad in [
        choose("http://example.org/v1", json!(100)),
        choose(&base, json!(-1)),
        json!({"on": true, "address": base, "cents_per_month": 100,
            "tasks": [{"name": "assistant", "model": "unlisted"}]}),
    ] {
        owner.request(Method::PUT, settings, Some(&bad), 400).await;
    }
    let chosen = choose(&base, json!(100));
    owner
        .request(Method::PUT, settings, Some(&chosen), 200)
        .await;
    let key = json!({ "key": KEY });
    let stored = owner
        .request(Method::PUT, "/v1/admin/ai/key", Some(&key), 200)
        .await;
    assert_eq!(
        (&stored["state"], &stored["has_key"]),
        (&json!("ready"), &json!(true))
    );
    assert!(!stored.to_string().contains("sk-test"));
    let kept: Vec<String> = sqlx::query_scalar(
        "SELECT value FROM config UNION ALL SELECT to_jsonb(a)::text FROM audit_log a",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(kept.iter().all(|text| !text.contains(KEY)));

    // Others need the leave of an administrator, and can turn it off again.
    let own = "/v1/account/ai";
    assert_eq!(owner.get(own).await["state"], "ready");
    let asked = other.get(own).await;
    assert_eq!(
        (&asked["state"], &asked["on"], &asked["may_use_history"]),
        (&json!("not_allowed"), &json!(true), &json!(false))
    );
    let id: String = sqlx::query_scalar("SELECT id::text FROM accounts WHERE username='other'")
        .fetch_one(&db)
        .await
        .unwrap();
    let leave = json!({"permissions": {"may_download": true, "may_edit_metadata": false,
        "may_see_activity": false, "may_translate": true, "may_fetch_subtitles": true,
        "may_use_ai": true}});
    owner
        .request(
            Method::PATCH,
            &format!("/v1/admin/users/{id}"),
            Some(&leave),
            204,
        )
        .await;
    assert_eq!(other.get(own).await["state"], "ready");
    let off = json!({"on": false, "may_use_history": true});
    let off = other.request(Method::PUT, own, Some(&off), 200).await;
    assert_eq!(
        (&off["state"], &off["may_use_history"]),
        (&json!("off_for_account"), &json!(true))
    );

    // What it used is counted, not what it could have used.
    assert_eq!(test().await, "ready");
    {
        let told = told.lock().unwrap();
        let (key, body) = &told.asked[0];
        assert_eq!(key, &format!("Bearer {KEY}"));
        assert_eq!(
            (&body["store"], &body["model"]),
            (&json!(false), &json!("gpt-6.2-sol"))
        );
    }
    assert_eq!(micros().await, 3_000);
    assert_eq!(owner.get(settings).await["cents_used"], 1);

    // Without an answer the most that it can have cost stays counted.
    told.lock().unwrap().breaks = true;
    assert_eq!(test().await, "unreachable");
    assert!(micros().await > 3_000);
    told.lock().unwrap().breaks = false;

    // A refusal costs nothing, and a refused key is not tried again.
    let before = micros().await;
    told.lock().unwrap().refuse = Some((401, "invalid_api_key"));
    assert_eq!(test().await, "key_refused");
    assert_eq!(owner.get(settings).await["state"], "key_refused");
    told.lock().unwrap().refuse = Some((429, "credit_balance_exhausted"));
    assert_eq!(test().await, "no_credit");
    told.lock().unwrap().refuse = None;
    assert_eq!(micros().await, before);

    // Nothing is sent once the money of the month is used, not even by two at
    // the same time.
    sqlx::query("UPDATE ai_months SET micros=0")
        .execute(&db)
        .await
        .unwrap();
    owner
        .request(Method::PUT, settings, Some(&choose(&base, json!(1))), 200)
        .await;
    let sent = told.lock().unwrap().asked.len();
    told.lock().unwrap().breaks = true;
    let results = futures_util::future::join_all((0..8).map(|_| test())).await;
    let through = told.lock().unwrap().asked.len() - sent;
    assert!(through > 0 && results.contains(&"limit_reached".to_owned()));
    assert!(micros().await <= 10_000);
    owner
        .request(Method::PUT, settings, Some(&choose(&base, json!(0))), 200)
        .await;
    assert_eq!(owner.get(settings).await["state"], "limit_reached");

    // A key goes to the address that it was given for, and to no other.
    let moved = choose("http://127.0.0.1:9/v1", json!(100));
    let moved = owner
        .request(Method::PUT, settings, Some(&moved), 200)
        .await;
    assert_eq!(moved["has_key"], false);
    provider.abort();
}
