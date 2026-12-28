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
    response::IntoResponse,
};
use sqlx::PgPool;
use tokio::sync::OnceCell;
use tower::ServiceExt;

use super::{events, jellyfin, subsonic};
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
        let (below_18, request) = choose(&pool, &looked, request).await;
        let router = if below_18 { below.clone() } else { all };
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

/// Whether the request goes to the copy for accounts below 18. A request that
/// names nobody asks the database nothing, so that Heya answers those also while
/// the database is away.
async fn choose(pool: &PgPool, looked: &OnceCell<()>, request: Request) -> (bool, Request) {
    if looked.initialized() && !ANY.load(Ordering::Relaxed) {
        return (false, request);
    }
    let (asker, request) = asker(request).await;
    if asker.digests.is_empty() && asker.name.is_none() {
        return (false, request);
    }
    let below = asker
        .is_below_18(pool, looked)
        .await
        .unwrap_or_else(|error| {
            // Closed, not open: the copy without explicit songs answers, and
            // `rights::bearer` refuses the other accounts there with a 503.
            tracing::warn!(%error, "could not read the age limit of an account");
            true
        });
    (below, request)
}

/// Whom a request names, before anything is checked.
#[derive(Default)]
struct Asker {
    digests: Vec<Vec<u8>>,
    name: Option<String>,
}

impl Asker {
    async fn is_below_18(self, pool: &PgPool, looked: &OnceCell<()>) -> sqlx::Result<bool> {
        looked
            .get_or_try_init(|| async {
                let any = "SELECT EXISTS(SELECT FROM accounts WHERE max_age<18)";
                if sqlx::query_scalar::<_, bool>(any).fetch_one(pool).await? {
                    note();
                }
                Ok::<_, sqlx::Error>(())
            })
            .await?;
        if !ANY.load(Ordering::Relaxed) {
            return Ok(false);
        }
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM account_sessions s JOIN accounts a ON a.id=s.account_id
                    WHERE s.token_hash=ANY($1) AND a.max_age<18)
                OR EXISTS(SELECT FROM accounts WHERE username=$2 AND max_age<18)",
        )
        .bind(self.digests)
        .bind(self.name)
        .fetch_one(pool)
        .await
    }
}

async fn asker(request: Request) -> (Asker, Request) {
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
                // Nobody signs in with more than this. The usual answer follows.
                let bytes = to_bytes(body, 2 * 1024 * 1024).await.unwrap_or_default();
                let text = String::from_utf8_lossy(&bytes).into_owned();
                (format!("{query}&{text}"), Body::from(bytes))
            }
            false => (query, body),
        };
        let (name, digest) = subsonic::asker(&text);
        asker.name = name;
        asker.digests.extend(digest);
        return (asker, Request::from_parts(parts, body));
    }
    asker
        .digests
        .extend(jellyfin::asker(method, uri.path(), uri.query(), headers));
    (asker, request)
}
