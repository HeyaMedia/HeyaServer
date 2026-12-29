//! What the rooms keep in memory: who is connected, what each member's app last
//! said, how fast an account asks, and the signals to the open sockets. After a
//! restart the apps say it anew.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use schemars::JsonSchema;
use serde::Serialize;
use tokio::sync::{Notify, broadcast};
use uuid::Uuid;

/// An app reports every ten seconds. One that misses three says nothing.
const STALE: Duration = Duration::from_secs(35);

#[derive(Clone, Copy, Debug, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[expect(
    clippy::enum_variant_names,
    reason = "The room protocol calls this reason ended."
)]
pub enum Ended {
    Ended,
    Removed,
    Empty,
}

/// What happened. Each socket makes the event for its own account from it, so
/// that the rights hold at that moment.
#[derive(Clone, Debug)]
pub enum Signal {
    /// The state or the members changed.
    Room(Uuid),
    Member {
        room: Uuid,
        account: Uuid,
    },
    Items {
        room: Uuid,
        revision: i64,
    },
    Message {
        room: Uuid,
        id: i64,
    },
    MessageRemoved {
        room: Uuid,
        id: i64,
    },
    Invited {
        room: Uuid,
        account: Uuid,
    },
    Uninvited {
        room: Uuid,
        accounts: Arc<[Uuid]>,
    },
    Ended {
        room: Uuid,
        accounts: Arc<[Uuid]>,
        reason: Ended,
    },
}

/// What one app of a member said last.
#[derive(Clone, Debug)]
pub(super) struct Output {
    pub entry: Uuid,
    pub ready: bool,
    pub stalled: bool,
    pub behind_ms: i64,
    pub at: Instant,
}

#[derive(Clone, Copy)]
pub(super) enum Pace {
    Change,
    Text,
    Reaction,
    Link,
}

impl Pace {
    /// How many at once, and the time after which one more is allowed.
    fn limit(self) -> (f64, Duration) {
        match self {
            Self::Change => (20.0, Duration::from_millis(200)),
            Self::Text => (5.0, Duration::from_secs(2)),
            Self::Reaction => (10.0, Duration::from_secs(1)),
            // As wrong passwords of an account.
            Self::Link => (10.0, Duration::from_secs(30)),
        }
    }
}

/// A room waits this often for one member within [`PATIENCE`]. Then it goes on
/// without them for as long.
const WAITS: usize = 2;
const PATIENCE: Duration = Duration::from_secs(300);

#[derive(Default)]
struct Waited {
    at: Vec<Instant>,
    gave_up: Option<Instant>,
}

#[derive(Default)]
struct State {
    sockets: HashMap<Uuid, usize>,
    outputs: HashMap<(Uuid, Uuid), HashMap<String, Output>>,
    waited: HashMap<(Uuid, Uuid), Waited>,
    paces: HashMap<(Uuid, u8), (f64, Instant)>,
    /// The rooms whose deadline is to be looked at again.
    changed: HashSet<Uuid>,
}

struct Hub {
    state: Mutex<State>,
    send: broadcast::Sender<Signal>,
    wake: Notify,
}

static HUB: LazyLock<Hub> = LazyLock::new(|| Hub {
    state: Mutex::default(),
    send: broadcast::channel(256).0,
    wake: Notify::new(),
});

fn state() -> MutexGuard<'static, State> {
    HUB.state.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn subscribe() -> broadcast::Receiver<Signal> {
    HUB.send.subscribe()
}

pub(super) fn tell(signal: Signal) {
    let _ = HUB.send.send(signal);
}

/// Let the clock look at the room again.
pub(super) fn wake(room: Uuid) {
    state().changed.insert(room);
    HUB.wake.notify_one();
}

pub(super) async fn woken() -> HashSet<Uuid> {
    HUB.wake.notified().await;
    std::mem::take(&mut state().changed)
}

/// Whether this is the account's first open socket.
pub(super) fn arrive(account: Uuid) -> bool {
    let mut state = state();
    let open = state.sockets.entry(account).or_default();
    *open += 1;
    *open == 1
}

/// Whether it was the last one.
pub(super) fn depart(account: Uuid) -> bool {
    let mut state = state();
    let Some(open) = state.sockets.get_mut(&account) else {
        return false;
    };
    *open -= 1;
    if *open > 0 {
        return false;
    }
    state.sockets.remove(&account);
    true
}

pub(super) fn present(account: Uuid) -> bool {
    state().sockets.contains_key(&account)
}

pub(super) fn all_present() -> Vec<Uuid> {
    state().sockets.keys().copied().collect()
}

/// Note what an app says, and give back what it said before.
pub(super) fn report(room: Uuid, account: Uuid, device: String, output: Output) -> Option<Output> {
    let mut state = state();
    let devices = state.outputs.entry((room, account)).or_default();
    devices.retain(|_, output| output.at.elapsed() < STALE);
    devices.insert(device, output)
}

/// The app of the member that is worst off for this entry. None while no app
/// has spoken of it.
pub(super) fn output(room: Uuid, account: Uuid, entry: Uuid) -> Option<Output> {
    state()
        .outputs
        .get(&(room, account))?
        .values()
        .filter(|output| output.entry == entry && output.at.elapsed() < STALE)
        .min_by_key(|output| (output.ready && !output.stalled, -output.behind_ms))
        .cloned()
}

/// Whether the room waits for the member now that they stalled. It counts.
pub(super) fn wait_again(room: Uuid, account: Uuid) -> bool {
    let mut state = state();
    let waited = state.waited.entry((room, account)).or_default();
    if waited.gave_up.is_some_and(|at| at.elapsed() < PATIENCE) {
        return false;
    }
    waited.gave_up = None;
    waited.at.retain(|at| at.elapsed() < PATIENCE);
    if waited.at.len() >= WAITS {
        *waited = Waited {
            at: Vec::new(),
            gave_up: Some(Instant::now()),
        };
        return false;
    }
    waited.at.push(Instant::now());
    true
}

/// Whether a room that waits counts this member.
pub(super) fn waits_for(room: Uuid, account: Uuid) -> bool {
    state()
        .waited
        .get(&(room, account))
        .and_then(|waited| waited.gave_up)
        .is_none_or(|at| at.elapsed() >= PATIENCE)
}

pub(super) fn forget(room: Uuid, account: Option<Uuid>) {
    let mut state = state();
    let kept = |(r, a): &(Uuid, Uuid)| *r != room || account.is_some_and(|account| *a != account);
    state.outputs.retain(|key, _| kept(key));
    // To leave and come back brings no new patience.
    state
        .waited
        .retain(|(r, _), _| *r != room || account.is_some());
}

/// Take one from what the account may do now. False when it asks too fast.
pub(super) fn allowed(account: Uuid, pace: Pace) -> bool {
    let (burst, refill) = pace.limit();
    let mut state = state();
    if state.paces.len() > 4096 {
        state
            .paces
            .retain(|_, (_, at)| at.elapsed() < Duration::from_secs(600));
    }
    let (level, at) = state
        .paces
        .entry((account, pace as u8))
        .or_insert((0.0, Instant::now()));
    let now = (*level - at.elapsed().as_secs_f64() / refill.as_secs_f64()).max(0.0);
    let free = now + 1.0 <= burst;
    (*level, *at) = (if free { now + 1.0 } else { now }, Instant::now());
    free
}

/// Give back what [`allowed`] took: a right link does not count.
pub(super) fn pardon(account: Uuid, pace: Pace) {
    if let Some((level, _)) = state().paces.get_mut(&(account, pace as u8)) {
        *level = (*level - 1.0).max(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_is_allowed_and_no_more() {
        let account = Uuid::now_v7();
        assert!((0..5).all(|_| allowed(account, Pace::Text)));
        assert!(!allowed(account, Pace::Text));
        assert!(allowed(account, Pace::Reaction), "each has its own");
        pardon(account, Pace::Text);
        assert!(allowed(account, Pace::Text));
    }

    #[test]
    fn the_app_that_is_not_ready_speaks_for_the_member() {
        let (room, account, entry) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let say = |device: &str, entry, ready| {
            let output = Output {
                entry,
                ready,
                stalled: false,
                behind_ms: 0,
                at: Instant::now(),
            };
            report(room, account, device.into(), output);
        };
        assert!(output(room, account, entry).is_none());
        say("app", entry, true);
        assert!(output(room, account, entry).unwrap().ready);
        say("tv", entry, false);
        assert!(!output(room, account, entry).unwrap().ready);
        say("tv", Uuid::now_v7(), true);
        assert!(output(room, account, entry).unwrap().ready, "another title");
        forget(room, None);
        assert!(output(room, account, entry).is_none());
    }

    #[test]
    fn a_room_waits_twice_for_a_member_and_then_goes_on() {
        let (room, account) = (Uuid::now_v7(), Uuid::now_v7());
        assert!(wait_again(room, account) && wait_again(room, account));
        assert!(waits_for(room, account), "still in the second wait");
        assert!(!wait_again(room, account) && !waits_for(room, account));
        assert!(!wait_again(room, account));
        assert!(waits_for(room, Uuid::now_v7()), "others are waited for");
        forget(room, Some(account));
        assert!(!waits_for(room, account), "they left and came back");
        forget(room, None);
        assert!(waits_for(room, account));
    }

    #[test]
    fn only_the_first_and_last_socket_count() {
        let account = Uuid::now_v7();
        assert!(arrive(account) && !arrive(account));
        assert!(!depart(account) && present(account));
        assert!(depart(account) && !present(account));
        assert!(!depart(account));
    }
}
