//! What a client asks for and reports over its open WebSocket. Each message goes
//! through the normal API, so rights and answers are the same as over HTTP.
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::Response,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{
    sync::{broadcast, mpsc},
    task::JoinSet,
    time::{Instant, timeout},
};
use uuid::Uuid;

/// The largest message of a client. A report can hold 100 plays of songs.
pub(super) const MAX_MESSAGE: usize = 80 * 1024;
const MAX_ANSWER: usize = 4 * 1024 * 1024;
const MAX_SUBJECTS: usize = 16;
const MAX_CALLS: usize = 8;
/// The API ends most changes after ten seconds itself.
const PATIENCE: Duration = Duration::from_secs(30);
/// Sockets of one account share an answer that is not older than this.
const SHARED: Duration = Duration::from_secs(2);

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Incoming {
    /// The addresses that the client shows now. Replaces the last list.
    Look { at: Vec<String> },
    /// Changes to make in this order, as with PUT.
    Tell { id: u64, calls: Vec<Call> },
}

#[derive(Deserialize)]
pub(super) struct Call {
    path: String,
    body: Value,
}

/// When to read a subject again.
#[derive(Clone, Copy)]
struct Pace {
    /// The shortest pause after something changed.
    pause: Duration,
    /// Read this often without a known change.
    beat: Duration,
}

/// Which addresses a client can look at, and how often each is read.
fn pace(address: &str) -> Option<Pace> {
    let path = address.split('?').next()?.strip_prefix("/v1/admin/")?;
    let (pause, beat) = match path {
        // Nothing says when these change.
        "traffic" | "load" | "resources" | "conversions" | "playback" | "logs" | "logs/summary" => {
            (5, 5)
        }
        "work" | "queues" | "jobs" | "libraries" | "runs" => (5, 30),
        "overview" | "hardware" | "video-cache" | "sessions" => (10, 30),
        _ if of_library(path) => (10, 60),
        "previews" | "markers" | "library-cards" | "sonic" | "music-analysis" => (30, 120),
        _ => return None,
    };
    Some(Pace {
        pause: Duration::from_secs(pause),
        beat: Duration::from_secs(beat),
    })
}

/// The lists of files that a library misses, holds back or cannot read.
fn of_library(path: &str) -> bool {
    path.strip_prefix("libraries/")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(id, list)| {
            matches!(list, "missing" | "missing/held" | "unread") && id.parse::<Uuid>().is_ok()
        })
}

/// Whether a client may report this over the socket.
fn reports(address: &str) -> bool {
    let path = address.split('?').next().unwrap_or_default();
    matches!(path, "/v1/players/current" | "/v1/listens")
        || path
            .strip_prefix("/v1/items/")
            .and_then(|rest| rest.strip_suffix("/progress"))
            .is_some_and(|id| id.parse::<Uuid>().is_ok())
}

pub(super) struct Answer {
    started: Instant,
    status: StatusCode,
    /// How many entries the whole list has, from the header of a list.
    total: Option<i64>,
    /// The JSON text, when the answer has one.
    value: Option<String>,
}

impl Answer {
    /// The message with this answer. The value is JSON already.
    fn state(&self, of: &str) -> String {
        let mut head = json!({"type": "state", "of": of, "status": self.status.as_u16()});
        if let Some(total) = self.total {
            head["total"] = total.into();
        }
        let head = head.to_string();
        match &self.value {
            Some(value) if self.status.is_success() => with_value(&head, value),
            _ => head,
        }
    }

    fn part(&self) -> String {
        let head = json!({"status": self.status.as_u16()}).to_string();
        match &self.value {
            Some(value) => with_value(&head, value),
            None => head,
        }
    }
}

fn with_value(object: &str, value: &str) -> String {
    let open = object.strip_suffix('}').unwrap_or(object);
    format!("{open},\"value\":{value}}}")
}

/// An account, whether it uses an API token, and the address.
type Key = (Uuid, bool, String);
type Shared = Arc<tokio::sync::Mutex<Option<Arc<Answer>>>>;

/// The API as the open sockets use it, made for the first message.
#[derive(Clone, Default)]
pub(super) struct Inside {
    router: Arc<OnceLock<Router>>,
    answers: Arc<Mutex<HashMap<Key, Shared>>>,
}

impl Inside {
    fn router(&self, pool: &PgPool) -> Router {
        self.router
            .get_or_init(|| crate::http::documented().0.with_state(pool.clone()))
            .clone()
    }

    fn shared(&self, key: Key) -> Shared {
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        if answers.len() >= 256 {
            // Nobody waits for an entry that only this map holds.
            answers.retain(|_, answer| Arc::strong_count(answer) > 1);
        }
        answers.entry(key).or_default().clone()
    }
}

/// Who asks, for the API behind the socket.
#[derive(Clone)]
pub(super) struct Caller {
    pub account: Uuid,
    pub api_token: bool,
    pub credential: HeaderValue,
    pub pool: PgPool,
    pub inside: Inside,
}

impl Caller {
    async fn ask(&self, method: Method, path: &str, body: String) -> Answer {
        let started = Instant::now();
        let none = |status| Answer {
            started,
            status,
            total: None,
            value: None,
        };
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, self.credential.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body));
        let Ok(request) = request else {
            return none(StatusCode::BAD_REQUEST);
        };
        let router = self.inside.router(&self.pool);
        let read = async {
            let Ok(response) = tower::ServiceExt::oneshot(router, request).await;
            let status = response.status();
            let json = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|kind| kind.to_str().ok())
                .is_some_and(|kind| kind.contains("json"));
            let total = response
                .headers()
                .get("x-total-count")
                .and_then(|total| total.to_str().ok()?.parse().ok());
            let Ok(bytes) = to_bytes(response.into_body(), MAX_ANSWER).await else {
                return none(StatusCode::INTERNAL_SERVER_ERROR);
            };
            let value = String::from_utf8(bytes.into()).ok();
            Answer {
                started,
                status,
                total,
                value: value.filter(|text| json && !text.is_empty()),
            }
        };
        timeout(PATIENCE, read)
            .await
            .unwrap_or_else(|_| none(StatusCode::SERVICE_UNAVAILABLE))
    }

    /// The answer for a subject. Sockets that look at the same at about the
    /// same time read it once.
    async fn look(&self, address: &str) -> Arc<Answer> {
        let key = (self.account, self.api_token, address.to_owned());
        let shared = self.inside.shared(key);
        let mut last = shared.lock().await;
        if let Some(answer) = last.as_ref()
            && answer.started.elapsed() < SHARED
        {
            return answer.clone();
        }
        let answer = Arc::new(self.ask(Method::GET, address, String::new()).await);
        *last = Some(answer.clone());
        answer
    }
}

struct Subject {
    of: String,
    pace: Pace,
    asked: Option<Instant>,
    /// Since when a change is known that the last answer may not hold.
    changed: Option<Instant>,
    busy: bool,
    told: Option<String>,
}

impl Subject {
    fn due(&self) -> bool {
        !self.busy
            && self.asked.is_none_or(|at| {
                let rest = at.elapsed();
                rest >= self.pace.beat || (self.changed.is_some() && rest >= self.pace.pause)
            })
    }
}

/// What one socket looks at.
#[derive(Default)]
pub(super) struct Looks {
    subjects: Vec<Subject>,
    running: JoinSet<(String, Arc<Answer>)>,
}

impl Looks {
    /// Replace the list. Returns the messages for addresses that nobody can
    /// look at.
    pub fn replace(&mut self, at: Vec<String>) -> Vec<String> {
        let mut old = std::mem::take(&mut self.subjects);
        let mut refused = Vec::new();
        for of in at {
            if self.subjects.iter().any(|subject| subject.of == of) {
                continue;
            }
            if let Some(known) = old.iter().position(|subject| subject.of == of) {
                self.subjects.push(old.swap_remove(known));
                continue;
            }
            match pace(&of).filter(|_| self.subjects.len() < MAX_SUBJECTS) {
                Some(pace) => self.subjects.push(Subject {
                    of,
                    pace,
                    asked: None,
                    changed: None,
                    busy: false,
                    told: None,
                }),
                None => refused.push(json!({"type": "state", "of": of, "status": 404}).to_string()),
            }
        }
        refused
    }

    /// Something that these pages show may have changed.
    pub fn changed(&mut self) {
        for subject in &mut self.subjects {
            subject.changed = Some(Instant::now());
        }
    }

    /// Read what is due.
    pub fn start(&mut self, caller: &Caller) {
        for subject in self.subjects.iter_mut().filter(|subject| subject.due()) {
            subject.busy = true;
            subject.asked = Some(Instant::now());
            let (caller, of) = (caller.clone(), subject.of.clone());
            self.running.spawn(async move {
                let answer = caller.look(&of).await;
                (of, answer)
            });
        }
    }

    /// The next message, when an answer differs from the last one. Waits for
    /// ever while nothing is read.
    pub async fn next(&mut self) -> String {
        loop {
            match self.running.join_next().await {
                Some(Ok((of, answer))) => {
                    if let Some(message) = self.take(&of, &answer) {
                        return message;
                    }
                }
                // The next beat reads it again.
                Some(Err(error)) => {
                    tracing::warn!(%error, "could not read what a client looks at");
                    for subject in &mut self.subjects {
                        subject.busy = false;
                    }
                }
                None => std::future::pending().await,
            }
        }
    }

    fn take(&mut self, of: &str, answer: &Answer) -> Option<String> {
        let at = self.subjects.iter().position(|subject| subject.of == of)?;
        let subject = &mut self.subjects[at];
        subject.busy = false;
        // An answer that began before the change may not hold it.
        if subject.changed.is_some_and(|at| at <= answer.started) {
            subject.changed = None;
        }
        let message = answer.state(of);
        if matches!(answer.status.as_u16(), 401 | 403 | 404) {
            self.subjects.remove(at);
        } else if subject.told.as_ref() == Some(&message) {
            return None;
        } else {
            subject.told = Some(message.clone());
        }
        Some(message)
    }
}

/// The reports of one socket. They run one after the other, and those that
/// arrived still run after the socket closed.
pub(super) struct Tells {
    waiting: mpsc::Sender<(u64, Vec<Call>)>,
    told: mpsc::Receiver<String>,
}

impl Tells {
    pub fn new(caller: Caller) -> Self {
        let (waiting, mut calls) = mpsc::channel::<(u64, Vec<Call>)>(8);
        let (done, told) = mpsc::channel(8);
        tokio::spawn(async move {
            while let Some((id, calls)) = calls.recv().await {
                let mut answers = Vec::with_capacity(calls.len());
                for Call { path, body } in calls {
                    answers.push(if reports(&path) {
                        let answer = caller.ask(Method::PUT, &path, body.to_string()).await;
                        answer.part()
                    } else {
                        json!({"status": 404}).to_string()
                    });
                }
                let answers = answers.join(",");
                let message = format!("{{\"type\":\"told\",\"id\":{id},\"answers\":[{answers}]}}");
                // Nobody listens any more once the socket closed.
                let _ = done.send(message).await;
            }
        });
        Self { waiting, told }
    }

    /// Without room there is no answer, and the client uses HTTP.
    pub fn add(&self, id: u64, calls: Vec<Call>) {
        if calls.len() <= MAX_CALLS {
            let _ = self.waiting.try_send((id, calls));
        }
    }

    pub async fn next(&mut self) -> String {
        match self.told.recv().await {
            Some(message) => message,
            None => std::future::pending().await,
        }
    }
}

static WRITTEN: LazyLock<broadcast::Sender<Arc<str>>> = LazyLock::new(|| broadcast::channel(64).0);

/// The addresses under `/v1/admin` that somebody changed.
pub(super) fn written() -> broadcast::Receiver<Arc<str>> {
    WRITTEN.subscribe()
}

/// Tell the administrators' clients what a request changed.
pub(in crate::http) async fn note_changes(request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let path: Option<Arc<str>> =
        (!request.method().is_safe() && path.starts_with("/v1/admin/")).then(|| path.into());
    let response = next.run(request).await;
    if let Some(path) = path
        && response.status().is_success()
    {
        let _ = WRITTEN.send(path);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(status: u16, value: &str) -> Answer {
        Answer {
            started: Instant::now(),
            status: StatusCode::from_u16(status).unwrap(),
            total: None,
            value: Some(value.into()),
        }
    }

    #[test]
    fn only_known_addresses_can_be_looked_at_and_reported_to() {
        assert!(pace("/v1/admin/jobs?limit=20").is_some());
        let missing = format!("/v1/admin/libraries/{}/missing", Uuid::nil());
        assert!(pace(&missing).is_some() && pace(&format!("{missing}/held?limit=20")).is_some());
        for other in [
            "/v1/admin/users",
            "/v1/admin/jobs/1",
            "/v1/admin/libraries/1/missing",
            "/v1/browse",
            "",
        ] {
            assert!(pace(other).is_none(), "{other}");
        }
        let item = format!("/v1/items/{}/progress?return_item=true", Uuid::nil());
        for path in ["/v1/listens", "/v1/players/current", &item] {
            assert!(reports(path), "{path}");
        }
        for path in ["/v1/items/x/progress", "/v1/admin/users", "/v1/sessions"] {
            assert!(!reports(path), "{path}");
        }
    }

    #[test]
    fn a_client_hears_only_of_answers_that_differ() {
        let of = "/v1/admin/work";
        let mut looks = Looks::default();
        let refused = looks.replace(vec![of.into(), of.into(), "/v1/other".into()]);
        assert_eq!(refused.len(), 1);
        assert!(looks.subjects.len() == 1 && looks.subjects[0].due());
        let first = looks.take(of, &answer(200, "{\"a\":1}")).unwrap();
        let first: Value = serde_json::from_str(&first).unwrap();
        assert_eq!(
            first,
            json!({"type":"state","of":of,"status":200,"value":{"a":1}})
        );
        assert!(looks.take(of, &answer(200, "{\"a\":1}")).is_none());
        assert!(looks.take(of, &answer(200, "{\"a\":2}")).is_some());
        let mut longer = answer(200, "{\"a\":2}");
        longer.total = Some(7);
        assert!(looks.take(of, &longer).unwrap().contains("\"total\":7"));
        assert!(looks.take(of, &answer(200, "{\"a\":2}")).is_some());
        // The same list again keeps what the client was told.
        looks.replace(vec![of.into()]);
        assert!(looks.take(of, &answer(200, "{\"a\":2}")).is_none());
        // A right that is gone ends the subject.
        let gone = looks.take(of, &answer(403, "{}")).unwrap();
        assert!(!gone.contains("value") && looks.subjects.is_empty());
    }

    #[test]
    fn an_answer_from_before_a_change_is_read_again() {
        let mut looks = Looks::default();
        looks.replace(vec!["/v1/admin/work".into()]);
        let old = answer(200, "1");
        looks.changed();
        looks.take("/v1/admin/work", &old);
        assert!(looks.subjects[0].changed.is_some());
        looks.take("/v1/admin/work", &answer(200, "1"));
        assert!(looks.subjects[0].changed.is_none());
    }
}
