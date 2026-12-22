//! The browser client, served from a directory beside the API.

use std::path::Path;

use anyhow::{Result, ensure};
use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use tower_http::services::ServeDir;

use super::ApiError;

/// First path segments of the API. An unknown address below one stays a JSON
/// error.
const API: [&str; 5] = ["v1", "health", "stats", "docs", "openapi.json"];
const INDEX: &str = "/index.html";

#[derive(Clone)]
pub struct Web(ServeDir);

impl Web {
    pub fn new(directory: &Path) -> Result<Self> {
        ensure!(
            directory.join("index.html").is_file(),
            "the web client directory has no index.html"
        );
        Ok(Self(
            ServeDir::new(directory)
                .precompressed_br()
                .precompressed_gzip()
                .append_index_html_on_directories(false),
        ))
    }

    pub(super) async fn serve(mut self, request: Request) -> Response {
        let (parts, _) = request.into_parts();
        let path = parts.uri.path();
        let api = path
            .split('/')
            .nth(1)
            .is_some_and(|segment| API.contains(&segment));
        if api || !matches!(parts.method, Method::GET | Method::HEAD) {
            return missing();
        }
        let mut served = if path == "/" { INDEX } else { path };
        let mut response = self.file(&parts.method, &parts.headers, served).await;
        // An address without a file extension names a page of the client.
        let page = !served.rsplit('/').next().is_some_and(|n| n.contains('.'));
        if response.status() == StatusCode::NOT_FOUND && page {
            served = INDEX;
            response = self.file(&parts.method, &parts.headers, served).await;
        }
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return missing();
        }
        if status.is_success() || status == StatusCode::NOT_MODIFIED {
            let cache = if content_named(served) {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            };
            for (name, value) in [
                (header::CACHE_CONTROL, cache),
                (header::VARY, "accept-encoding"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::REFERRER_POLICY, "no-referrer"),
            ] {
                response
                    .headers_mut()
                    .insert(name, HeaderValue::from_static(value));
            }
        }
        response
    }

    async fn file(&mut self, method: &Method, headers: &HeaderMap, path: &str) -> Response {
        let Ok(uri) = path.parse::<Uri>() else {
            return missing();
        };
        let mut request = Request::new(Body::empty());
        *request.method_mut() = method.clone();
        *request.uri_mut() = uri;
        *request.headers_mut() = headers.clone();
        match self.0.try_call(request).await {
            Ok(response) => response.map(Body::new),
            Err(error) => {
                tracing::warn!(%error, "could not read a web client file");
                ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "web_unavailable").into_response()
            }
        }
    }
}

fn missing() -> Response {
    ApiError::new(StatusCode::NOT_FOUND, "route_not_found").into_response()
}

/// The package names a file or its folder after its content, as in
/// `nsh.9092e24391.js`. Such a file never changes under its name.
fn content_named(path: &str) -> bool {
    path.split('/').any(|segment| {
        segment
            .split('.')
            .skip(1)
            .any(|part| part.len() >= 8 && part.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}
