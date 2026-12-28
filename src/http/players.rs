//! The account's players: what each signed-in client plays, and commands from
//! one to another. Everything here lives in memory and ends with the process.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use aide::axum::{
    ApiRouter,
    routing::{get_with, post_with, put_with},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::sync::broadcast;
use uuid::Uuid;

mod cast_history;
pub(super) use cast_history::{cast_player_id, remember_cast_sightings};

use super::{
    ApiError, Problem, cast,
    client::{Identity, Session, hidden, protected},
};

/// Clients that play report every 15 seconds. A player that misses three is gone.
const STALE: Duration = Duration::from_secs(45);
/// A report this far from the expected position is a seek.
const DRIFT_MS: u64 = 2_000;
const MAX_POSITION: u64 = 9_007_199_254_740_991;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Playing {
    /// The item that plays or is paused. Absent on an idle player.
    item: Option<Uuid>,
    #[serde(default)]
    position_ms: u64,
    duration_ms: Option<u64>,
    #[serde(default)]
    paused: bool,
    /// From 0 to 1.
    volume: f32,
}

impl Playing {
    fn idle() -> Self {
        Self {
            item: None,
            position_ms: 0,
            duration_ms: None,
            paused: false,
            volume: 1.0,
        }
    }

    fn sounds(&self) -> bool {
        self.item.is_some() && !self.paused
    }
}

struct Player {
    name: Option<String>,
    playing: Playing,
    at: Instant,
    /// Set for a device that the server steers. It has no WebSocket.
    device: Option<cast::Device>,
}

impl Player {
    /// A device stays while an app sees it or something plays there.
    fn live(&self) -> bool {
        match &self.device {
            Some(device) => self.playing.item.is_some() || device.seen(),
            None => self.at.elapsed() < STALE,
        }
    }

    fn now(&self) -> Playing {
        let mut playing = self.playing.clone();
        if playing.sounds() {
            playing.position_ms += self.at.elapsed().as_millis() as u64;
            if let Some(end) = playing.duration_ms {
                playing.position_ms = playing.position_ms.min(end);
            }
        }
        playing
    }
}

#[derive(Clone)]
pub(super) enum Signal {
    /// The account's players changed.
    Changed {
        account: Uuid,
    },
    Command {
        player: Uuid,
        command: Instruction,
    },
    /// The account's queue has a new revision.
    Queue {
        account: Uuid,
    },
}

/// What a player receives: a command of its account, or an administrator's message.
#[derive(Clone, Serialize)]
#[serde(untagged)]
pub(super) enum Instruction {
    Control(Command),
    Message(Message),
}

/// Only an administrator sends this, so `Command` leaves it out.
#[derive(Clone, Serialize)]
#[serde(tag = "command", rename = "message")]
pub(super) struct Message {
    pub text: String,
    /// The administrator's username.
    pub from: String,
}

/// One account's players by session.
type Account = HashMap<Uuid, Player>;

struct Hub {
    accounts: Mutex<HashMap<Uuid, Account>>,
    send: broadcast::Sender<Signal>,
}

static HUB: LazyLock<Hub> = LazyLock::new(|| Hub {
    accounts: Mutex::default(),
    send: broadcast::channel(256).0,
});

fn accounts() -> MutexGuard<'static, HashMap<Uuid, Account>> {
    HUB.accounts.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn subscribe() -> broadcast::Receiver<Signal> {
    HUB.send.subscribe()
}

/// Tell the account's clients to read the queue again.
pub(super) fn queue_changed(account: Uuid) {
    let _ = HUB.send.send(Signal::Queue { account });
}

fn changed(account: Uuid) {
    let _ = HUB.send.send(Signal::Changed { account });
}

/// The session's WebSocket is open, so a player that makes no sound is still
/// there without a report.
pub(super) fn alive(account: Uuid, session: Uuid) {
    if let Some(player) = accounts()
        .get_mut(&account)
        .and_then(|players| players.get_mut(&session))
        && !player.playing.sounds()
    {
        player.at = Instant::now();
    }
}

/// Drop the players that stopped reporting.
pub(super) fn expire(account: Uuid) {
    let mut accounts = accounts();
    let Some(entry) = accounts.get_mut(&account) else {
        return;
    };
    let before = entry.len();
    entry.retain(|_, player| player.live());
    if entry.len() != before {
        changed(account);
    }
}

/// What a session's player last reported. None when it is not connected.
fn connected(account: Uuid, session: Uuid) -> Option<Playing> {
    accounts()
        .get(&account)?
        .get(&session)
        .filter(|player| player.live())
        .map(|player| player.playing.clone())
}

/// The title that a session's player has open, playing or paused.
pub(super) fn open_item(account: Uuid, session: Uuid) -> Option<Uuid> {
    connected(account, session)?.item
}

/// That title and where its player is now, in milliseconds.
pub(super) fn place(account: Uuid, session: Uuid) -> Option<(Uuid, u64)> {
    let accounts = accounts();
    let player = accounts
        .get(&account)?
        .get(&session)
        .filter(|player| player.live())?;
    let now = player.now();
    Some((now.item?, now.position_ms))
}

/// Whether that title is paused. None when the player has nothing open.
pub(super) fn paused(account: Uuid, session: Uuid) -> Option<bool> {
    let playing = connected(account, session)?;
    playing.item.map(|_| playing.paused)
}

/// Whether the account has players that report and none of them plays.
pub(super) fn resting(account: Uuid) -> bool {
    accounts().get(&account).is_some_and(|players| {
        let mut live = players
            .values()
            .filter(|player| player.live())
            // A silent device says nothing about the apps.
            .filter(|player| player.device.is_none() || player.playing.item.is_some())
            .peekable();
        live.peek().is_some()
            && live.all(|player| player.playing.item.is_none() || player.playing.paused)
    })
}

/// The app of `session` sees these devices now, and no others.
pub(super) fn nearby(account: Uuid, session: Uuid, found: Vec<cast::Device>) {
    let mut accounts = accounts();
    let players = accounts.entry(account).or_default();
    let mut news = false;
    for player in players.values_mut() {
        if let Some(device) = &mut player.device {
            device.unseen_by(session);
        }
    }
    for mut device in found {
        let id = device.player(account);
        device.seen_by(session);
        let player = players.entry(id).or_insert_with(|| {
            news = true;
            Player {
                name: None,
                playing: Playing::idle(),
                at: Instant::now(),
                device: None,
            }
        });
        news |= player.name.as_deref() != Some(&device.name);
        player.name = Some(device.name.clone());
        if let Some(known) = &mut player.device {
            news |= known.update(device);
        } else {
            player.device = Some(device);
        }
    }
    let before = players.len();
    players.retain(|_, player| player.live());
    news |= players.len() != before;
    drop(accounts);
    if news {
        changed(account);
    }
}

/// Only these accounts may still use the device with this key. What another
/// one plays there stops.
pub(super) fn keep_device_for(key: &str, allowed: &[Uuid]) {
    let mut stop = Vec::new();
    let mut news = Vec::new();
    for (&account, players) in accounts().iter_mut() {
        if allowed.contains(&account) {
            continue;
        }
        for (&id, player) in players {
            let Some(device) = player.device.as_mut().filter(|device| device.has_key(key)) else {
                continue;
            };
            device.unseen();
            news.push(account);
            if player.playing.item.is_some() {
                stop.push(id);
            }
        }
    }
    for player in stop {
        let _ = HUB.send.send(Signal::Command {
            player,
            command: Instruction::Control(Command::Stop {}),
        });
    }
    news.into_iter().for_each(changed);
}

/// The device behind a player and the account that has it.
pub(super) fn device(id: Uuid) -> Option<(Uuid, cast::Device)> {
    accounts().iter().find_map(|(&account, players)| {
        let device = players.get(&id)?.device.clone()?;
        Some((account, device))
    })
}

/// What the driver of a device says about it. With a title, that one stands
/// still in the list until the device reports it.
pub(super) fn device_is(
    account: Uuid,
    id: Uuid,
    device: &cast::Device,
    state: cast::State,
    opens: Option<(Uuid, u64)>,
) {
    let mut accounts = accounts();
    let players = accounts.entry(account).or_default();
    let player = players.entry(id).or_insert_with(|| Player {
        name: Some(device.name.clone()),
        playing: Playing::idle(),
        at: Instant::now(),
        device: Some(device.clone()),
    });
    if let Some(known) = &mut player.device {
        (known.state, known.repeat) = (state, device.repeat);
        (known.dj, known.tracks) = (device.dj, device.tracks);
    }
    if let Some((item, position_ms)) = opens {
        player.at = Instant::now();
        player.playing = Playing {
            item: Some(item),
            position_ms,
            duration_ms: None,
            paused: true,
            volume: player.playing.volume,
        };
    }
    drop(accounts);
    changed(account);
}

/// Nothing plays on this device any more.
pub(super) fn device_rests(account: Uuid, id: Uuid) {
    if let Some(player) = accounts()
        .get_mut(&account)
        .and_then(|players| players.get_mut(&id))
    {
        player.playing = Playing {
            volume: player.playing.volume,
            ..Playing::idle()
        };
        player.at = Instant::now();
    }
    changed(account);
}

/// Hand a command to a session's player. False when it is not connected.
pub(super) fn send_to(account: Uuid, session: Uuid, command: Instruction) -> bool {
    if connected(account, session).is_none() {
        return false;
    }
    let _ = HUB.send.send(Signal::Command {
        player: session,
        command,
    });
    true
}

#[derive(Serialize, JsonSchema)]
struct PlayerView {
    id: Uuid,
    /// The device's name from sign-in.
    name: Option<String>,
    /// Whether this is the player of the session that asks.
    this: bool,
    /// `cast` is a Chromecast that the server steers.
    kind: cast::PlayerKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    cast_protocol: Option<cast::CastProtocol>,
    /// A second casting transport for the same receiver, available to this account.
    #[serde(skip_serializing_if = "Option::is_none")]
    cast_alternate: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    /// Whether the device shows films. Absent for an app.
    #[serde(skip_serializing_if = "Option::is_none")]
    video: Option<bool>,
    /// Absent for an app.
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<cast::State>,
    #[serde(flatten)]
    playing: Playing,
    /// What follows in the queue on a device. Absent for an app.
    #[serde(skip_serializing_if = "Option::is_none")]
    repeat: Option<cast::Repeat>,
    /// Whether a device mixes songs by their beats. Absent for an app.
    #[serde(skip_serializing_if = "Option::is_none")]
    dj_mixing: Option<bool>,
    /// Only while a device plays a film or an episode.
    #[serde(flatten)]
    tracks: Option<cast::Tracks>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Players {
    /// The players that reported within the last 45 seconds, and the devices
    /// that an app of the account sees, by name.
    players: Vec<PlayerView>,
    /// Casting devices this account has seen or used, when requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    cast_history: Option<Vec<cast_history::SeenCastDevice>>,
}

pub(super) fn view(account: Uuid, session: Uuid) -> Players {
    let accounts = accounts();
    let Some(entry) = accounts.get(&account) else {
        return Players {
            players: Vec::new(),
            cast_history: None,
        };
    };
    let mut players: Vec<_> = entry
        .iter()
        .filter(|(_, player)| player.live())
        .map(|(&id, player)| PlayerView {
            id,
            name: player.name.clone(),
            this: id == session,
            kind: match player.device {
                Some(_) => cast::PlayerKind::Cast,
                None => cast::PlayerKind::App,
            },
            cast_protocol: player.device.as_ref().map(cast::Device::protocol),
            cast_alternate: player.device.as_ref().and_then(|device| {
                let mut same = entry.iter().filter(|(other_id, other)| {
                    **other_id != id
                        && other.live()
                        && other
                            .device
                            .as_ref()
                            .is_some_and(|other| other.same_host(device))
                });
                let (other_id, other) = same.next()?;
                (same.next().is_none() && other.device.as_ref()?.protocol() != device.protocol())
                    .then_some(*other_id)
            }),
            model: player.device.as_ref().map(|device| device.model.clone()),
            video: player.device.as_ref().map(|device| device.video),
            state: player.device.as_ref().map(|device| device.state),
            playing: player.now(),
            repeat: player.device.as_ref().map(|device| device.repeat),
            dj_mixing: player.device.as_ref().map(|device| device.dj),
            tracks: player.device.as_ref().and_then(|device| device.tracks),
        })
        .collect();
    players.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    Players {
        players,
        cast_history: None,
    }
}

#[derive(Clone, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Command {
    Play {},
    Pause {},
    Next {},
    Previous {},
    Stop {},
    Seek {
        position_ms: u64,
    },
    /// From 0 to 1.
    Volume {
        level: f32,
    },
    /// Play a song of the account's queue.
    Select {
        item: Uuid,
    },
    /// Play the account's queue on this player.
    Start {
        position_ms: Option<u64>,
        /// Only for a device. Without it nothing changes.
        #[serde(skip_serializing_if = "Option::is_none")]
        repeat: Option<cast::Repeat>,
        /// Only for a device, as `mixing`. Without it nothing changes.
        #[serde(skip_serializing_if = "Option::is_none")]
        dj_mixing: Option<bool>,
    },
    /// Play a movie or an episode. Only for a device that shows films. Without
    /// a position it goes on where the account stopped.
    Open {
        item: Uuid,
        position_ms: Option<u64>,
        file_id: Option<Uuid>,
        /// As in `GET /v1/items/{id}/tracks`.
        audio_track: Option<i32>,
        /// -1 turns subtitles off.
        subtitle_track: Option<i32>,
    },
    /// Play other tracks of the film. Only for a device.
    Tracks {
        audio_track: Option<i32>,
        /// -1 turns subtitles off.
        subtitle_track: Option<i32>,
    },
    /// Only for a device.
    Repeat {
        repeat: cast::Repeat,
    },
    /// Lay the beats of two songs over each other where they fit, when the
    /// account has no fixed crossfade. Only for a device.
    Mixing {
        dj_mixing: bool,
    },
}

impl Command {
    fn valid(&self) -> bool {
        match self {
            Self::Seek { position_ms }
            | Self::Start {
                position_ms: Some(position_ms),
                ..
            }
            | Self::Open {
                position_ms: Some(position_ms),
                ..
            } => *position_ms <= MAX_POSITION,
            Self::Tracks {
                audio_track,
                subtitle_track,
            } => audio_track.is_some() || subtitle_track.is_some(),
            Self::Volume { level } => (0.0..=1.0).contains(level),
            _ => true,
        }
    }
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route("/v1/players", get_with(list, |op| {
            protected(op).id("players").tag("Playback")
                .summary("List the account's players")
                .response::<200, Json<Players>>()
        }))
        .api_route("/v1/players/current", put_with(report, |op| {
            protected(op).id("reportPlayer").tag("Playback")
                .summary("Report what this session's player does")
                .description("Send a report when playback changes, and every 15 seconds while it runs or while no WebSocket is open. The server forgets a player after 45 seconds without one, or when the session's WebSocket closes. A silent player stays as long as its WebSocket is open. A player that starts pauses the others.")
                .response::<204, ()>()
                .response::<400, Json<Problem>>()
        }))
        .api_route("/v1/players/{id}/commands", post_with(command, |op| {
            protected(op).id("commandPlayer").tag("Playback")
                .summary("Control another player of the account")
                .description("The player receives the command as a `command` event on its WebSocket. For a player with the kind `cast`, the server does it. The answer does not wait for the device: its `state` in the list is `connecting`, and `unreachable` when it does not answer.")
                .response::<202, ()>()
                .response::<400, Json<Problem>>()
        }))
}

#[derive(Deserialize, JsonSchema)]
struct PlayerQuery {
    /// Include names and last sightings of casting devices this account may use.
    #[serde(default)]
    cast_history: bool,
}

async fn list(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<PlayerQuery>,
) -> Result<Json<Players>, ApiError> {
    let mut result = view(session.user, session.id);
    if query.cast_history && !session.api_token {
        result.cast_history = Some(cast_history::seen(&pool, &session).await?);
    }
    Ok(Json(result))
}

fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_input")
}

async fn report(
    session: Session,
    State(pool): State<PgPool>,
    Json(playing): Json<Playing>,
) -> Result<StatusCode, ApiError> {
    if playing.position_ms > MAX_POSITION
        || playing.duration_ms.is_some_and(|end| end > MAX_POSITION)
        || !(0.0..=1.0).contains(&playing.volume)
    {
        return Err(invalid());
    }
    let known = accounts()
        .get(&session.user)
        .is_some_and(|a| a.contains_key(&session.id));
    let name = if known {
        None
    } else {
        sqlx::query_scalar("SELECT device_name FROM account_sessions WHERE id=$1")
            .bind(session.id)
            .fetch_one(&pool)
            .await?
    };
    match playing.item {
        Some(title) => super::playback::heard(&pool, session.id, title, playing.paused).await,
        None => super::playback::silent(&pool, session.id, None).await,
    }
    let mut accounts = accounts();
    let players = &mut accounts.entry(session.user).or_default();
    let quiet = players.get(&session.id).is_some_and(|before| {
        let expected = before.now();
        expected.position_ms.abs_diff(playing.position_ms) < DRIFT_MS
            && Playing {
                position_ms: playing.position_ms,
                ..expected
            } == playing
    });
    // One player sounds at a time: the one that starts pauses the others.
    let started = playing.sounds()
        && !players
            .get(&session.id)
            .is_some_and(|before| before.playing.sounds());
    let others: Vec<_> = players
        .iter()
        .filter(|(id, player)| started && **id != session.id && player.playing.sounds())
        .map(|(id, _)| *id)
        .collect();
    let (name, device) = players
        .remove(&session.id)
        .map_or((name, None), |before| (before.name, before.device));
    players.insert(
        session.id,
        Player {
            name,
            playing,
            at: Instant::now(),
            device,
        },
    );
    drop(accounts);
    for player in others {
        let _ = HUB.send.send(Signal::Command {
            player,
            command: Instruction::Control(Command::Pause {}),
        });
    }
    if !quiet {
        changed(session.user);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// A client that closes its event stream can no longer take commands.
pub(super) fn leave(account: Uuid, session: Uuid) {
    let gone = accounts()
        .get_mut(&account)
        .and_then(|players| players.remove(&session));
    if gone.is_some() {
        changed(account);
    }
}

async fn command(
    session: Session,
    Path(Identity { id }): Path<Identity>,
    Json(command): Json<Command>,
) -> Result<StatusCode, ApiError> {
    let device = device(id).map(|(_, device)| device);
    let fits = match command {
        Command::Open { .. } | Command::Tracks { .. } => device.is_some_and(|d| d.video),
        Command::Repeat { .. }
        | Command::Mixing { .. }
        | Command::Start {
            repeat: Some(_), ..
        }
        | Command::Start {
            dj_mixing: Some(_), ..
        } => device.is_some(),
        _ => true,
    };
    if !command.valid() || !fits {
        return Err(invalid());
    }
    if !send_to(session.user, id, Instruction::Control(command)) {
        return Err(hidden());
    }
    Ok(StatusCode::ACCEPTED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_playing_position_moves_and_stops_at_the_end() {
        let at = Instant::now() - Duration::from_secs(10);
        let mut player = Player {
            name: None,
            device: None,
            playing: Playing {
                item: Some(Uuid::from_u128(1)),
                position_ms: 5_000,
                duration_ms: Some(60_000),
                paused: false,
                volume: 1.0,
            },
            at,
        };
        assert!((15_000..16_000).contains(&player.now().position_ms));
        player.playing.duration_ms = Some(12_000);
        assert_eq!(player.now().position_ms, 12_000);
        player.playing.paused = true;
        assert_eq!(player.now().position_ms, 5_000);
    }
}
