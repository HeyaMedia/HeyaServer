//! Lightweight process counters. Do not retain request URLs or bearer tokens:
//! requests are grouped by the route pattern.
use axum::http::StatusCode;
use schemars::JsonSchema;
use serde::Serialize;
use std::{
    collections::{HashMap, VecDeque},
    io,
    pin::Pin,
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, ReadBuf};

static REQUESTS: AtomicU64 = AtomicU64::new(0);
static CLIENT_ERRORS: AtomicU64 = AtomicU64::new(0);
static SERVER_ERRORS: AtomicU64 = AtomicU64::new(0);
static ACTIVE: AtomicU64 = AtomicU64::new(0);
static TRANSFERS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);

#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct Traffic {
    requests: u64,
    client_errors: u64,
    server_errors: u64,
    active_transfers: u64,
    transfers: u64,
    /// File bytes read into HTTP responses since this process started.
    media_bytes_read: u64,
}

pub fn snapshot() -> Traffic {
    Traffic {
        requests: REQUESTS.load(Relaxed),
        client_errors: CLIENT_ERRORS.load(Relaxed),
        server_errors: SERVER_ERRORS.load(Relaxed),
        active_transfers: ACTIVE.load(Relaxed),
        transfers: TRANSFERS.load(Relaxed),
        media_bytes_read: BYTES.load(Relaxed),
    }
}

/// Requests and media bytes since this process started.
pub fn totals() -> (u64, u64) {
    (REQUESTS.load(Relaxed), BYTES.load(Relaxed))
}

/// Answer times in steps of about 41 percent, from a quarter of a millisecond.
const STEPS: usize = 36;
const FIRST_STEP_US: f64 = 250.0;
const MINUTES: usize = 60;

#[derive(Clone)]
struct Tally {
    requests: u64,
    client_errors: u64,
    server_errors: u64,
    times: [u32; STEPS],
}
impl Default for Tally {
    fn default() -> Self {
        Self {
            requests: 0,
            client_errors: 0,
            server_errors: 0,
            times: [0; STEPS],
        }
    }
}
impl Tally {
    fn add(&mut self, status: StatusCode, took: Duration) {
        let step = (took.as_micros() as f64 / FIRST_STEP_US).log2() * 2.0;
        self.times[(step.ceil().max(0.0) as usize).min(STEPS - 1)] += 1;
        self.requests += 1;
        self.client_errors += u64::from(status.is_client_error());
        self.server_errors += u64::from(status.is_server_error());
    }

    fn merge(&mut self, other: &Self) {
        self.requests += other.requests;
        self.client_errors += other.client_errors;
        self.server_errors += other.server_errors;
        for (sum, n) in self.times.iter_mut().zip(other.times) {
            *sum += n;
        }
    }

    /// The time within which this share of the requests got an answer.
    fn within(&self, share: f64) -> Option<f64> {
        let wanted = (self.requests as f64 * share).ceil().max(1.0) as u64;
        let mut seen = 0;
        self.times.iter().enumerate().find_map(|(step, n)| {
            seen += u64::from(*n);
            (seen >= wanted).then(|| FIRST_STEP_US * 2f64.powf(step as f64 / 2.0) / 1000.0)
        })
    }
}

#[derive(Default)]
struct Requests {
    /// By method and route pattern, since the server started.
    routes: HashMap<(String, String), Tally>,
    /// The last hour by minute since the epoch, oldest first.
    minutes: VecDeque<(i64, Tally)>,
}
static ANSWERED: LazyLock<Mutex<Requests>> = LazyLock::new(Mutex::default);
static WAITING: AtomicU64 = AtomicU64::new(0);

impl Requests {
    fn add(&mut self, minute: i64, route: (String, String), status: StatusCode, took: Duration) {
        self.routes.entry(route).or_default().add(status, took);
        // The clock can step back. Those requests count in the latest minute.
        if self.minutes.back().is_none_or(|(last, _)| *last < minute) {
            self.minutes.push_back((minute, Tally::default()));
        }
        while self
            .minutes
            .front()
            .is_some_and(|(first, _)| *first <= minute - MINUTES as i64)
        {
            self.minutes.pop_front();
        }
        if let Some((_, tally)) = self.minutes.back_mut() {
            tally.add(status, took);
        }
    }
}

/// Requests and answer time steps of one minute since the epoch.
pub fn minute_tally(at: i64) -> (u64, Vec<i32>) {
    let answered = ANSWERED.lock().unwrap_or_else(|e| e.into_inner());
    let tally = answered.minutes.iter().find(|(minute, _)| *minute == at);
    let tally = tally.map(|(_, tally)| tally.clone()).unwrap_or_default();
    (
        tally.requests,
        tally.times.iter().map(|n| *n as i32).collect(),
    )
}

/// Median and 95th percentile of answer time steps, in milliseconds.
pub fn percentiles(steps: &[i32]) -> (Option<f64>, Option<f64>) {
    let mut tally = Tally::default();
    for (sum, n) in tally.times.iter_mut().zip(steps) {
        *sum = (*n).max(0) as u32;
        tally.requests += u64::from(*sum);
    }
    if tally.requests == 0 {
        return (None, None);
    }
    (tally.within(0.5), tally.within(0.95))
}

fn minute() -> i64 {
    chrono::Utc::now().timestamp().div_euclid(60)
}

/// A request without an answer yet. Dropped when the client gives up.
pub struct Waiting;
impl Waiting {
    pub fn new() -> Self {
        WAITING.fetch_add(1, Relaxed);
        Self
    }
}

impl Default for Waiting {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        WAITING.fetch_sub(1, Relaxed);
    }
}

/// Pages that someone waits for, and when the last one was answered.
static PAGES: AtomicU64 = AtomicU64::new(0);
static ANSWERED_PAGE: Mutex<Option<Instant>> = Mutex::new(None);

/// A page request that runs, until it is dropped.
pub struct Page;
impl Page {
    pub fn new() -> Self {
        PAGES.fetch_add(1, Relaxed);
        Self
    }
}

impl Default for Page {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        *ANSWERED_PAGE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        PAGES.fetch_sub(1, Relaxed);
    }
}

/// How long after a page the next one of the same person is still expected.
const QUIET: Duration = Duration::from_millis(100);
/// Background work goes on after this, so that an import moves while somebody
/// pages the whole time. Each record waits, so a longer time adds up: with two
/// seconds, reading thousands of changes took eight times as long.
const LONGEST_WAIT: Duration = Duration::from_millis(250);

/// How long after a page a person is still about to open the next one.
const BROWSING: Duration = Duration::from_secs(15);

/// Whether a page is asked for, or was answered less than `quiet` ago.
fn page_within(quiet: Duration) -> bool {
    PAGES.load(Relaxed) > 0
        || ANSWERED_PAGE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|at| at.elapsed() < quiet)
}

/// Whether somebody looks through the libraries now.
pub fn browsing() -> bool {
    page_within(BROWSING)
}

/// Whether a path is a page of a person: a view, a search, or a list of a
/// Jellyfin app. Pictures, reports of players and checks are not.
pub fn is_page(path: &str) -> bool {
    path.starts_with("/v1/browse")
        || path.starts_with("/v1/search")
        || path.rsplit('/').next().is_some_and(|last| {
            !path.starts_with("/v1/")
                && ["items", "latest", "resume", "nextup"]
                    .iter()
                    .any(|list| last.eq_ignore_ascii_case(list))
        })
}

/// Background work calls this before it takes its next piece: people go first.
pub async fn give_way() {
    let until = Instant::now() + LONGEST_WAIT;
    loop {
        if !page_within(QUIET) || Instant::now() >= until {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub fn record(method: &str, route: Option<&str>, status: StatusCode, took: Duration) {
    REQUESTS.fetch_add(1, Relaxed);
    if status.is_client_error() {
        CLIENT_ERRORS.fetch_add(1, Relaxed);
    }
    if status.is_server_error() {
        SERVER_ERRORS.fetch_add(1, Relaxed);
    }
    // Unknown paths and methods share one row, so a scanner cannot fill the table.
    let route = match route {
        Some(route) => (method.to_owned(), route.to_owned()),
        None => (String::new(), String::new()),
    };
    let mut answered = ANSWERED.lock().unwrap_or_else(|e| e.into_inner());
    answered.add(minute(), route, status, took);
}

#[derive(Serialize, JsonSchema)]
pub struct RouteTraffic {
    /// Empty for requests that match no route.
    method: String,
    route: String,
    requests: u64,
    client_errors: u64,
    server_errors: u64,
    /// Half of the requests got an answer within this time.
    median_ms: f64,
    /// 95 of 100 requests got an answer within this time.
    slow_ms: f64,
}

#[derive(Serialize, JsonSchema)]
pub struct MinuteTraffic {
    at: crate::Timestamp,
    requests: u64,
    client_errors: u64,
    server_errors: u64,
    median_ms: Option<f64>,
    slow_ms: Option<f64>,
}

#[derive(Serialize, JsonSchema)]
pub struct RequestTraffic {
    /// Requests without an answer yet, this one included.
    waiting: u64,
    /// Every minute of the last hour, oldest first.
    minutes: Vec<MinuteTraffic>,
    /// Answer times of the last hour.
    median_ms: Option<f64>,
    slow_ms: Option<f64>,
    /// Counts since the server started, the most requested first.
    routes: Vec<RouteTraffic>,
}

pub fn requests() -> RequestTraffic {
    let answered = ANSWERED.lock().unwrap_or_else(|e| e.into_inner());
    let now = minute();
    let mut hour = Tally::default();
    let minutes = (now - MINUTES as i64 + 1..=now)
        .map(|at| {
            let tally = answered.minutes.iter().find(|(minute, _)| *minute == at);
            let tally = tally.map(|(_, tally)| tally.clone()).unwrap_or_default();
            hour.merge(&tally);
            MinuteTraffic {
                at: chrono::DateTime::from_timestamp(at * 60, 0).unwrap_or_default(),
                requests: tally.requests,
                client_errors: tally.client_errors,
                server_errors: tally.server_errors,
                median_ms: tally.within(0.5),
                slow_ms: tally.within(0.95),
            }
        })
        .collect();
    let mut routes: Vec<_> = answered
        .routes
        .iter()
        .map(|((method, route), tally)| RouteTraffic {
            method: method.clone(),
            route: route.clone(),
            requests: tally.requests,
            client_errors: tally.client_errors,
            server_errors: tally.server_errors,
            median_ms: tally.within(0.5).unwrap_or_default(),
            slow_ms: tally.within(0.95).unwrap_or_default(),
        })
        .collect();
    routes
        .sort_by(|a, b| (b.requests, &a.route, &a.method).cmp(&(a.requests, &b.route, &b.method)));
    RequestTraffic {
        waiting: WAITING.load(Relaxed),
        minutes,
        median_ms: hour.within(0.5),
        slow_ms: hour.within(0.95),
        routes,
    }
}

// Count only bodies that the transport actually polls. HEAD never starts a transfer.
pub struct Transfer<R> {
    reader: R,
    started: bool,
}

impl<R> Transfer<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            started: false,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for Transfer<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.started {
            self.started = true;
            TRANSFERS.fetch_add(1, Relaxed);
            ACTIVE.fetch_add(1, Relaxed);
        }
        let before = buf.filled().len();
        let result = Pin::new(&mut self.reader).poll_read(cx, buf);
        BYTES.fetch_add((buf.filled().len() - before) as u64, Relaxed);
        result
    }
}
impl<R> Drop for Transfer<R> {
    fn drop(&mut self) {
        if self.started {
            ACTIVE.fetch_sub(1, Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn background_work_waits_for_pages_and_not_for_ever() {
        let started = Instant::now();
        give_way().await;
        assert!(started.elapsed() < Duration::from_millis(500));
        let page = Page::new();
        let started = Instant::now();
        give_way().await;
        assert!(started.elapsed() >= LONGEST_WAIT);
        drop(page);
        let started = Instant::now();
        give_way().await;
        let waited = started.elapsed();
        assert!(waited >= QUIET - Duration::from_millis(25), "{waited:?}");
        assert!(browsing());
    }

    #[test]
    fn a_page_is_what_a_person_opens() {
        for path in [
            "/v1/browse",
            "/v1/search",
            "/Users/1/Items/Latest",
            "/items",
            "/Shows/NextUp",
        ] {
            assert!(is_page(path), "{path}");
        }
        for path in [
            "/v1/players/current",
            "/v1/items/1/artwork/poster",
            "/v1/admin/items",
            "/Items/1/Images/Primary",
            "/Sessions/Playing/Progress",
            "/System/Info/Public",
        ] {
            assert!(!is_page(path), "{path}");
        }
    }

    #[test]
    fn requests_are_counted_by_route_and_minute() {
        let mut requests = Requests::default();
        let route = || ("GET".to_owned(), "/v1/items/{id}".to_owned());
        for n in 0..100 {
            let took = Duration::from_millis(if n < 90 { 8 } else { 900 });
            requests.add(1000, route(), StatusCode::OK, took);
        }
        requests.add(1001, route(), StatusCode::NOT_FOUND, Duration::ZERO);
        // The clock stepped back.
        requests.add(990, route(), StatusCode::OK, Duration::from_secs(9999));
        let tally = &requests.routes[&route()];
        assert_eq!((tally.requests, tally.client_errors), (102, 1));
        assert!((8.0..12.0).contains(&tally.within(0.5).unwrap()));
        assert!((900.0..1300.0).contains(&tally.within(0.95).unwrap()));
        assert_eq!(requests.minutes.len(), 2);
        assert_eq!(requests.minutes[1].1.requests, 2);
        requests.add(1060, route(), StatusCode::OK, Duration::ZERO);
        assert_eq!(requests.minutes.front().unwrap().0, 1001);
        assert_eq!(Tally::default().within(0.5), None);
    }
}
