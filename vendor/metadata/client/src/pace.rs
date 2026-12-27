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
/// Requests that an installation sends in a second, and what it may be ahead of
/// that. The public address refuses more than 300 in ten seconds.
const RATE: f64 = 25.0;
const AHEAD: f64 = 30.0;
/// What a person may be ahead besides.
const PERSON_AHEAD: f64 = 10.0;
/// The longest pause that the service does not ask for itself.
const LONGEST: u64 = 60;
/// A person waits this long for the end of a pause, and learns of it otherwise.
const PATIENCE: Duration = Duration::from_secs(3);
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
    /// Requests ahead of the pace, at this time.
    ahead: f64,
    sent: Option<Instant>,
    /// Nothing is sent before this, after an answer that it was too much.
    paused: Option<Instant>,
    /// Pauses in a row.
    pauses: u32,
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

    /// What is left of a pause.
    fn pause(&self) -> Option<Duration> {
        self.paused?.checked_duration_since(Instant::now())
    }

    /// Count one request, unless it would be too fast.
    fn send(&mut self, background: bool) -> bool {
        let now = Instant::now();
        let since = self.sent.map_or(0.0, |at| (now - at).as_secs_f64());
        self.ahead = (self.ahead - since * RATE).max(0.0);
        self.sent = Some(now);
        let limit = AHEAD + if background { 0.0 } else { PERSON_AHEAD };
        let fits = self.ahead + 1.0 <= limit;
        if fits {
            self.ahead += 1.0;
        }
        fits
    }

    fn holding(&self) -> bool {
        self.held.is_some_and(|until| until > Instant::now())
    }
}

/// The service, or the proxy in front of it, says that it was too much.
pub(crate) const TOO_MANY: &str = "too_many_requests";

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

    /// A turn to send one request. None when a person would wait too long for
    /// the end of a pause.
    pub(crate) async fn slot(&self, background: bool) -> Option<Taken<'_>> {
        loop {
            let pause = self.state().pause();
            if let Some(left) = pause {
                if !background && left > PATIENCE {
                    return None;
                }
                tokio::time::sleep(left).await;
                continue;
            }
            {
                let mut state = self.state();
                let limit = state
                    .request_limit
                    .unwrap_or(OLD_REQUESTS)
                    .saturating_sub(if background { PERSON_REQUESTS } else { 0 })
                    .max(1);
                if state.requests < limit && state.send(background) {
                    state.requests += 1;
                    return Some(Taken {
                        pacer: self,
                        lookup: false,
                    });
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

    /// Hold every request of this installation for as long as the service says.
    /// Without a word it is a growing pause with some chance in it, so that not
    /// all installations come back at once.
    pub(crate) fn pause(&self, retry_after: Option<u64>) {
        let mut state = self.state();
        let running = state.pause();
        // Several that were on their way are refused for the same reason.
        if running.is_none() {
            state.pauses += 1;
        } else if retry_after.is_none() {
            return;
        }
        let wait = match retry_after {
            Some(seconds) => Duration::from_secs(seconds.clamp(1, 3600)),
            None => {
                let whole = (1 << state.pauses.min(6)).min(LONGEST) as f64;
                Duration::from_secs_f64(whole * (0.75 + chance() / 2.0))
            }
        };
        if running.is_none_or(|left| left < wait) {
            state.paused = Some(Instant::now() + wait);
        }
    }

    pub(crate) fn answered(&self) {
        self.state().pauses = 0;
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

/// A number from 0 to 1.
fn chance() -> f64 {
    use std::hash::{BuildHasher, Hasher};
    let number = std::hash::RandomState::new().build_hasher().finish();
    number as f64 / u64::MAX as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_stays_below_the_limit_of_the_public_address() {
        let mut state = State::default();
        let sent = (0..1000).filter(|_| state.send(true)).count();
        assert!((29..=31).contains(&sent), "{sent}");
        assert!(state.send(false));
        // Ten seconds of a first scan, a person included.
        const { assert!(AHEAD + PERSON_AHEAD + 10.0 * RATE < 300.0) };
        state.sent = Some(Instant::now() - Duration::from_secs(1));
        let sent = (0..1000).filter(|_| state.send(true)).count();
        assert!((23..=26).contains(&sent), "{sent}");
    }

    #[test]
    fn pauses_grow_until_an_answer_comes() {
        let pacer = Pacer::default();
        for whole in [2.0, 4.0, 8.0, 16.0, 32.0, 60.0, 60.0] {
            pacer.pause(None);
            // One that was on its way does not make it longer.
            pacer.pause(None);
            let left = pacer.state().pause().unwrap().as_secs_f64();
            assert!((whole * 0.7..=whole * 1.26).contains(&left), "{left}");
            pacer.state().paused = None;
        }
        pacer.answered();
        pacer.pause(Some(7));
        let left = pacer.state().pause().unwrap().as_secs_f64();
        assert!((6.0..=7.0).contains(&left), "{left}");
    }
}
