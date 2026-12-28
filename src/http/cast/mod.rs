//! Playback on a Chromecast. An app finds the devices and reports them. The
//! server connects to one, steers it and lets it fetch the title, so music
//! goes on when the app closes. Such a device is a player of the account like
//! any other, with a sign-in of its own.
mod air;
mod air_video;
mod driver;
mod inside;
mod known;
mod link;
mod stream;
mod title;

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use aide::axum::{ApiRouter, routing::put_with};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, Request, State as Stored},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    ApiError, Problem,
    client::{SignedIn, protected},
    network::Asked,
    players::{self, Command, Instruction, Signal},
    server::{self, Place},
};
use crate::addresses::private_ip;
pub(super) use known::look;

/// The server setting with the address that devices fetch from.
pub(super) const ADDRESS: &str = "cast_address";
pub(super) const CAST_PORT: u16 = 8009;
pub(super) const AIRPLAY_PORT: u16 = 7000;
const MOST: usize = 50;
/// An app reports every five minutes.
const FORGET: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum PlayerKind {
    App,
    Cast,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "DeviceState")]
pub(super) enum State {
    #[default]
    Ready,
    Connecting,
    /// The last try did not reach it.
    Unreachable,
}

/// What follows the last song, or this one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "DeviceRepeat")]
pub(super) enum Repeat {
    #[default]
    Off,
    One,
    All,
}

impl Repeat {
    fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::One => "one",
            Self::All => "all",
        }
    }

    fn named(name: &str) -> Self {
        match name {
            "one" => Self::One,
            "all" => Self::All,
            _ => Self::Off,
        }
    }
}

/// The file of a film on a device and the tracks that play.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(rename = "DeviceTracks")]
pub(super) struct Tracks {
    file_id: Uuid,
    audio_track: Option<i32>,
    /// Null without subtitles.
    subtitle_track: Option<i32>,
}

#[derive(Clone, Debug)]
pub(super) struct Device {
    /// What the device calls itself for ever, unlike its address.
    key: String,
    pub(super) name: String,
    pub(super) model: String,
    pub(super) video: bool,
    pub(super) state: State,
    pub(super) repeat: Repeat,
    /// Whether songs are mixed by their beats.
    pub(super) dj: bool,
    pub(super) tracks: Option<Tracks>,
    address: SocketAddr,
    seen: HashMap<Uuid, Instant>,
}

impl Device {
    /// The ID of the player and of its sign-in: the same for each app of the
    /// account, and after a restart.
    pub(super) fn player(&self, account: Uuid) -> Uuid {
        players::cast_player_id(account, &self.key)
    }

    pub(super) fn same_host(&self, other: &Self) -> bool {
        self.address.ip() == other.address.ip()
    }

    pub(super) fn protocol(&self) -> CastProtocol {
        if self.air() {
            CastProtocol::Airplay
        } else {
            CastProtocol::Chromecast
        }
    }

    /// The transport uses AirPlay.
    fn air(&self) -> bool {
        self.key.starts_with(air::KEY)
    }

    pub(super) fn seen(&self) -> bool {
        self.seen.values().any(|at| at.elapsed() < FORGET)
    }

    pub(super) fn seen_by(&mut self, session: Uuid) {
        self.seen.insert(session, Instant::now());
    }

    /// No account may use it through an earlier report.
    pub(super) fn unseen(&mut self) {
        self.seen.clear();
    }

    pub(super) fn has_key(&self, key: &str) -> bool {
        self.key == key
    }

    pub(super) fn unseen_by(&mut self, session: Uuid) {
        self.seen.remove(&session);
    }

    /// Take over what an app says now. Whether the list shows it differently.
    pub(super) fn update(&mut self, new: Self) -> bool {
        let state = match self.state {
            State::Unreachable => State::Ready,
            state => state,
        };
        let shown = |device: &Self| (device.model.clone(), device.video, device.state);
        let before = shown(self);
        let mut seen = std::mem::take(&mut self.seen);
        seen.extend(new.seen.iter());
        *self = Self {
            state,
            seen,
            repeat: self.repeat,
            dj: self.dj,
            tracks: self.tracks,
            ..new
        };
        shown(self) != before
    }
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/players/nearby",
            put_with(nearby, |op| {
                protected(op)
                    .id("reportNearbyDevices")
                    .tag("Playback")
                    .summary("Report the Chromecasts that this app sees on its network")
                    .description("The list replaces the last one of this sign-in. Send it when it changes and every five minutes, also when it is empty: an app at home then gets the devices that an administrator added by hand. Devices that the account may not use are left out. A device is a player of the account while one of its apps sees it, and while the server plays there. `not_a_private_address` means that a device is not at home.")
                    .response::<204, ()>()
                    .response::<400, Json<Problem>>()
                    .response::<403, Json<Problem>>()
            }),
        )
        // Outside the OpenAPI document: only a device that plays reads it.
        .route(
            "/v1/players/pictures/{key}",
            axum::routing::get(picture),
        )
        .route(
            "/v1/players/streams/{name}",
            axum::routing::get(stream::send),
        )
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum DeviceKind {
    Cast,
    /// An AirPlay speaker or a receiver that can fetch video.
    Airplay,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NearbyDevice {
    kind: DeviceKind,
    /// The `id` of its announcement, which stays when the address changes.
    key: String,
    name: String,
    model: String,
    /// An IP address of the home network.
    address: IpAddr,
    port: u16,
    /// Whether it has a screen.
    video: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum CastProtocol {
    Chromecast,
    Airplay,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Nearby {
    /// The address of this server as the app uses it (kept for compatibility;
    /// ignored by the server, which always chooses its own address).
    #[allow(dead_code)]
    server: String,
    /// At most 50.
    devices: Vec<NearbyDevice>,
    /// An open device picker may check recently seen receivers on this network.
    #[serde(default)]
    check_known: bool,
}

fn link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unicast_link_local(),
    }
}

/// Only debug service tests with an explicit opt-in may talk to a local
/// stand-in on loopback and an ephemeral port.
pub(super) fn test_standin() -> bool {
    cfg!(debug_assertions) && std::env::var_os("HEYA_TEST_CAST_STANDIN").is_some()
}

/// An address at home. Link-local, cloud metadata and loopback addresses are
/// never accepted.
pub(super) fn at_home(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    if link_local(ip) {
        return false;
    }
    if ip.is_loopback() {
        return test_standin();
    }
    private_ip(ip)
}

/// Only the ports of Chromecast and AirPlay are accepted for discovered
/// devices; other ports require an administrator to enter the device by hand.
pub(super) fn standard_port(air: bool, port: u16) -> bool {
    let expected = if air { AIRPLAY_PORT } else { CAST_PORT };
    port == expected || test_standin()
}

async fn nearby(
    SignedIn(session): SignedIn,
    Stored(pool): Stored<PgPool>,
    Asked(client): Asked,
    Json(input): Json<Nearby>,
) -> Result<StatusCode, ApiError> {
    if !client.home {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "home_only"));
    }
    let refused = |code| ApiError::new(StatusCode::BAD_REQUEST, code);
    let fits = |text: &str, most| (1..=most).contains(&text.trim().chars().count());
    if input.devices.len() > MOST {
        return Err(refused("invalid_input"));
    }
    let mut found = Vec::with_capacity(input.devices.len());
    for device in input.devices {
        let known = fits(&device.key, 200) && fits(&device.name, 200) && device.port > 0;
        if !known || device.model.chars().count() > 200 {
            return Err(refused("invalid_input"));
        }
        if !at_home(device.address) {
            return Err(refused("not_a_private_address"));
        }
        let air = device.kind == DeviceKind::Airplay;
        if air && !device.video && air::clock().is_none() {
            continue;
        }
        let kind = if air { air::KEY } else { "" };
        found.push(Device {
            key: format!("{kind}{}", known::key(&device.key)),
            // The name of a sign-in has at most 80 characters.
            name: device.name.trim().chars().take(80).collect(),
            model: device.model,
            video: device.video,
            state: State::Ready,
            repeat: Repeat::Off,
            dj: false,
            tracks: None,
            address: SocketAddr::new(device.address.to_canonical(), device.port),
            seen: HashMap::new(),
        });
    }
    let (user, admin) = (session.user, session.admin);
    let mut found = known::allowed(&pool, user, admin, found).await?;
    if input.check_known
        && let Some(address) = client.address
    {
        known::check_recent(&pool, user, admin, address, &mut found).await?;
    }
    players::nearby(user, session.id, found);
    Ok(StatusCode::NO_CONTENT)
}

/// The address that an administrator chose.
pub(super) async fn chosen_address(pool: &PgPool) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT value FROM config WHERE account_id IS NULL AND key=$1")
        .bind(ADDRESS)
        .fetch_optional(pool)
        .await
}

fn host_ip(url: &str) -> Option<IpAddr> {
    let url = reqwest::Url::parse(url).ok()?;
    url.host_str()?.trim_matches(['[', ']']).parse().ok()
}

/// Where a device finds this server. Chosen strictly from the server's own
/// addresses, never from what a client sent. A Chromecast asks a public DNS
/// server, so an IP address at home is best, and it cannot check the
/// certificate of one.
fn best_address(own: Vec<String>) -> Option<String> {
    let near = |url: &String| url.starts_with("http://") && host_ip(url).is_some_and(at_home);
    if let Some(local) = own.iter().find(|url| near(url)) {
        return Some(local.clone());
    }
    own.into_iter().next()
}

async fn fetch_address(pool: &PgPool) -> sqlx::Result<Option<String>> {
    if let Some(chosen) = chosen_address(pool).await? {
        return Ok(Some(chosen));
    }
    let configured = server::own(&mut *pool.acquire().await?).await?;
    let mut own: Vec<String> = configured
        .iter()
        .filter(|address| address.place == Place::Home)
        .map(|address| address.url.clone())
        .collect();
    own.extend(server::found().into_iter().map(|address| address.url));
    if test_standin()
        && let Some(listen) = server::listens()
    {
        own.push(format!("http://{listen}"));
    }
    own.extend(
        configured
            .into_iter()
            .filter(|address| address.place != Place::Home)
            .map(|address| address.url),
    );
    Ok(best_address(own))
}

/// The devices that a driver steers now.
static DRIVERS: LazyLock<Mutex<HashMap<Uuid, mpsc::Sender<Command>>>> =
    LazyLock::new(Mutex::default);

fn drivers() -> MutexGuard<'static, HashMap<Uuid, mpsc::Sender<Command>>> {
    DRIVERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Do what players of the account tell the devices, until the server stops.
/// What plays goes on without the server. The next start, with `resume`, takes
/// the devices up again.
pub(crate) fn follow(
    pool: PgPool,
    stop: CancellationToken,
    resume: bool,
) -> impl Future<Output = ()> {
    let mut signals = players::subscribe();
    async move {
        if resume && let Err(error) = driver::resume(&pool, &stop).await {
            tracing::warn!(%error, "could not look for the Chromecasts that played");
        }
        loop {
            let signal = tokio::select! {
                () = stop.cancelled() => return,
                signal = signals.recv() => signal,
            };
            match signal {
                Ok(Signal::Command {
                    player,
                    command: Instruction::Control(command),
                }) => tell(&pool, &stop, player, command),
                Err(broadcast::error::RecvError::Closed) => return,
                _ => {}
            }
        }
    }
}

fn tell(pool: &PgPool, stop: &CancellationToken, player: Uuid, command: Command) {
    let mut drivers = drivers();
    if let Some(driver) = drivers.get(&player) {
        // Without room somebody presses faster than the device follows.
        let _ = driver.try_send(command);
        return;
    }
    // Only these two begin something.
    if !matches!(command, Command::Start { .. } | Command::Open { .. }) {
        return;
    }
    let Some((account, device)) = players::device(player) else {
        return;
    };
    let (send, commands) = mpsc::channel(32);
    let _ = send.try_send(command);
    drivers.insert(player, send);
    driver::spawn(pool, stop, account, device, commands, None);
}

/// The picture of what a device plays. The device has no sign-in for the
/// pictures of the library, so each one gets an address that nobody can guess.
struct Shown {
    key: String,
    kind: HeaderValue,
    bytes: Bytes,
}

static PICTURES: LazyLock<Mutex<HashMap<Uuid, Shown>>> = LazyLock::new(Mutex::default);

fn pictures() -> MutexGuard<'static, HashMap<Uuid, Shown>> {
    PICTURES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Show this picture for the player, in place of its last one.
fn show(player: Uuid, kind: &str, bytes: Bytes) -> Option<String> {
    let shown = Shown {
        key: crate::account::token(),
        kind: HeaderValue::from_str(kind).ok()?,
        bytes,
    };
    let path = format!("/v1/players/pictures/{}", shown.key);
    pictures().insert(player, shown);
    Some(path)
}

/// The picture that this player shows.
fn shown(player: Uuid) -> Option<(String, Bytes)> {
    let pictures = pictures();
    let shown = pictures.get(&player)?;
    let kind = shown.kind.to_str().ok()?.to_owned();
    Some((kind, shown.bytes.clone()))
}

async fn picture(Path(key): Path<String>) -> Result<Response, ApiError> {
    let pictures = pictures();
    let shown = pictures.values().find(|shown| shown.key == key);
    let shown = shown.ok_or_else(super::client::hidden)?;
    let headers = [(header::CONTENT_TYPE, shown.kind.clone())];
    Ok((headers, shown.bytes.clone()).into_response())
}

/// The page on a Chromecast comes from Google, so its browser reads a stream
/// or subtitles only when this server allows it. Whoever has the ticket may
/// read the file anyway, and no cookie is involved.
pub(super) async fn open_to_devices(request: Request, next: Next) -> Response {
    let uri = request.uri();
    let ticket = |query: &str| query.split('&').any(|part| part.starts_with("ticket="));
    let open = uri.path().starts_with("/v1/players/pictures/")
        || uri.path().starts_with(stream::PATH)
        || uri.path().starts_with("/v1/") && uri.query().is_some_and(ticket);
    if !open || !request.headers().contains_key(header::ORIGIN) {
        return next.run(request).await;
    }
    let mut response = if request.method() == Method::OPTIONS {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    for (name, value) in [
        (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        (header::ACCESS_CONTROL_ALLOW_METHODS, "GET, HEAD, OPTIONS"),
        (
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            "Range, Content-Type, Accept-Encoding",
        ),
        (
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            "Accept-Ranges, Content-Length, Content-Range",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(key: &str) -> Device {
        Device {
            key: key.into(),
            name: "Living room".into(),
            model: "Chromecast".into(),
            video: true,
            state: State::Unreachable,
            repeat: Repeat::Off,
            dj: false,
            tracks: None,
            address: "192.168.1.9:8009".parse().unwrap(),
            seen: HashMap::new(),
        }
    }

    #[test]
    fn a_device_is_one_player_for_each_account() {
        let (one, two) = (Uuid::from_u128(1), Uuid::from_u128(2));
        assert_eq!(device("a").player(one), device("a").player(one));
        assert_ne!(device("a").player(one), device("a").player(two));
        assert_ne!(device("a").player(one), device("b").player(one));
    }

    #[test]
    fn a_device_stays_while_one_app_sees_it() {
        let (one, two) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut known = device("a");
        known.seen_by(one);
        let mut again = device("a");
        again.state = State::Ready;
        again.seen_by(two);
        // A report is a reason to try it again.
        assert!(known.update(again.clone()) && known.state == State::Ready);
        assert!(!known.update(again));
        known.unseen_by(one);
        assert!(known.seen());
        known.unseen_by(two);
        assert!(!known.seen());
    }

    #[test]
    fn a_device_fetches_from_an_ip_address_at_home() {
        let home = vec![
            "https://heya.example.com".into(),
            "http://192.168.1.2:3070".into(),
        ];
        assert_eq!(
            best_address(home).as_deref(),
            Some("http://192.168.1.2:3070")
        );
        // Link-local and loopback URLs are never preferred as home addresses.
        let unsafe_first = vec![
            "http://169.254.169.254:80".into(),
            "http://127.0.0.1:3070".into(),
            "http://192.168.1.2:3070".into(),
        ];
        assert_eq!(
            best_address(unsafe_first).as_deref(),
            Some("http://192.168.1.2:3070")
        );
        // Without a home IP, falls back only to the server's own address, or None.
        assert_eq!(
            best_address(vec!["https://heya.example.com".into()]).as_deref(),
            Some("https://heya.example.com")
        );
        assert_eq!(best_address(vec![]), None);
    }

    #[test]
    fn only_a_device_at_home_is_connected_to() {
        for good in ["192.168.1.9", "10.0.0.5", "172.16.0.5", "fd00::1"] {
            assert!(at_home(good.parse().unwrap()), "{good}");
        }
        for bad in [
            "8.8.8.8",
            "::ffff:8.8.8.8",
            "169.254.169.254",
            "169.254.0.1",
            "::ffff:169.254.169.254",
            "fe80::1",
            "127.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(!at_home(bad.parse().unwrap()), "{bad}");
        }
    }

    #[test]
    fn discovered_devices_must_use_standard_ports() {
        assert!(standard_port(false, CAST_PORT));
        assert!(standard_port(true, AIRPLAY_PORT));
        for port in [1, 22, 80, 443, 5432, 6379, AIRPLAY_PORT] {
            assert!(!standard_port(false, port), "cast port {port}");
        }
        for port in [1, 22, 80, 443, 5432, 6379, CAST_PORT] {
            assert!(!standard_port(true, port), "airplay port {port}");
        }
    }
}
