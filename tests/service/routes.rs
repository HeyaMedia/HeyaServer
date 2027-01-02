#[path = "../../src/areas.rs"]
mod areas;

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use sqlx::PgPool;
use tower::ServiceExt;

fn router(pool: PgPool) -> axum::Router {
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| server::http::install(areas::areas()));
    server::http::router(pool, None)
}

#[tokio::test]
async fn unsupported_methods_return_a_json_error() {
    let pool = PgPool::connect_lazy("postgres://127.0.0.1:1/unreachable").unwrap();
    let response = router(pool)
        .oneshot(Request::post("/stats").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(response.headers().contains_key("x-request-id"));
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()["code"],
        "method_not_allowed"
    );
}

#[tokio::test]
async fn live_and_docs_are_available_without_a_database() {
    let pool = PgPool::connect_lazy("postgres://127.0.0.1:1/unreachable").unwrap();
    let app = router(pool);
    for path in [
        "/health/live",
        "/docs",
        "/docs/scalar.js",
        "/openapi.json",
        "/missing",
    ] {
        let res = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert!(res.headers().contains_key("x-request-id"));
        let wanted = if path == "/missing" { 404 } else { 200 };
        assert_eq!(res.status(), wanted, "{path}");
        let body = to_bytes(res.into_body(), 16 << 20).await.unwrap();
        assert!(!body.is_empty());
        if path == "/openapi.json" {
            let spec: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(spec["paths"]["/stats"]["get"]["operationId"], "statistics");
            assert!(spec["paths"]["/health/ready"]["get"]["responses"]["503"].is_object());
        }
    }
}

/// Every route of the API: its path, its method, and its address with invented
/// values in the path.
pub fn operations(spec: &serde_json::Value) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    for (path, methods) in spec["paths"].as_object().unwrap() {
        for method in ["get", "put", "post", "patch", "delete"] {
            if methods[method].is_null() {
                continue;
            }
            let method = method.to_uppercase();
            let mut address = String::new();
            let mut rest = path.as_str();
            while let Some((before, after)) = rest.split_once('{') {
                let (name, after) = after.split_once('}').unwrap();
                address.push_str(before);
                address.push_str(match name {
                    "slot" | "role" => "poster",
                    "section" => "queue",
                    "index" | "position" | "part" | "tmdb_id" => "1",
                    "kind" => "movie",
                    _ => "00000000-0000-4000-8000-000000000001",
                });
                rest = after;
            }
            address.push_str(rest);
            found.push((path.clone(), method, address));
        }
    }
    found
}

/// The routes that answer without a sign-in. A new one has to be named here.
pub const PUBLIC: &[&str] = &[
    "GET /guest/{secret}",
    "GET /health/live",
    "GET /health/ready",
    // The secret of a party link stands in for a sign-in.
    "GET /v1/guest/{secret}",
    "GET /v1/guest/{secret}/albums/{id}",
    "GET /v1/guest/{secret}/artists/{id}",
    "GET /v1/guest/{secret}/artwork/{id}",
    "GET /v1/guest/{secret}/preview/{id}",
    "GET /v1/guest/{secret}/search",
    "GET /v1/guest/{secret}/start",
    "GET /v1/server/reach",
    "GET /v1/setup",
    "GET /v1/time",
    "POST /v1/guest/{secret}/songs",
    "POST /v1/server/proof",
    "POST /v1/sessions",
    "POST /v1/setup",
];

/// A player cannot send a header with these. They take a ticket in the address
/// that a signed-in request gave, and turn away who has none.
const TICKETED: &[&str] = &[
    "GET /v1/assistant/breaks/{id}/sound",
    "GET /v1/events/ws",
    "GET /v1/files/{id}/sample",
    "GET /v1/playback/{id}/fonts.json",
    "GET /v1/playback/{id}/fonts/{index}",
    "GET /v1/playback/{id}/index.m3u8",
    "GET /v1/playback/{id}/segments/{part}",
    "GET /v1/playback/{id}/stream.mp4",
    "GET /v1/playback/{id}/subtitles.ass",
    "GET /v1/playback/{id}/subtitles.json",
    "GET /v1/playback/{id}/subtitles.vtt",
];

#[tokio::test]
async fn only_these_routes_answer_somebody_who_is_not_signed_in() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(200))
        .connect_lazy("postgres://127.0.0.1:1/unreachable")
        .unwrap();
    let app = router(pool);
    let ask = async |method: &str, path: &str| {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        app.clone().oneshot(request).await.unwrap()
    };
    let spec = ask("GET", "/openapi.json").await.into_body();
    let spec = to_bytes(spec, 16 << 20).await.unwrap();
    let all = operations(&serde_json::from_slice(&spec).unwrap());
    assert!(all.len() > 500);
    let (mut open, mut ticketed) = (Vec::new(), Vec::new());
    for (path, method, address) in &all {
        let status = ask(method, address).await.status();
        let name = format!("{method} {path}");
        if status == StatusCode::BAD_REQUEST && TICKETED.contains(&name.as_str()) {
            ticketed.push(name);
        } else if status != StatusCode::UNAUTHORIZED {
            open.push(name);
        }
    }
    open.sort_unstable();
    assert_eq!(open, PUBLIC);
    ticketed.sort_unstable();
    assert_eq!(ticketed, TICKETED);
}
