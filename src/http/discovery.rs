//! Let apps find the server on the local network without an address.
//!
//! Heya's own apps look for `_heya._tcp` (Bonjour). That announcement is off by
//! default and holds the name of the computer, its addresses and the port. The
//! apps of Jellyfin ask everybody on a port of their own, and get an answer
//! while the server lets them in.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::RwLock,
    time::Duration,
};

use anyhow::{Context, Result};
use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use tokio::{net::UdpSocket, sync::watch, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use super::{
    jellyfin,
    network::networks,
    server::{self, Address, Place},
};

/// The server setting. `true` announces.
pub(super) const SETTING: &str = "lan_announcement";
const SERVICE: &str = "_heya._tcp.local.";

/// Where the apps of Jellyfin ask, and what they ask.
const JELLYFIN_PORT: u16 = 7359;
const JELLYFIN_QUESTION: &str = "who is jellyfinserver?";
/// Answers in a second, for everybody together.
const ANSWERS: u32 = 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum HomeSearch {
    #[default]
    Off,
    On,
    /// The server listens for its own computer only.
    OnlyHere,
    /// The server runs in a container and nobody added its address for home.
    NoAddress,
    /// The network or another program on this computer did not let it.
    Failed,
}

#[derive(Clone, Copy, Default)]
pub(super) struct State {
    pub(super) heya: HomeSearch,
    pub(super) jellyfin: HomeSearch,
}

static STATE: RwLock<State> = RwLock::new(State {
    heya: HomeSearch::Off,
    jellyfin: HomeSearch::Off,
});

/// What the server does now. A new choice counts after a few seconds.
pub(super) fn state() -> State {
    *STATE
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The name that clients see.
pub(super) fn name() -> String {
    let given = std::env::var("HEYA_SERVER_NAME").unwrap_or_default();
    let host = match given.trim() {
        "" => sysinfo::System::host_name().unwrap_or_default(),
        given => given.to_owned(),
    };
    let host = match given.trim() {
        "" => host.split('.').next().unwrap_or_default(),
        _ => &host,
    };
    // One DNS label holds 63 bytes.
    let mut name: String = host.chars().filter(|c| !c.is_control()).collect();
    while name.len() > 58 {
        name.pop();
    }
    if name.is_empty() { "heya".into() } else { name }
}

pub(super) async fn enabled(pool: &PgPool) -> sqlx::Result<bool> {
    // An offline server is not announced, whatever the setting says.
    if crate::outbound::offline() {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM config WHERE account_id IS NULL AND key=$1 AND value='true')",
    )
    .bind(SETTING)
    .fetch_one(pool)
    .await
}

/// What to announce: a port, and an address when it is not all of this computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub(super) ip: Option<IpAddr>,
    pub(super) port: u16,
}

/// A container sees addresses that nobody else reaches. There only one that an
/// administrator added for home counts.
pub(super) fn target(
    listen: SocketAddr,
    own: &[Address],
    contained: bool,
) -> Result<Target, HomeSearch> {
    if listen.ip().is_loopback() {
        return Err(HomeSearch::OnlyHere);
    }
    if !contained {
        let ip = listen.ip();
        return Ok(Target {
            ip: (!ip.is_unspecified()).then_some(ip),
            port: listen.port(),
        });
    }
    own.iter()
        .filter(|address| address.place == Place::Home)
        .find_map(|address| {
            let at: SocketAddr = address
                .url
                .strip_prefix("http://")
                .and_then(|at| at.parse().or_else(|_| format!("{at}:80").parse()).ok())?;
            Some(Target {
                ip: Some(at.ip()),
                port: at.port(),
            })
        })
        .ok_or(HomeSearch::NoAddress)
}

struct Announcement {
    target: Target,
    daemon: ServiceDaemon,
    service: String,
}

impl Announcement {
    fn start(listen: SocketAddr, target: Target) -> Result<Self> {
        let daemon = ServiceDaemon::new()?;
        // On the loopback interface it would offer every address of the
        // computer, also those of its virtual networks.
        daemon.disable_interface(vec![IfKind::LoopbackV4, IfKind::LoopbackV6])?;
        if listen.ip() == IpAddr::from([0, 0, 0, 0]) {
            daemon.disable_interface(IfKind::IPv6)?;
        }
        let name = name();
        // A name of its own, so that it does not claim the computer's.
        let host = format!("heya-{}.local.", name.replace(' ', "-"));
        let address = target.ip.map(|ip| ip.to_string()).unwrap_or_default();
        let mut service = ServiceInfo::new(
            SERVICE,
            &name,
            &host,
            address,
            target.port,
            None::<std::collections::HashMap<String, String>>,
        )?;
        if target.ip.is_none() {
            service = service.enable_addr_auto();
        }
        let announced = service.get_fullname().to_owned();
        daemon.register(service)?;
        Ok(Self {
            target,
            daemon,
            service: announced,
        })
    }

    /// Say goodbye, so that clients forget the server at once.
    async fn stop(self) {
        if let Ok(done) = self.daemon.unregister(&self.service) {
            let _ = tokio::task::spawn_blocking(move || done.recv_timeout(Duration::from_secs(2)))
                .await;
        }
        let _ = self.daemon.shutdown();
    }
}

/// The address that an app of Jellyfin gets: one that an administrator added
/// for home, or else the one of this computer that reaches the app.
fn address_for(
    app: Ipv4Addr,
    listen: SocketAddr,
    own: &[Address],
    contained: bool,
) -> Option<String> {
    let mut home: Vec<&Address> = own.iter().filter(|a| a.place == Place::Home).collect();
    home.sort_by_key(|address| !address.url.starts_with("https:"));
    if let Some(address) = home.first() {
        return Some(address.url.clone());
    }
    if contained {
        return None;
    }
    let ip = if listen.ip().is_unspecified() {
        // This sends nothing. It only asks the system for the way to the app.
        let way = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
        way.connect((app, JELLYFIN_PORT)).ok()?;
        way.local_addr().ok()?.ip()
    } else {
        listen.ip()
    };
    server::plain(&format!("http://{}", SocketAddr::new(ip, listen.port())))
}

/// Answer the apps of Jellyfin. Only an app at home gets an answer, and only so
/// many in a second: the address of a question can be a lie.
async fn answer(
    socket: UdpSocket,
    listen: SocketAddr,
    id: String,
    own: watch::Receiver<Vec<Address>>,
) {
    let contained = server::contained();
    let mut left = ANSWERS;
    let mut second = tokio::time::Instant::now();
    let mut question = [0; 256];
    loop {
        let Ok((length, from)) = socket.recv_from(&mut question).await else {
            // An answer that nobody took can come back as an error.
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let asked = String::from_utf8_lossy(&question[..length]).to_ascii_lowercase();
        let IpAddr::V4(app) = from.ip().to_canonical() else {
            continue;
        };
        if !asked.contains(JELLYFIN_QUESTION) || !networks().at_home(app.into()) {
            continue;
        }
        if second.elapsed() >= Duration::from_secs(1) {
            (left, second) = (ANSWERS, tokio::time::Instant::now());
        }
        if left == 0 {
            continue;
        }
        left -= 1;
        let address = address_for(app, listen, &own.borrow(), contained);
        if let Some(address) = address {
            let found = serde_json::json!({
                "Address": address,
                "Id": id,
                "Name": "Heya",
                "EndpointAddress": null,
            });
            let _ = socket.send_to(found.to_string().as_bytes(), from).await;
        }
    }
}

async fn listen_for_apps() -> Result<(UdpSocket, String)> {
    let id = jellyfin::server_id().context("the server key cannot be read")?;
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, JELLYFIN_PORT)).await?;
    Ok((socket, id))
}

struct Wanted {
    heya: bool,
    jellyfin: bool,
    own: Vec<Address>,
}

async fn wanted(pool: &PgPool) -> sqlx::Result<Wanted> {
    let heya = enabled(pool).await?;
    let jellyfin = !crate::outbound::offline() && jellyfin::SWITCH.enabled(pool).await?;
    let own = if heya || jellyfin {
        server::own(&mut *pool.acquire().await?).await?
    } else {
        Vec::new()
    };
    Ok(Wanted {
        heya,
        jellyfin,
        own,
    })
}

/// Follow the settings until the server stops. A server that only this computer
/// reaches is never announced.
pub(crate) async fn announce(pool: PgPool, listen: SocketAddr, stop: CancellationToken) {
    let contained = server::contained();
    let mut current: Option<Announcement> = None;
    let mut answering: Option<JoinHandle<()>> = None;
    let (addresses, _) = watch::channel(Vec::new());
    loop {
        match wanted(&pool).await {
            Ok(wanted) => {
                let before = state();
                let target = target(listen, &wanted.own, contained);
                let mut now = State::default();
                // A changed address needs a new announcement.
                let kept = |a: &Announcement| wanted.heya && target == Ok(a.target);
                if let Some(old) = current.take_if(|a| !kept(a)) {
                    old.stop().await;
                }
                if wanted.heya {
                    now.heya = match target {
                        _ if current.is_some() => HomeSearch::On,
                        Err(why) => why,
                        Ok(target) => match Announcement::start(listen, target) {
                            Ok(started) => {
                                current = Some(started);
                                HomeSearch::On
                            }
                            Err(error) => {
                                if before.heya != HomeSearch::Failed {
                                    tracing::warn!(%error, "could not announce the server on the network");
                                }
                                HomeSearch::Failed
                            }
                        },
                    };
                }
                let home = wanted.own.iter().any(|a| a.place == Place::Home);
                addresses.send_replace(wanted.own);
                now.jellyfin = if !wanted.jellyfin {
                    HomeSearch::Off
                } else if listen.ip().is_loopback() {
                    HomeSearch::OnlyHere
                } else if contained && !home {
                    HomeSearch::NoAddress
                } else if answering.is_some() {
                    HomeSearch::On
                } else {
                    match listen_for_apps().await {
                        Ok((socket, id)) => {
                            let own = addresses.subscribe();
                            answering = Some(tokio::spawn(answer(socket, listen, id, own)));
                            HomeSearch::On
                        }
                        Err(error) => {
                            if before.jellyfin != HomeSearch::Failed {
                                tracing::warn!(%error, "could not listen for the search of Jellyfin apps");
                            }
                            HomeSearch::Failed
                        }
                    }
                };
                if now.jellyfin != HomeSearch::On
                    && let Some(old) = answering.take()
                {
                    old.abort();
                }
                *STATE
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = now;
            }
            Err(error) => tracing::warn!(%error, "could not read the announcement setting"),
        }
        tokio::select! {
            () = stop.cancelled() => break,
            () = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
    if let Some(old) = answering {
        old.abort();
    }
    if let Some(running) = current {
        running.stop().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own(url: &str, place: Place) -> Address {
        Address {
            url: url.into(),
            place,
        }
    }

    #[test]
    fn a_container_is_announced_only_at_an_address_for_home() {
        let all = "0.0.0.0:3070".parse().unwrap();
        let outside = own("http://203.0.113.5:3070", Place::Outside);
        let named = own("http://nas.example:3070", Place::Home);
        let list = [outside, named, own("http://192.168.1.20:8080", Place::Home)];
        let port = |ip, port| Ok(Target { ip, port });
        assert_eq!(target(all, &[], false), port(None, 3070));
        assert_eq!(target(all, &list, false), port(None, 3070));
        assert_eq!(target(all, &list[..2], true), Err(HomeSearch::NoAddress));
        let there = "192.168.1.20".parse().ok();
        assert_eq!(target(all, &list, true), port(there, 8080));
        let usual = [own("http://192.168.1.20", Place::Home)];
        assert_eq!(target(all, &usual, true), port(there, 80));
        let near = "127.0.0.1:3070".parse().unwrap();
        assert_eq!(target(near, &list, false), Err(HomeSearch::OnlyHere));
    }

    #[test]
    fn an_app_gets_an_address_that_it_reaches() {
        let all = "0.0.0.0:3070".parse().unwrap();
        let app = Ipv4Addr::LOCALHOST;
        let near = address_for(app, all, &[], false);
        assert_eq!(near.as_deref(), Some("http://127.0.0.1:3070"));
        assert_eq!(address_for(app, all, &[], true), None);
        let list = [
            own("https://heya.example.com", Place::Outside),
            own("http://192.168.1.20:3070", Place::Home),
            own("https://heya.home.example", Place::Home),
        ];
        let best = address_for(app, all, &list, true);
        assert_eq!(best.as_deref(), Some("https://heya.home.example"));
        assert_eq!(address_for(app, all, &list[..1], true), None);
    }

    #[tokio::test]
    async fn only_the_question_of_a_jellyfin_app_gets_an_answer() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let at = socket.local_addr().unwrap();
        let list = vec![own("http://192.168.1.20:3070", Place::Home)];
        let (_keep, own) = watch::channel(list);
        let task = tokio::spawn(answer(
            socket,
            "0.0.0.0:3070".parse().unwrap(),
            "me".into(),
            own,
        ));
        let app = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        app.send_to(b"Who is PlexServer?", at).await.unwrap();
        app.send_to(b"Who is JellyfinServer?", at).await.unwrap();
        let mut answer = [0; 512];
        let wait = Duration::from_secs(5);
        let read = tokio::time::timeout(wait, app.recv_from(&mut answer)).await;
        let (length, _) = read.unwrap().unwrap();
        let found: serde_json::Value = serde_json::from_slice(&answer[..length]).unwrap();
        assert_eq!(found["Address"], "http://192.168.1.20:3070");
        assert_eq!(found["Id"], "me");
        // The first question had no answer.
        let more = tokio::time::timeout(Duration::from_millis(200), app.recv_from(&mut answer));
        assert!(more.await.is_err());
        task.abort();
    }
}
