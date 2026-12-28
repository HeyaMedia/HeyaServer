mod admin;
mod ai;
mod apps;
pub(crate) use admin::{accept_sure, measure_folders, remember_rule, sort_reviews};
pub(crate) use admin::{latest_scans, queue_states};
pub(crate) use client::kana_spelled;
#[cfg(unix)]
pub(crate) use client::shown_pictures;
pub(crate) use client::{artwork_address, judge_covers, list_credits, rejudge_covers};
pub(crate) use playback::{playing, runs};
mod acme;
mod below_18;
pub(crate) use below_18::note as note_below_18;
mod bulk;
mod cast;
pub(crate) use acme::follow as follow_domain;
pub(crate) use cast::follow as follow_casts;
mod certificate;
mod client;
mod cloudflare;
mod compression;
mod discovery;
pub(crate) use certificate::follow as follow_certificate;
mod door;
pub(crate) use discovery::announce as announce_on_network;
pub(crate) use door::serve;
mod first_admin;
pub(crate) use first_admin::announce as announce_setup;
pub(crate) use listen::{keep_podcasts, keep_stations};
pub(crate) use profile::shared_playlist_synced;
pub(crate) use requests::follow as follow_requests;
pub(crate) use sonic::keep_mixes;
pub(crate) use upcoming::warm as read_schedules;
mod collections;
mod current_ids;
pub(crate) use current_ids::{follow_joined_songs, songs_joined};
mod error;
mod events;
mod files;
mod health;
mod jellyfin;
mod listen;
mod mcp;
mod music_collections;
mod network;
pub(crate) use network::follow as follow_networks;
mod openapi;
mod people;
mod playback;
mod players;
mod profile;
mod reach;
mod requests;
mod rooms;
mod router;
pub(crate) use router::follow as follow_router;
pub(crate) mod say;
mod secure;
mod server;
pub(crate) use playback::recall_all as recall_playbacks;
pub(crate) use rooms::keep_rooms;
pub(crate) use server::listening;
mod services;
mod sign_in;
mod sonic;
mod subsonic;
mod tools;
mod traffic;
pub(crate) use traffic::{browsing, give_way};
mod upcoming;
mod web;

use std::time::{Duration, Instant};

use aide::{
    axum::{ApiRouter, routing::get_with},
    openapi::{ApiKeyLocation, OpenApi, SecurityScheme},
};
use axum::{
    Json, Router,
    extract::{MatchedPath, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
    routing::get,
};
use sqlx::PgPool;
use uuid::Uuid;

use crate::stats::{self, Stats};
use client::{FURTHER, automatic, further};
pub(crate) use client::{
    choose_artwork, in_use, item_pictures, sweep_artwork, sweep_uploads, warm_artwork,
};
use client::{cover_address, poster_address, slot_address, still_address, still_text_address};
use error::{ApiError, Problem};
pub(crate) use events::{
    CatalogEntity, note_change, notify_catalog_batch, notify_catalog_reset, notify_measured,
    tell_administrators,
};
pub(crate) use playback::{on_screen, prepared, styled_name, sweep_subtitles};
pub(crate) use web::Web;

pub fn documented() -> (Router<PgPool>, OpenApi) {
    let mut spec = OpenApi::default();
    spec.info.title = crate::TITLE.into();
    spec.info.version = crate::VERSION.into();
    let router = ApiRouter::new()
        .api_route(
            "/health/live",
            get_with(health::live, |op| {
                op.id("liveness")
                    .tag("Service")
                    .summary("Check the HTTP process")
                    .response::<200, Json<health::Health>>()
            }),
        )
        .api_route(
            "/health/ready",
            get_with(health::ready, |op| {
                op.id("readiness")
                    .tag("Service")
                    .summary("Check PostgreSQL and migrations")
                    .response::<200, Json<health::Health>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/stats",
            get_with(statistics, |op| {
                op.id("statistics")
                    .tag("Service")
                    .summary("Read library totals, queue counts and UTC schedules")
                    .security_requirement("session")
                    .response::<200, Json<Stats>>()
                    .response::<401, Json<Problem>>()
                    .response::<403, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .merge(client::routes())
        .merge(first_admin::routes())
        .merge(profile::routes())
        .merge(players::routes())
        .merge(cast::routes())
        .merge(events::routes())
        .merge(listen::routes())
        .merge(admin::routes())
        .merge(services::routes())
        .merge(sonic::routes())
        .merge(upcoming::routes())
        .merge(collections::routes())
        .merge(music_collections::routes())
        .merge(people::routes())
        .merge(requests::routes())
        .merge(rooms::routes())
        .merge(server::routes())
        .merge(reach::routes())
        .merge(ai::routes())
        .merge(mcp::routes())
        .layer(middleware::from_fn(|request: Request, next: Next| {
            limit_changes(Duration::from_secs(10), request, next)
        }))
        .merge(playback::routes())
        .finish_api_with(&mut spec, |mut api| {
            openapi::document_extractor_errors(api.inner_mut());
            api.security_scheme(
                "session",
                SecurityScheme::Http {
                    scheme: "bearer".into(),
                    bearer_format: None,
                    description: Some("Sign in at POST /v1/sessions.".into()),
                    extensions: Default::default(),
                },
            )
            .security_scheme(
                openapi::TICKET_SECURITY,
                SecurityScheme::ApiKey {
                    location: ApiKeyLocation::Query,
                    name: "ticket".into(),
                    description: Some("Use the ticket from the server-issued media URL.".into()),
                    extensions: Default::default(),
                },
            )
        });
    (router, spec)
}

/// Records host load for administrators until the server stops.
pub async fn record_load(pool: PgPool, stop: tokio_util::sync::CancellationToken) {
    admin::record_load(pool, stop).await;
}

/// End videos that are paused for too long, until the server stops.
pub async fn end_long_pauses(pool: PgPool, stop: tokio_util::sync::CancellationToken) {
    let mut timer = tokio::time::interval(Duration::from_secs(10));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = timer.tick() => {}
        }
        if let Err(error) = playback::end_long_pauses(&pool).await {
            tracing::warn!(%error, "could not end what is paused for long");
        }
    }
}

/// The API, and the browser client at every other address when `web` is set.
pub fn router(pool: PgPool, web: Option<Web>) -> Router {
    below_18::fork(pool, |pool| whole(pool, web.clone()))
}

/// The API alone, for a part of the server that asks with a token of an account.
fn inside(pool: PgPool) -> Router {
    below_18::fork(pool, |pool| documented().0.with_state(pool))
}

fn whole(pool: PgPool, web: Option<Web>) -> Router {
    let (api, spec) = documented();
    let docs = scalar_api_reference::axum::router(
        "/docs",
        &serde_json::json!({
            "url": "/openapi.json", "withDefaultFonts": false,
            "showDeveloperTools": "never", "agent": { "disabled": true },
        }),
    );
    let told = pool.clone();
    api.with_state(pool.clone())
        .route("/openapi.json", description(&spec))
        .merge(mcp::door(pool.clone()))
        .merge(docs)
        .method_not_allowed_fallback(|| async {
            ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed")
        })
        .fallback_service(subsonic::or(pool.clone(), jellyfin::or_web(pool, web)))
        .layer(middleware::from_fn(|request: Request, next: Next| {
            limit_changes(Duration::from_secs(55), request, next)
        }))
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            events::note_changes(told.clone(), request, next)
        }))
        .layer(middleware::from_fn(cast::open_to_devices))
        .layer(middleware::from_fn(network::place))
        .layer(middleware::from_fn(secure::guard))
        .layer(middleware::from_fn(access_log))
        .layer(compression::layer())
}

/// The description of the API only changes with the program, so it is written
/// once and has a tag.
fn description(spec: &OpenApi) -> axum::routing::MethodRouter {
    use axum::{body::Bytes, http::HeaderMap, response::IntoResponse};
    let body = Bytes::from(serde_json::to_vec(spec).expect("the description of the API"));
    let tag = format!(
        "W/\"{}\"",
        hex::encode(&<sha2::Sha256 as sha2::Digest>::digest(&body)[..12])
    );
    get(move |headers: HeaderMap| async move {
        let kept = [("etag", tag.as_str()), ("cache-control", "no-cache")];
        let same = headers
            .get_all("if-none-match")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|one| one.trim() == tag);
        if same {
            return (StatusCode::NOT_MODIFIED, kept).into_response();
        }
        (kept, [("content-type", "application/json")], body).into_response()
    })
}

/// How long a change may take whose work cannot go on in the background.
fn patience(path: &str) -> Option<Duration> {
    // A model can think or paint for a minute, and what it did is paid by then.
    // This is longer than the provider may take, so that the person reads its reason.
    if path.starts_with("/v1/assistant/")
        || path == "/v1/admin/ai/test"
        || (path.starts_with("/v1/playlists/") && path.ends_with("/cover/suggestion"))
    {
        return Some(Duration::from_secs(330));
    }
    // An answer to the clean-up looks for each file once more, which takes long
    // on a slow share. A link of a list talks to another service, one request at
    // a time. A file from outside the home travels for a while.
    let slow = path.starts_with("/v1/admin/clean-up/questions/")
        || (path.starts_with("/v1/lists/") && path.contains("/link/"))
        || path == "/v1/services/file/runs"
        || (path.starts_with("/v1/playlists/") && path.ends_with("/cover"))
        || (path.starts_with("/v1/admin/metadata/") && path.ends_with("/upload"));
    slow.then_some(Duration::from_secs(55))
}

/// Loading data has no time limit: the log names slow queries, and a late answer
/// is better than none. Only requests that change something are cut off.
async fn limit_changes(limit: Duration, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let reads = request.method().is_safe() || path == "/v1/browse/resolve";
    if reads {
        return next.run(request).await;
    }
    let limit = patience(path).map_or(limit, |more| more.max(limit));
    // These can change the music credits or what they count.
    let edits = [
        "/v1/admin/metadata/",
        "/v1/admin/libraries",
        "/v1/music/tracks/",
    ]
    .iter()
    .any(|path| request.uri().path().starts_with(path));
    let answer = tokio::time::timeout(limit, next.run(request)).await;
    if edits {
        client::credits_edited();
    }
    match answer {
        Ok(response) => response,
        Err(_) => axum::response::IntoResponse::into_response(StatusCode::REQUEST_TIMEOUT),
    }
}

async fn statistics(_: admin::Admin, State(pool): State<PgPool>) -> Result<Json<Stats>, ApiError> {
    stats::read(&pool)
        .await
        .map(Json)
        .map_err(ApiError::unavailable)
}

/// From here on a request that went well is worth a line in the log.
const SLOW: std::time::Duration = std::time::Duration::from_secs(1);

async fn access_log(request: Request, next: Next) -> Response {
    let id = Uuid::new_v4().to_string();
    let start = Instant::now();
    let method = request.method().clone();
    // Log the route pattern only. The URL can contain private identifiers or signed grants.
    let path = request.extensions().get::<MatchedPath>().cloned();
    let private = request.uri().path().starts_with("/v1/");
    let waiting = traffic::Waiting::new();
    let page = (method == axum::http::Method::GET && traffic::is_page(request.uri().path()))
        .then(traffic::Page::new);
    let mut response = next.run(request).await;
    drop((waiting, page));
    // Give native clients a stable JSON error for invalid path, query and body extractors.
    if private
        && matches!(
            response.status(),
            StatusCode::BAD_REQUEST
                | StatusCode::UNPROCESSABLE_ENTITY
                | StatusCode::UNSUPPORTED_MEDIA_TYPE
        )
        && response
            .headers()
            .get("content-type")
            .is_some_and(|v| v.as_bytes().starts_with(b"text/plain"))
    {
        use axum::response::IntoResponse;
        response = ApiError::new(StatusCode::BAD_REQUEST, "invalid_input").into_response();
    }
    traffic::record(
        method.as_str(),
        path.as_ref().map(MatchedPath::as_str),
        response.status(),
        start.elapsed(),
    );
    if private {
        // A protected thumbnail may opt into private caching. Other account
        // responses, including failed artwork requests, are never stored.
        let cacheable = path
            .as_ref()
            .is_some_and(|p| p.as_str() == "/v1/items/{id}/artwork/{role}")
            && (response.status().is_success() || response.status() == StatusCode::NOT_MODIFIED)
            && response
                .headers()
                .get("cache-control")
                .is_some_and(|h| h.as_bytes().starts_with(b"private,"));
        if !cacheable {
            response.headers_mut().insert(
                "cache-control",
                axum::http::HeaderValue::from_static("private, no-store"),
            );
        }
        response.headers_mut().insert(
            "referrer-policy",
            axum::http::HeaderValue::from_static("no-referrer"),
        );
    }
    response
        .headers_mut()
        .insert("x-request-id", id.parse().unwrap());
    // Clients ask all the time. What went well and fast is of use only to
    // somebody who looks for a fault.
    let (status, took) = (response.status(), start.elapsed());
    let route = path.as_ref().map_or("-", MatchedPath::as_str);
    macro_rules! line {
        ($level:ident) => {
            tracing::$level!(%id, %method, route, status = status.as_u16(),
                duration_ms = took.as_millis(), "request")
        };
    }
    if status.is_client_error() || status.is_server_error() || took >= SLOW {
        line!(info);
    } else {
        line!(debug);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn unsupported_methods_return_a_json_error() {
        let pool = PgPool::connect_lazy("postgres://127.0.0.1:1/unreachable").unwrap();
        let response = router(pool, None)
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
    async fn only_changes_that_need_it_may_take_long() {
        for (path, seconds) in [
            ("/v1/assistant/answers", 330),
            ("/v1/assistant/titles", 330),
            ("/v1/assistant/tonight", 330),
            ("/v1/assistant/people", 330),
            ("/v1/assistant/recaps", 330),
            ("/v1/assistant/breaks", 330),
            ("/v1/admin/ai/test", 330),
            ("/v1/playlists/playlist-1/cover/suggestion", 330),
            ("/v1/playlists/playlist-1/cover", 55),
            ("/v1/services/file/runs", 55),
            ("/v1/admin/metadata/1/artwork/poster/upload", 55),
            ("/v1/admin/clean-up/questions/1", 55),
            ("/v1/lists/1/link/write", 55),
        ] {
            let wanted = Some(Duration::from_secs(seconds));
            assert_eq!(patience(path), wanted, "{path}");
        }
        let slow = || async { tokio::time::sleep(Duration::from_millis(60)).await };
        let app = Router::new().fallback(slow).layer(middleware::from_fn(
            |request: Request<Body>, next: Next| {
                limit_changes(Duration::from_millis(5), request, next)
            },
        ));
        for (path, wanted) in [
            ("/v1/assistant/breaks", 200),
            ("/v1/account/radio-host", 408),
        ] {
            let request = Request::post(path).body(Body::empty()).unwrap();
            let answer = app.clone().oneshot(request).await.unwrap();
            assert_eq!(answer.status(), wanted, "{path}");
        }
    }

    #[tokio::test]
    async fn live_and_docs_are_available_without_a_database() {
        let pool = PgPool::connect_lazy("postgres://127.0.0.1:1/unreachable").unwrap();
        let app = router(pool, None);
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
}
