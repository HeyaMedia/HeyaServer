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
