//! A song that was joined to another has no entry of its own any more. A client
//! can still hold its ID, so a request that names it means the song that
//! stayed. It is set right here, before the router: in the path, the query and
//! a JSON body. Handlers check rights on the song that stayed.

use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use reqwest::StatusCode;
use sqlx::PgPool;
use tokio::sync::Notify;
use uuid::Uuid;

/// How long a join by another process may take to reach the requests.
const RENEWED: Duration = Duration::from_secs(10);
const PATIENCE: Duration = Duration::from_secs(3);
/// Until a read has worked, old IDs are not found: try again soon.
const RETRY: Duration = Duration::from_secs(1);
/// A longer body names no single songs.
const BODY: usize = 1024 * 1024;

static JOINED: Notify = Notify::const_new();

/// Songs were joined: requests should know at once.
pub fn songs_joined() {
    JOINED.notify_one();
}

/// What the requests are served from. They never wait for the database: it is
/// read beside them, by one reader.
#[derive(Clone, Default)]
struct Joined(Arc<RwLock<Arc<HashMap<Uuid, Uuid>>>>);

impl Joined {
    fn known(&self) -> Arc<HashMap<Uuid, Uuid>> {
        self.0.read().map(|held| held.clone()).unwrap_or_default()
    }

    async fn keep(self, pool: PgPool) {
        loop {
            let read = sqlx::query_as::<_, (Uuid, Uuid)>(
                "SELECT gone_id,into_id FROM song_joins WHERE undone_at IS NULL",
            )
            .fetch_all(&pool);
            let wait = match tokio::time::timeout(PATIENCE, read).await {
                Ok(Ok(rows)) => {
                    if let Ok(mut held) = self.0.write() {
                        *held = Arc::new(rows.into_iter().collect());
                    }
                    RENEWED
                }
                Ok(Err(error)) => {
                    tracing::debug!(target: "heya::http::current_ids", %error, "could not read the joined songs");
                    RETRY
                }
                Err(_) => {
                    tracing::debug!(target: "heya::http::current_ids", "reading the joined songs took too long");
                    RETRY
                }
            };
            tokio::select! {
                () = JOINED.notified() => {}
                () = tokio::time::sleep(wait) => {}
            }
        }
    }
}

/// `text` with each joined ID replaced, in the form it was written: 36
/// characters with hyphens or 32 without. None when it names none.
fn current(text: &str, known: &HashMap<Uuid, Uuid>) -> Option<String> {
    let bytes = text.as_bytes();
    let part = |b: &u8| b.is_ascii_hexdigit() || *b == b'-';
    let (mut out, mut copied, mut at) = (String::new(), 0, 0);
    while at < bytes.len() {
        if !part(&bytes[at]) {
            at += 1;
            continue;
        }
        let end = at + bytes[at..].iter().take_while(|b| part(b)).count();
        let word = &text[at..end];
        if matches!(word.len(), 32 | 36)
            && let Ok(id) = Uuid::try_parse(word)
            && let Some(now) = known.get(&id)
        {
            out.push_str(&text[copied..at]);
            if word.len() == 32 {
                out.push_str(&now.simple().to_string());
            } else {
                out.push_str(&now.hyphenated().to_string());
            }
            copied = end;
        }
        at = end;
    }
    (copied > 0).then(|| {
        out.push_str(&text[copied..]);
        out
    })
}

async fn rewrite(State(joined): State<Joined>, request: Request, next: Next) -> Response {
    let known = joined.known();
    if known.is_empty() {
        return next.run(request).await;
    }
    let (mut head, body) = request.into_parts();
    if let Some(path) = head.uri.path_and_query()
        && let Some(path) = current(path.as_str(), &known)
    {
        let mut uri = head.uri.clone().into_parts();
        uri.path_and_query = path.parse().ok();
        if let Ok(uri) = Uri::from_parts(uri) {
            head.uri = uri;
        }
    }
    let json = head
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    // A body without a stated length may be a stream; it passes untouched.
    let short = head
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<usize>().ok())
        .is_some_and(|length| length <= BODY);
    if !(json && short) {
        return next.run(Request::from_parts(head, body)).await;
    }
    let Ok(bytes) = to_bytes(body, BODY).await else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let body = match std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| current(text, &known))
    {
        Some(text) => {
            head.headers.remove(header::CONTENT_LENGTH);
            Body::from(text)
        }
        None => Body::from(bytes),
    };
    next.run(Request::from_parts(head, body)).await
}

/// `app` with old song IDs led to the songs that stayed.
pub fn follow_joined_songs(pool: PgPool, app: Router) -> Router {
    let joined = Joined::default();
    tokio::spawn(joined.clone().keep(pool));
    Router::new()
        .fallback_service(app)
        .layer(middleware::from_fn_with_state(joined, rewrite))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_joined_id_is_replaced_in_either_form() {
        let (old, new) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let known = HashMap::from([(old, new)]);
        let text = format!("/v1/items/{old}/tracks?x={}&y={}", old.simple(), new);
        assert_eq!(
            current(&text, &known).unwrap(),
            format!("/v1/items/{new}/tracks?x={}&y={new}", new.simple())
        );
        assert!(current(&format!("/v1/items/{new}"), &known).is_none());
        assert!(current("abc-def 0123", &known).is_none());
    }
}
