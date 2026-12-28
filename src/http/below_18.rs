//! Accounts with an age limit below 18 get no explicit songs. Their requests go
//! to a second copy of the whole server, whose connections do not have these
//! songs (see [`db::below_18`]). So the rule holds for every route, also for
//! those of music apps, and no route has to know it.
//!
//! A sign-in that comes through the wrong copy is refused by `rights::bearer`,
//! so a request that this file does not recognize names nothing.
use std::sync::atomic::{AtomicBool, Ordering};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use sqlx::PgPool;
use tokio::sync::OnceCell;
use tower::ServiceExt;

use super::{ApiError, events, jellyfin, subsonic};
use crate::{account, db};

/// Whether any account has such a limit. Most servers have none, and then no
/// request is looked at. It stays set until the server starts again.
static ANY: AtomicBool = AtomicBool::new(false);

pub(crate) fn note() {
    ANY.store(true, Ordering::Relaxed);
}

/// The routes that `build` makes, each account at the copy for its age.
pub(super) fn fork(pool: PgPool, build: impl Fn(PgPool) -> Router) -> Router {
    let below = build(db::below_18(&pool));
    let all = build(pool.clone());
    let looked = std::sync::Arc::new(OnceCell::new());
    Router::new().fallback(move |request: Request| async move {
        let again = first_read(&request);
        let (router, request) = match choose(&pool, &looked, request).await {
            Ok((true, request)) => (below.clone(), request),
            Ok((false, request)) => (all, request),
            Err(refusal) => return refusal,
        };
        let answer = router.oneshot(request).await.into_response();
        // Somebody wrote the first limit straight into the database, and
        // `rights::bearer` has just found it.
        match again {
            Some(request)
                if answer.status() == StatusCode::SERVICE_UNAVAILABLE
                    && ANY.load(Ordering::Relaxed) =>
            {
                below.oneshot(request).await.into_response()
            }
            _ => answer,
        }
    })
}

/// A copy of a read, while no account is known to have a limit.
fn first_read(request: &Request) -> Option<Request> {
    if ANY.load(Ordering::Relaxed) || request.method() != Method::GET {
        return None;
    }
    let mut copy = Request::new(Body::empty());
    *copy.uri_mut() = request.uri().clone();
    *copy.headers_mut() = request.headers().clone();
    *copy.extensions_mut() = request.extensions().clone();
    Some(copy)
}

async fn choose(
    pool: &PgPool,
    looked: &OnceCell<()>,
    request: Request,
) -> Result<(bool, Request), Response> {
    let failed = |error| ApiError::unavailable(error).into_response();
    looked
        .get_or_try_init(|| async {
            let any = "SELECT EXISTS(SELECT FROM accounts WHERE max_age<18)";
            if sqlx::query_scalar(any).fetch_one(pool).await? {
                note();
            }
            Ok(())
        })
        .await
        .map_err(failed)?;
    if !ANY.load(Ordering::Relaxed) {
        return Ok((false, request));
    }
    let (asker, request) = asker(request).await?;
    if asker.digests.is_empty() && asker.name.is_none() {
        return Ok((false, request));
    }
    let below = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM account_sessions s JOIN accounts a ON a.id=s.account_id
                WHERE s.token_hash=ANY($1) AND a.max_age<18)
            OR EXISTS(SELECT FROM accounts WHERE username=$2 AND max_age<18)",
    )
    .bind(asker.digests)
    .bind(asker.name)
    .fetch_one(pool)
    .await
    .map_err(failed)?;
    Ok((below, request))
}

/// Whom a request names, before anything is checked.
#[derive(Default)]
struct Asker {
    digests: Vec<Vec<u8>>,
    name: Option<String>,
}

async fn asker(request: Request) -> Result<(Asker, Request), Response> {
    let mut asker = Asker::default();
    let headers = request.headers();
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token);
    if let Some(token) = bearer.or_else(|| events::browser_token(headers)) {
        asker.digests.push(account::digest(token));
    }
    let (method, uri) = (request.method(), request.uri());
    if uri.path().starts_with("/rest/") {
        let query = uri.query().unwrap_or_default().to_owned();
        let form = method == Method::POST;
        let (parts, body) = request.into_parts();
        // Music apps may send their values in the body.
        let (text, body) = match form {
            true => {
                let bytes = to_bytes(body, 2 * 1024 * 1024)
                    .await
                    .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE.into_response())?;
                let text = String::from_utf8_lossy(&bytes).into_owned();
                (format!("{query}&{text}"), Body::from(bytes))
            }
            false => (query, body),
        };
        let (name, digest) = subsonic::asker(&text);
        asker.name = name;
        asker.digests.extend(digest);
        return Ok((asker, Request::from_parts(parts, body)));
    }
    asker
        .digests
        .extend(jellyfin::asker(method, uri.path(), uri.query(), headers));
    Ok((asker, request))
}
