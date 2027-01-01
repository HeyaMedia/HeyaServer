//! Slows down password and sign-in code guessing. Only failed sign-ins count, so a household
//! behind one address never waits because of the others' correct passwords.
//! The counts are kept in memory and start again with the server.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    convert::Infallible,
    hash::Hash,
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
/// Guessing one account from one address slows down first, without locking out
/// the owner from another address.
const PAIR: Limit = Limit {
    burst: 10.0,
    refill: Duration::from_secs(30),
};
/// Distributed guesses from outside against one account. Never locks out a
/// sign-in from the home network or from an address where the owner signed in.
const ACCOUNT: Limit = Limit {
    burst: 25.0,
    refill: Duration::from_secs(30),
};
const TRACKED: usize = 4096;
const RECENT: usize = 50;
/// Apps repeat a wrong password with each request. It is noted once in this time.
const REPEAT: Duration = Duration::from_secs(60);

/// The address of who signs in. Forwarding headers count only from a proxy that
/// an administrator trusts, because any client can write them.
pub struct Peer {
    address: Option<IpAddr>,
    home: bool,
}
impl OperationInput for Peer {}
impl<S: Sync> FromRequestParts<S> for Peer {
    type Rejection = Infallible;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        let client = super::network::client(parts);
        Ok(Self {
            address: client.address,
            home: client.home,
        })
    }
}
impl Peer {
    /// The key of the place that a request comes from. None when only a proxy is
    /// known, because anybody can be behind it.
    pub fn place(parts: &Parts) -> Option<String> {
        let client = super::network::client(parts);
        let known = !client.ignored && client.address.is_some() && client.address != client.proxy;
        known.then(|| {
            Self {
                address: client.address,
                home: client.home,
            }
            .key()
        })
    }

    /// One IPv6 client usually has a whole /64 network.
    pub fn key(&self) -> String {
        match self.address {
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
pub struct Refused {
    at: crate::Timestamp,
    /// The account's name. Null when no account has the name that was typed.
    username: Option<String>,
    address: Option<String>,
    /// The device name that the client sent.
    client_name: Option<String>,
    /// True when an attempt limit stopped the request.
    limited: bool,
}

#[derive(Clone, Default, Serialize, JsonSchema)]
pub struct SignIns {
    /// Successful sign-ins since the server started.
    accepted: u64,
    /// Wrong names, passwords or codes since the server started.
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

    fn wait(&self, limit: &Limit) -> Option<u64> {
        let over = self.now(limit) - limit.burst + 1.0;
        (over > 0.0).then(|| (over * limit.refill.as_secs_f64()).ceil() as u64)
    }
}

/// Record one failure in a bounded map, evicting the lowest-level bucket when
/// full so made-up keys can never disable tracking for new targets.
fn record<K: Eq + Hash + Clone>(map: &mut HashMap<K, Bucket>, key: K, limit: &Limit) {
    let now = Instant::now();
    if map.len() >= TRACKED && !map.contains_key(&key) {
        map.retain(|_, bucket| bucket.now(limit) > 0.0);
        if map.len() >= TRACKED
            && let Some(victim) = map
                .iter()
                .min_by(|(_, a), (_, b)| {
                    a.now(limit).total_cmp(&b.now(limit)).then(a.at.cmp(&b.at))
                })
                .map(|(k, _)| k.clone())
        {
            map.remove(&victim);
        }
    }
    let bucket = map.entry(key).or_insert(Bucket {
        level: 0.0,
        at: now,
    });
    bucket.level = bucket.now(limit) + 1.0;
    bucket.at = now;
}

type GuestBuckets = std::sync::LazyLock<Mutex<HashMap<String, Bucket>>>;

/// The page, its poll, and its writes share a budget. A full table of guests
/// can poll from the same address while their searches and covers use theirs.
pub(super) fn allow_guest(place: &str) -> bool {
    static ADDRESSES: GuestBuckets = std::sync::LazyLock::new(Mutex::default);
    allow_guest_request(
        &ADDRESSES,
        place,
        Limit {
            burst: 160.0,
            refill: Duration::from_millis(65),
        },
    )
}

pub(super) fn allow_guest_search(place: &str) -> bool {
    static ADDRESSES: GuestBuckets = std::sync::LazyLock::new(Mutex::default);
    allow_guest_request(
        &ADDRESSES,
        place,
        Limit {
            burst: 36.0,
            refill: Duration::from_millis(250),
        },
    )
}

pub(super) fn allow_guest_cover(place: &str) -> bool {
    static ADDRESSES: GuestBuckets = std::sync::LazyLock::new(Mutex::default);
    allow_guest_request(
        &ADDRESSES,
        place,
        Limit {
            // Thirty guests can load 25 results and six queue covers each.
            burst: 1000.0,
            refill: Duration::from_millis(20),
        },
    )
}

pub(super) fn allow_guest_preview(place: &str) -> bool {
    static ADDRESSES: GuestBuckets = std::sync::LazyLock::new(Mutex::default);
    allow_guest_request(
        &ADDRESSES,
        place,
        Limit {
            burst: 90.0,
            refill: Duration::from_secs(1),
        },
    )
}

fn allow_guest_request(buckets: &GuestBuckets, place: &str, limit: Limit) -> bool {
    let mut addresses = buckets
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if addresses
        .get(place)
        .and_then(|bucket| bucket.wait(&limit))
        .is_some()
    {
        return false;
    }
    record(&mut addresses, place.to_owned(), &limit);
    true
}

#[derive(Default)]
struct State {
    addresses: HashMap<String, Bucket>,
    pairs: HashMap<[String; 2], Bucket>,
    /// Known accounts are counted apart from made-up names.
    known_accounts: HashMap<String, Bucket>,
    unknown_names: HashMap<String, Bucket>,
    /// Addresses where an account has signed in, so outside strangers cannot
    /// lock the owner out there either.
    trusted: HashSet<[String; 2]>,
    seen: SignIns,
    /// When a wrong password of an app was last noted, by address and name.
    apps: HashMap<[String; 2], Instant>,
}
static STATE: std::sync::LazyLock<Mutex<State>> = std::sync::LazyLock::new(Mutex::default);
fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

impl State {
    /// Seconds until another attempt is allowed. Per-address and per-pair
    /// limits always apply first; distributed account-wide limits only apply
    /// to outside addresses that have not signed into that account.
    fn wait(&self, keys: &[String; 2], home: bool) -> Option<u64> {
        let [address, account] = keys;
        let per_address = self.addresses.get(address).and_then(|b| b.wait(&ADDRESS));
        let per_pair = self.pairs.get(keys).and_then(|b| b.wait(&PAIR));
        let distributed = if home || self.trusted.contains(keys) {
            None
        } else {
            self.known_accounts
                .get(account)
                .or_else(|| self.unknown_names.get(account))
                .and_then(|b| b.wait(&ACCOUNT))
        };
        [per_address, per_pair, distributed]
            .into_iter()
            .flatten()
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

    fn fail(&mut self, keys: &[String; 2], known_account: bool) {
        let [address, account] = keys;
        record(&mut self.addresses, address.clone(), &ADDRESS);
        record(&mut self.pairs, keys.clone(), &PAIR);
        if known_account {
            record(&mut self.known_accounts, account.clone(), &ACCOUNT);
        } else {
            record(&mut self.unknown_names, account.clone(), &ACCOUNT);
        }
    }

    fn clear_account(&mut self, keys: &[String; 2]) {
        self.pairs.remove(keys);
        self.known_accounts.remove(&keys[1]);
        if self.trusted.len() >= TRACKED {
            self.trusted.clear();
        }
        self.trusted.insert(keys.clone());
    }
}

/// One attempt to sign in.
pub struct Attempt {
    keys: [String; 2],
    address: Option<IpAddr>,
    home: bool,
    client_name: Option<String>,
}
impl Attempt {
    pub fn new(peer: &Peer, username: &str, client_name: Option<&str>) -> Self {
        let name: String = username.trim().to_lowercase().chars().take(400).collect();
        Self {
            keys: [peer.key(), format!("account:{name}")],
            address: peer.address,
            home: peer.home,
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
        state().wait(&self.keys, self.home)
    }

    pub fn accepted(&self) {
        let mut state = state();
        state.clear_account(&self.keys);
        state.seen.accepted += 1;
    }

    /// The right password outside a sign-in: the failures of the account stop
    /// counting, as after one.
    pub fn forget_failures(&self) {
        state().clear_account(&self.keys);
    }

    pub fn refused(&self, limited: bool, known_account: bool) {
        let mut state = state();
        if limited {
            state.seen.limited += 1;
        } else {
            state.seen.failed += 1;
            state.fail(&self.keys, known_account);
        }
    }

    /// Lists a refusal for administrators. `username` is the stored name: a
    /// password typed into the name field must not be kept.
    pub fn note(&self, username: Option<String>, limited: bool) {
        let mut state = state();
        state.seen.recent.truncate(RECENT - 1);
        state.seen.recent.push_front(Refused {
            at: chrono::Utc::now(),
            username,
            address: self.address.map(|ip| ip.to_string()),
            client_name: self.client_name.clone(),
            limited,
        });
    }
}

pub fn snapshot() -> SignIns {
    state().seen.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(address: &str, name: &str) -> [String; 2] {
        let peer = Peer {
            address: Some(address.parse().unwrap()),
            home: false,
        };
        Attempt::new(&peer, name, None).keys
    }

    #[test]
    fn failures_slow_down_address_first_without_locking_out_the_owner() {
        let mut state = State::default();
        let stranger = keys("192.0.2.1", "Alice");
        for _ in 0..10 {
            assert_eq!(state.wait(&stranger, false), None);
            state.fail(&stranger, true);
        }
        // The stranger's address is slowed down after 10 tries on Alice.
        assert!((1..=30).contains(&state.wait(&stranger, false).unwrap()));
        // The owner at home or another address is NOT locked out by the stranger.
        assert_eq!(state.wait(&keys("192.168.1.5", " alice "), true), None);
        assert_eq!(state.wait(&keys("192.0.2.2", " alice "), false), None);
        // Others at the stranger's address are not slowed down until address burst.
        assert_eq!(state.wait(&keys("192.0.2.1", "bob"), false), None);
        for n in 0..10 {
            state.fail(&keys("192.0.2.1", &format!("guess{n}")), false);
        }
        assert!(state.wait(&keys("192.0.2.1", "bob"), false).is_some());
        assert_eq!(state.wait(&keys("192.0.2.2", "bob"), false), None);
        // Distributed outside guessing eventually slows down fresh outside IPs,
        // while the owner at home is still never locked out.
        for n in 0..25 {
            state.fail(&keys(&format!("198.51.100.{}", n + 1), "alice"), true);
        }
        assert!(state.wait(&keys("203.0.113.9", "alice"), false).is_some());
        assert_eq!(state.wait(&keys("192.168.1.5", "alice"), true), None);
        // A failure stops counting after a while.
        let old = Instant::now()
            .checked_sub(Duration::from_secs(600))
            .unwrap();
        state.pairs.get_mut(&stranger).unwrap().at = old;
        state.addresses.get_mut(&stranger[0]).unwrap().at = old;
        state.known_accounts.get_mut("account:alice").unwrap().at = old;
        assert_eq!(state.wait(&stranger, false), None);
    }

    #[test]
    fn table_saturation_evicts_and_still_throttles_new_targets() {
        let mut state = State::default();
        // Saturate all maps with made-up names across distinct IPv6 /64 subnets.
        for subnet in 0..(TRACKED + 200) {
            let ip = format!("2001:db8:{:x}::1", subnet);
            state.fail(&keys(&ip, &format!("fake{subnet}")), false);
        }
        assert_eq!(state.addresses.len(), TRACKED);
        assert_eq!(state.unknown_names.len(), TRACKED);
        assert!(
            state.known_accounts.is_empty(),
            "made-up names must be counted apart from known accounts"
        );
        // A fresh attacker targeting admin is still recorded and throttled.
        let target = keys("2001:db8:ffff::1", "admin");
        for _ in 0..10 {
            state.fail(&target, true);
        }
        assert!(
            state.wait(&target, false).is_some(),
            "saturation must never disable rate limiting for new targets"
        );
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
        assert_eq!((state.wait(&phone, false), state.seen.failed), (None, 2));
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
            state.fail(&keys("192.0.2.9", &format!("fake{n}")), false);
        }
        assert_eq!(state.unknown_names.len(), TRACKED);
        assert_eq!(state.pairs.len(), TRACKED);
    }
}
