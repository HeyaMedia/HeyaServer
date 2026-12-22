//! One pacer for every client of an installation. It follows the limits the
//! service publishes, so that a refusal is an exception.
use crate::{Client, Error, Result};
use reqwest::{Url, header::HeaderMap};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// Queue places and requests that unattended work leaves to a person.
const PERSON_QUEUE: u32 = 10;
const PERSON_REQUESTS: u32 = 4;
/// For a service that publishes no limits.
const OLD_LOOKUPS: u32 = 4;
const OLD_REQUESTS: u32 = 12;
const HOLD: Duration = Duration::from_secs(30);
/// How long a reported queue is believed while there are no places.
const STALE: Duration = Duration::from_secs(2);
const WAIT: Duration = Duration::from_millis(25);

#[derive(Default)]
struct State {
    queue_open: u32,
    queue_limit: Option<u32>,
    request_limit: Option<u32>,
    /// When the queue was last reported or asked for.
    read: Option<Instant>,
    lookups: u32,
    requests: u32,
    held: Option<Instant>,
    refusal: Option<(String, Duration)>,
}

impl State {
    /// Places the service has, before those of lookups now being sent.
    fn room(&self, background: bool) -> u32 {
        match self.queue_limit {
            Some(limit) => limit
                .saturating_sub(self.queue_open)
                .saturating_sub(if background { PERSON_QUEUE } else { 0 }),
            None => OLD_LOOKUPS,
        }
    }

    fn holding(&self) -> bool {
        self.held.is_some_and(|until| until > Instant::now())
    }
}

pub(crate) fn full() -> Error {
    Error::Service {
        status: 429,
        code: "queue_full".into(),
        request_id: None,
    }
}

#[derive(Default)]
pub(crate) struct Pacer(Mutex<State>);

/// A lookup or request that is being sent.
pub(crate) struct Taken<'a> {
    pacer: &'a Pacer,
    lookup: bool,
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        let mut state = self.pacer.state();
        if self.lookup {
            state.lookups -= 1;
        } else {
            state.requests -= 1;
        }
    }
}

impl Pacer {
    pub(crate) fn shared(base: &Url, token: &str) -> Arc<Self> {
        type Registry = Mutex<HashMap<(String, String), Arc<Pacer>>>;
        static ALL: LazyLock<Registry> = LazyLock::new(Default::default);
        ALL.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry((base.to_string(), token.to_owned()))
            .or_default()
            .clone()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ask for the limits when they are unknown, or when there is no place and
    /// the report of that is old.
    pub(crate) async fn refresh(&self, client: &Client) {
        {
            let mut state = self.state();
            let old = state.read.is_none_or(|at| at.elapsed() >= STALE);
            if !old || (state.read.is_some() && state.room(client.background) > 0) {
                return;
            }
            // Others use what is known while this one asks.
            state.read = Some(Instant::now());
        }
        // An older service has no such route and keeps the fixed limits.
        if let Ok(limits) = client.limits().await {
            let mut state = self.state();
            state.queue_open = limits.queue_open;
            state.queue_limit = Some(limits.queue_limit);
            state.request_limit = Some(limits.request_limit);
        }
    }

    pub(crate) fn places(&self, background: bool) -> u32 {
        let state = self.state();
        if background && state.holding() {
            return 0;
        }
        state.room(background).saturating_sub(state.lookups)
    }

    pub(crate) fn queue_limit(&self) -> Option<u32> {
        self.state().queue_limit
    }

    /// A queue place for one lookup. A person's lookup is always sent. Others
    /// wait for those in flight, and get none when the queue itself is full.
    pub(crate) async fn place(&self, client: &Client) -> Result<Option<Taken<'_>>> {
        loop {
            self.refresh(client).await;
            {
                let mut state = self.state();
                let held = client.background && state.holding();
                if !client.background || (!held && state.room(true) > state.lookups) {
                    state.lookups += 1;
                    return Ok(Some(Taken {
                        pacer: self,
                        lookup: true,
                    }));
                }
                if held {
                    return Err(full());
                }
                if state.lookups == 0 || state.room(true) == 0 {
                    return Ok(None);
                }
            }
            tokio::time::sleep(WAIT).await;
        }
    }

    pub(crate) async fn slot(&self, background: bool) -> Taken<'_> {
        loop {
            {
                let mut state = self.state();
                let limit = state
                    .request_limit
                    .unwrap_or(OLD_REQUESTS)
                    .saturating_sub(if background { PERSON_REQUESTS } else { 0 })
                    .max(1);
                if state.requests < limit {
                    state.requests += 1;
                    return Taken {
                        pacer: self,
                        lookup: false,
                    };
                }
            }
            tokio::time::sleep(WAIT).await;
        }
    }

    pub(crate) fn observe(&self, headers: &HeaderMap) {
        let number = |name: &str| headers.get(name)?.to_str().ok()?.parse::<u32>().ok();
        let mut state = self.state();
        if let Some(limit) = number("heya-request-limit") {
            state.request_limit = Some(limit);
        }
        if let (Some(open), Some(limit)) = (number("heya-queue-open"), number("heya-queue-limit")) {
            state.queue_open = open;
            state.queue_limit = Some(limit);
            state.read = Some(Instant::now());
        }
    }

    pub(crate) fn refused(&self, code: &str, retry_after: Option<u64>) {
        let hold = retry_after.map_or(HOLD, Duration::from_secs);
        let mut state = self.state();
        if !state.holding() {
            state.refusal = Some((code.to_owned(), hold));
        }
        state.held = Some(Instant::now() + hold);
    }

    pub(crate) fn take_refusal(&self) -> Option<(String, Duration)> {
        self.state().refusal.take()
    }
}
