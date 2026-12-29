use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method as Verb, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use reqwest::Method;
use serde_json::{Value, json};

use super::support::{Api, Postgres, Service};

const KEY: &str = "a-key-for-programs";
static STATE: Mutex<&str> = Mutex::new("asked");
static ACCOUNT: Mutex<String> = Mutex::new(String::new());
type Calls = Arc<Mutex<Vec<(String, Value)>>>;

/// HeyArr with one request, and what it was asked.
async fn heyarr(
    State(calls): State<Calls>,
    method: Verb,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if headers.get("x-api-key").is_none_or(|key| key != KEY) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    calls
        .lock()
        .unwrap()
        .push((format!("{method} {uri}"), body.clone()));
    let account = match ACCOUNT.lock().unwrap().as_str() {
        "" => "00000000-0000-0000-0000-000000000001".to_owned(),
        id => id.to_owned(),
    };
    let wish = json!({"id": 5, "account": account, "name": "young",
        "free": false, "kind": "movie", "key": "00000000-0000-0000-0000-000000000009", "tmdb_id": 22, "release_group": null,
        "title": "Night Ferry", "artist": null, "released": "2021-03-01", "poster": null,
        "seasons": [], "state": *STATE.lock().unwrap(), "note": "No library takes this yet.",
        "asked_at": "2026-12-28T06:00:00Z"});
    if uri.path() == "/api/wishes/search" {
        let card = |kind: &str, key: &str| {
            json!({"kind": kind, "key": key, "title": "Night Ferry", "artist": null, "date": "2021",
                "poster": "https://image.tmdb.org/t/p/w342/ferry.jpg", "state": "none"})
        };
        return Json(json!([
            card("movie", "tmdb-22"),
            card("artist", "tmdb-1"),
            card("series", "00000000-0000-0000-0000-000000000009")
        ]))
        .into_response();
    }
    match (method, body["key"].as_str()) {
        (Verb::DELETE, _) => StatusCode::NO_CONTENT.into_response(),
        (Verb::POST, Some("tmdb-404")) => StatusCode::NOT_FOUND.into_response(),
        (Verb::POST, Some("tmdb-7")) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"message": "Not now."})),
        )
            .into_response(),
        (Verb::POST, _) => Json(wish).into_response(),
        _ => Json(json!({"wishes": [wish]})).into_response(),
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn accounts_request_what_the_libraries_lack() {
    let calls = Calls::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(heyarr).with_state(calls.clone());
    tokio::spawn(async move { axum::serve(listener, app).await });

    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    // Both processes open the same key.
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.setting("HEYA_REQUESTS_LOOK_MS", "200");
    service.cli(&["migrate"]).await;
    let owner_login = service.create_account("owner", true).await;
    let young_login = service.create_account("young", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner_login).await;
    let young = Api::login(&service, &server, &young_login).await;
    let film = |id: u64| json!({"kind": "movie", "tmdb_id": id});
    let (own, admin) = ("/v1/requests", "/v1/admin/requests");

    let none = owner.get(own).await;
    assert_eq!(
        (&none["state"], &none["allowed"]),
        (&json!("not_connected"), &json!(true))
    );
    let early = owner.request(Method::POST, own, Some(&film(22)), 409).await;
    assert_eq!(early["code"], "requests_not_connected");
    // A key that HeyArr does not take is not saved.
    let wrong = json!({"address": at, "key": "another-key"});
    let refused = owner.request(Method::PUT, admin, Some(&wrong), 409).await;
    assert_eq!(refused["code"], "heyarr_key_refused");
    let right = json!({"address": at, "key": KEY});
    young.request(Method::PUT, admin, Some(&right), 403).await;
    owner.request(Method::PUT, admin, Some(&right), 200).await;
    assert_eq!(
        owner.get(admin).await,
        json!({"state": "ready", "address": at})
    );
    let stored: Vec<String> =
        sqlx::query_scalar("SELECT value FROM config WHERE key='requests_key'")
            .fetch_all(&db)
            .await
            .unwrap();
    assert!(stored.len() == 1 && !stored[0].contains(KEY));

    // The right is off at first.
    let no = young.request(Method::POST, own, Some(&film(22)), 403).await;
    assert_eq!(no["code"], "request_not_allowed");
    sqlx::query("UPDATE accounts SET may_request=true WHERE username='young'")
        .execute(&db)
        .await
        .unwrap();
    calls.lock().unwrap().clear();
    let made = young.request(Method::POST, own, Some(&film(22)), 200).await;
    assert_eq!((&made["id"], &made["state"]), (&json!(5), &json!("asked")));
    assert_eq!(
        (&made["note"], &made["account"]),
        (&Value::Null, &Value::Null)
    );
    let me = young.get("/v1/sessions/current").await["id"].clone();
    assert_eq!(made["record"], "00000000-0000-0000-0000-000000000009");
    let sent = calls.lock().unwrap()[0].clone();
    assert_eq!(sent.0, "POST /api/wishes");
    assert_eq!(
        sent.1,
        json!({"account": me, "name": "young", "kind": "movie", "key": "tmdb-22", "seasons": []})
    );
    for (id, status, code) in [(404, 404, "request_unknown"), (7, 409, "request_refused")] {
        let answer = young
            .request(Method::POST, own, Some(&film(id)), status)
            .await;
        assert_eq!(answer["code"], code);
    }
    let wrong = json!({"kind": "movie", "tmdb_id": 22, "seasons": [1]});
    young.request(Method::POST, own, Some(&wrong), 400).await;

    // Everybody sees their own, and only an administrator all.
    calls.lock().unwrap().clear();
    young.get(own).await;
    young
        .request(Method::GET, "/v1/requests?all=true", None, 403)
        .await;
    let all = owner.get("/v1/requests?all=true").await;
    assert_eq!(all["requests"][0]["account"], "young");
    let path = "/v1/requests/5";
    young.request(Method::DELETE, path, None, 204).await;
    owner.request(Method::DELETE, path, None, 204).await;
    let seen: Vec<String> = calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.0.clone())
        .collect();
    let me = me.as_str().unwrap();
    assert_eq!(
        seen,
        [
            format!("GET /api/wishes?account={me}"),
            "GET /api/wishes".into(),
            format!("DELETE /api/wishes/5?account={me}"),
            "DELETE /api/wishes/5".into(),
        ]
    );

    let found = young.get("/v1/requests/search?q=night%20ferry").await;
    let titles = found["titles"].as_array().unwrap();
    assert_eq!(titles.len(), 2);
    assert_eq!(titles[0]["tmdb_id"], 22);
    let record = json!({"kind": "series", "record": titles[1]["record"], "seasons": [2]});
    young.request(Method::POST, own, Some(&record), 200).await;
    let image = titles[0]["image"].as_str().unwrap();
    // Another picture under the same signature is none of ours.
    let other = image.replace("/pictures/", "/pictures/0");
    young.request(Method::GET, &other, None, 404).await;

    // A limited account asks for nothing that it is not shown.
    sqlx::query("UPDATE accounts SET max_age=12,show_unrated=false WHERE username='young'")
        .execute(&db)
        .await
        .unwrap();
    // Heya hears of a limit written past it with the next read.
    young.get(own).await;
    young.request(Method::POST, own, Some(&film(22)), 403).await;

    // Once the title is there, its libraries are scanned and the person is told.
    for (name, kind) in [("Films", "movies"), ("Songs", "music")] {
        sqlx::query("INSERT INTO libraries (name,kind) VALUES ($1,$2)")
            .bind(name)
            .bind(kind)
            .execute(&db)
            .await
            .unwrap();
    }
    *ACCOUNT.lock().unwrap() = me.to_owned();
    calls.lock().unwrap().clear();
    let _follower = service.start("cron").await;
    let looked = || {
        calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.0 == "GET /api/wishes")
    };
    for _ in 0..100 {
        if looked() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(looked());
    let scans = "SELECT l.name FROM river_job j JOIN libraries l ON l.id::text=j.args->>'id'
         WHERE j.kind='library_scan'";
    let scanned =
        async || -> Vec<String> { sqlx::query_scalar(scans).fetch_all(&db).await.unwrap() };
    let told = async || -> i64 {
        let mark = "SELECT coalesce(max(revision),0)::bigint FROM revisions
             WHERE scope='changes' AND account_id=$1::text::uuid";
        sqlx::query_scalar(mark)
            .bind(me)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let before = told().await;
    assert!(scanned().await.is_empty());
    *STATE.lock().unwrap() = "in_library";
    for _ in 0..100 {
        if !scanned().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(scanned().await, ["Films"]);
    assert_eq!(told().await, before + 1);
    owner.request(Method::DELETE, admin, None, 204).await;
    assert_eq!(owner.get(own).await["state"], "not_connected");
}
