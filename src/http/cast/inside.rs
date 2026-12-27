//! The API as the driver of a device uses it: with the sign-in of the device,
//! and without the network. Rights, limits, tickets and history are those of
//! any other player.
use std::{sync::OnceLock, time::Duration};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::Request,
    http::{Method, StatusCode, header},
};
use serde_json::Value;
use sqlx::PgPool;

/// A song that has to be converted takes up to a minute.
const PATIENCE: Duration = Duration::from_secs(75);
const MOST: usize = 8 << 20;

pub(super) struct Reply {
    pub(super) status: StatusCode,
    pub(super) kind: String,
    pub(super) bytes: Bytes,
}

pub(super) async fn ask(
    pool: &PgPool,
    token: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Reply {
    static ROUTER: OnceLock<Router> = OnceLock::new();
    let router = ROUTER.get_or_init(|| crate::http::documented().0.with_state(pool.clone()));
    let none = |status| Reply {
        status,
        kind: String::new(),
        bytes: Bytes::new(),
    };
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())));
    let Ok(request) = request else {
        return none(StatusCode::BAD_REQUEST);
    };
    let read = async {
        let Ok(response) = tower::ServiceExt::oneshot(router.clone(), request).await;
        let status = response.status();
        let kind = response.headers().get(header::CONTENT_TYPE);
        let kind = kind.and_then(|kind| kind.to_str().ok()).unwrap_or_default();
        let kind = kind.to_owned();
        match to_bytes(response.into_body(), MOST).await {
            Ok(bytes) => Reply {
                status,
                kind,
                bytes,
            },
            Err(_) => none(StatusCode::INTERNAL_SERVER_ERROR),
        }
    };
    tokio::time::timeout(PATIENCE, read)
        .await
        .unwrap_or_else(|_| none(StatusCode::SERVICE_UNAVAILABLE))
}

impl Reply {
    /// The answer, or the status and the code of the refusal.
    pub(super) fn json(self) -> Result<Value, (StatusCode, String)> {
        let value: Value = serde_json::from_slice(&self.bytes).unwrap_or_default();
        if self.status.is_success() {
            Ok(value)
        } else {
            let code = value["code"].as_str().unwrap_or_default().to_owned();
            Err((self.status, code))
        }
    }
}
