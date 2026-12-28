//! Slows down password guessing. Only failed sign-ins count, so a household
//! behind one address never waits because of the others' correct passwords.
//! The counts are kept in memory and start again with the server.
use std::{
    collections::{HashMap, VecDeque},
    convert::Infallible,
    net::{IpAddr, Ipv6Addr},
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};

use aide::OperationInput;
use axum::{extract::FromRequestParts, http::request::Parts};
use schemars::JsonSchema;
use serde::Serialize;

struct Limit {
    /// Failures in a row before the next attempt has to wait.
    burst: f64,
    /// How long one failure counts.
    refill: Duration,
}
const ADDRESS: Limit = Limit {
    burst: 20.0,
    refill: Duration::from_secs(15),
};
const ACCOUNT: Limit = Limit {
    burst: 10.0,
    refill: Duration::from_secs(30),
};
const TRACKED: usize = 4096;
const RECENT: usize = 50;
/// Apps repeat a wrong password with each request. It is noted once in this time.
const REPEAT: Duration = Duration::from_secs(60);

/// The address of who signs in. Forwarding headers count only from a proxy that
/// an administrator trusts, because any client can write them.
pub(super) struct Peer(Option<IpAddr>);
impl OperationInput for Peer {}
impl<S: Sync> FromRequestParts<S> for Peer {
    type Rejection = Infallible;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        Ok(Self(super::network::client(parts).address))
    }
}
impl Peer {
    /// The key of the place that a request comes from. None when only a proxy is
    /// known, because anybody can be behind it.
    pub(super) fn place(parts: &Parts) -> Option<String> {
        let client = super::network::client(parts);
        let known = !client.ignored && client.address.is_some() && client.address != client.proxy;
        known.then(|| Self(client.address).key())
    }

    /// One IPv6 client usually has a whole /64 network.
    pub(super) fn key(&self) -> String {
        match self.0 {
            Some(IpAddr::V6(ip)) => {
                let network = u128::from(ip) >> 64 << 64;
                format!("address:{}", Ipv6Addr::from(network))
            }
            Some(ip) => format!("address:{ip}"),
            None => "address:".into(),
        }
    }
}

#[derive(Clone, Serialize, JsonSchema)]
pub(super) struct Refused {
    at: crate::Timestamp,
    /// The account's name. Null when no account has the name that was typed.
    username: Option<String>,
    address: Option<String>,
    /// The device name that the client sent.
    client_name: Option<String>,
    /// True when the server refused without checking the password.
    limited: bool,
}

#[derive(Clone, Default, Serialize, JsonSchema)]
pub(super) struct SignIns {
    /// Successful sign-ins since the server started.
    accepted: u64,
    /// Wrong names or passwords since the server started.
    failed: u64,
    /// Attempts refused after too many failures.
    limited: u64,
    /// The latest failures, newest first. Up to 50.
    recent: VecDeque<Refused>,
}

struct Bucket {
    /// How many failures still count.
    level: f64,
    at: Instant,
}
impl Bucket {
    fn now(&self, limit: &Limit) -> f64 {
        (self.level - self.at.elapsed().as_secs_f64() / limit.refill.as_secs_f64()).max(0.0)
    }
}

#[derive(Default)]
struct State {
    failures: HashMap<String, Bucket>,
    seen: SignIns,
    /// When a wrong password of an app was last noted, by address and name.
    apps: HashMap<[String; 2], Instant>,
}
static STATE: std::sync::LazyLock<Mutex<State>> = std::sync::LazyLock::new(Mutex::default);
fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn limit(key: &str) -> &'static Limit {
    if key.starts_with("address:") {
        &ADDRESS
    } else {
        &ACCOUNT
    }
}

impl State {
    /// Seconds until another attempt is allowed.
    fn wait(&self, keys: &[String]) -> Option<u64> {
        keys.iter()
            .filter_map(|key| {
                let limit = limit(key);
                let over = self.failures.get(key)?.now(limit) - limit.burst + 1.0;
                (over > 0.0).then(|| (over * limit.refill.as_secs_f64()).ceil() as u64)
            })
            .max()
    }

    fn first_of_app(&mut self, keys: &[String; 2]) -> bool {
        if self.apps.len() >= TRACKED {
            self.apps.retain(|_, at| at.elapsed() < REPEAT);
        }
        if self.apps.len() >= TRACKED || self.apps.get(keys).is_some_and(|at| at.elapsed() < REPEAT)
        {
            return false;
        }
        self.apps.insert(keys.clone(), Instant::now());
        self.seen.failed += 1;
        true
    }

    fn fail(&mut self, keys: &[String]) {
        if self.failures.len() >= TRACKED {
            self.failures
                .retain(|key, bucket| bucket.now(limit(key)) > 0.0);
        }
        for key in keys {
            // A flood of made-up names must not use up the memory.
            if self.failures.len() >= TRACKED && !self.failures.contains_key(key) {
                continue;
            }
            let bucket = self.failures.entry(key.clone()).or_insert(Bucket {
                level: 0.0,
                at: Instant::now(),
            });
            bucket.level = bucket.now(limit(key)) + 1.0;
            bucket.at = Instant::now();
        }
    }
}

/// One attempt to sign in.
pub(super) struct Attempt {
    keys: [String; 2],
    address: Option<IpAddr>,
    client_name: Option<String>,
}
impl Attempt {
    pub fn new(peer: &Peer, username: &str, client_name: Option<&str>) -> Self {
        let name: String = username.trim().to_lowercase().chars().take(400).collect();
        Self {
            keys: [peer.key(), format!("account:{name}")],
            address: peer.0,
            client_name: client_name.map(str::to_owned),
        }
    }

    /// A wrong password of an app that sends one with each request. It never
    /// makes anybody wait: an old phone would lock its owner out of Heya. None
    /// when the same one was noted just now.
    pub fn of_app(peer: &Peer, username: &str, app: Option<&str>) -> Option<Self> {
        let attempt = Self::new(peer, username, app);
        state().first_of_app(&attempt.keys).then_some(attempt)
    }

    /// Seconds to wait when there were too many failures.
    pub fn wait(&self) -> Option<u64> {
        state().wait(&self.keys)
    }

    pub fn accepted(&self) {
        let mut state = state();
        state.failures.remove(&self.keys[1]);
        state.seen.accepted += 1;
    }

    /// The right password outside a sign-in: the failures of the account stop
    /// counting, as after one.
    pub fn forget_failures(&self) {
        state().failures.remove(&self.keys[1]);
    }

    pub fn refused(&self, limited: bool) {
        let mut state = state();
        if limited {
            state.seen.limited += 1;
        } else {
            state.seen.failed += 1;
            state.fail(&self.keys);
        }
    }

    /// Lists a refusal for administrators. `username` is the stored name: a
    /// password typed into the name field must not be kept.
    pub fn note(self, username: Option<String>, limited: bool) {
        let mut state = state();
        state.seen.recent.truncate(RECENT - 1);
        state.seen.recent.push_front(Refused {
            at: chrono::Utc::now(),
            username,
            address: self.address.map(|ip| ip.to_string()),
            client_name: self.client_name,
            limited,
        });
    }
}

pub(super) fn snapshot() -> SignIns {
    state().seen.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(address: &str, name: &str) -> [String; 2] {
        let peer = Peer(Some(address.parse().unwrap()));
        Attempt::new(&peer, name, None).keys
    }

    #[test]
    fn failures_slow_down_an_account_and_an_address() {
        let mut state = State::default();
        let first = keys("192.0.2.1", "Alice");
        for _ in 0..10 {
            assert_eq!(state.wait(&first), None);
            state.fail(&first);
        }
        assert!((1..=30).contains(&state.wait(&first).unwrap()));
        // The same account waits everywhere. Others at that address do not yet.
        assert!(state.wait(&keys("192.0.2.2", " alice ")).is_some());
        assert_eq!(state.wait(&keys("192.0.2.1", "bob")), None);
        for n in 0..10 {
            state.fail(&keys("192.0.2.1", &format!("guess{n}")));
        }
        assert!(state.wait(&keys("192.0.2.1", "bob")).is_some());
        assert_eq!(state.wait(&keys("192.0.2.2", "bob")), None);
        // A failure stops counting after a while.
        let old = Instant::now().checked_sub(Duration::from_secs(60));
        state.failures.get_mut("account:alice").unwrap().at = old.unwrap();
        assert_eq!(state.wait(&keys("192.0.2.2", "alice")), None);
    }

    #[test]
    fn a_wrong_password_of_an_app_makes_nobody_wait() {
        let mut state = State::default();
        let phone = keys("192.0.2.1", "alice");
        assert!(state.first_of_app(&phone));
        for _ in 0..300 {
            assert!(!state.first_of_app(&phone));
        }
        assert!(state.first_of_app(&keys("192.0.2.2", "alice")));
        assert_eq!((state.wait(&phone), state.seen.failed), (None, 2));
    }

    #[test]
    fn an_ipv6_network_is_one_address() {
        assert_eq!(keys("2001:db8::1", "a"), keys("2001:db8::ffff:2", "a"));
        assert_ne!(keys("2001:db8::1", "a"), keys("2001:db8:0:1::1", "a"));
    }

    #[test]
    fn made_up_names_do_not_fill_the_memory() {
        let mut state = State::default();
        for n in 0..TRACKED + 100 {
            state.fail(&[format!("account:{n}")]);
        }
        assert_eq!(state.failures.len(), TRACKED);
    }
}
