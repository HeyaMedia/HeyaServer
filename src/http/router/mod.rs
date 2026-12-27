//! "Reach this server from outside": Heya asks the router at home to forward a
//! port. Off until an administrator turns it on, and only while everybody
//! outside has to use HTTPS and no administrator has a password that anybody
//! would guess. The router forwards for one hour at a time, so a server that is
//! gone leaves no open port. What the router has is in the database: at an
//! update two servers run for a moment, and the old one takes nothing back.
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use anyhow::Result;
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::{
    discovery::{self, HomeSearch},
    door,
    secure::{self, Secure},
    server,
};

mod pmp;
mod upnp;

const LEASE: Duration = Duration::from_secs(3600);
/// After a try that failed.
const AGAIN: Duration = Duration::from_secs(60);
const LOOK: Duration = Duration::from_secs(5);
/// One server at a time talks to the router.
const LOCK: i64 = 0x6865_7961_706f_7274;

static NOW: Notify = Notify::const_new();

/// An administrator changed something.
pub(super) fn wake() {
    NOW.notify_one();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "RouterWay")]
pub(super) enum Way {
    Pcp,
    NatPmp,
    Upnp,
}

impl Way {
    fn name(self) -> &'static str {
        match self {
            Self::Pcp => "pcp",
            Self::NatPmp => "nat_pmp",
            Self::Upnp => "upnp",
        }
    }
    fn named(name: &str) -> Self {
        match name {
            "pcp" => Self::Pcp,
            "nat_pmp" => Self::NatPmp,
            _ => Self::Upnp,
        }
    }
}

/// Why the port is not open, or does not help.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "RouterProblem")]
pub(super) enum Problem {
    /// No router answers. Most have this switched off, and a container network
    /// keeps the question inside.
    NoRouter,
    /// The router does not allow it.
    Refused,
    /// The router forwards this port to something else already.
    Taken,
    /// The router only opens ports that stay open forever.
    OnlyForever,
    /// The router has no public address itself: another router or the internet
    /// provider stands before it.
    DoubleNat,
    /// The server runs in a container and nobody added its address for home.
    NoAddress,
    /// The server listens for its own computer only.
    OnlyHere,
    /// The server sends nothing to other computers.
    Offline,
}

impl Problem {
    const ALL: [Self; 8] = [
        Self::NoRouter,
        Self::Refused,
        Self::Taken,
        Self::OnlyForever,
        Self::DoubleNat,
        Self::NoAddress,
        Self::OnlyHere,
        Self::Offline,
    ];
    fn name(self) -> &'static str {
        match self {
            Self::NoRouter => "no_router",
            Self::Refused => "refused",
            Self::Taken => "taken",
            Self::OnlyForever => "only_forever",
            Self::DoubleNat => "double_nat",
            Self::NoAddress => "no_address",
            Self::OnlyHere => "only_here",
            Self::Offline => "offline",
        }
    }
    pub(super) fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|problem| problem.name() == name)
    }
}

/// What has to be right before a port opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "RouterMissing")]
pub(super) enum Missing {
    /// The server has no certificate.
    Https,
    /// Secure connections are not `required`.
    Required,
    /// An administrator has the password `admin` or their username.
    Password,
}

/// A port to ask the router for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Wish {
    /// The address of this computer towards the router.
    own: Ipv4Addr,
    /// Where the router sends the connections.
    inside: Ipv4Addr,
    inside_port: u16,
    outside_port: u16,
    nonce: [u8; 12],
}

/// A port that the router gave.
#[derive(Debug, PartialEq, Eq)]
struct Given {
    way: Way,
    port: u16,
    /// The address of the router on its other side.
    address: Option<IpAddr>,
    seconds: u32,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub(super) struct Row {
    pub(super) enabled: bool,
    pub(super) outside_port: i32,
    pub(super) inside_address: Option<String>,
    pub(super) inside_port: Option<i32>,
    nonce: Vec<u8>,
    pub(super) problem: Option<String>,
    tried_at: Option<crate::Timestamp>,
    pub(super) made_way: Option<String>,
    made_inside_address: Option<String>,
    made_inside_port: Option<i32>,
    made_asked_port: Option<i32>,
    pub(super) made_outside_port: Option<i32>,
    pub(super) made_address: Option<String>,
    pub(super) made_until: Option<crate::Timestamp>,
}

impl Row {
    pub(super) fn way(&self) -> Option<Way> {
        self.made_way.as_deref().map(Way::named)
    }

    /// What the router has now, with the address that this computer has now.
    fn made(&self, own: Ipv4Addr) -> Option<(Way, Wish)> {
        Some((
            self.way()?,
            Wish {
                own,
                inside: self.made_inside_address.as_ref()?.parse().ok()?,
                inside_port: self.made_inside_port?.try_into().ok()?,
                outside_port: self.made_asked_port?.try_into().ok()?,
                nonce: self.nonce.as_slice().try_into().ok()?,
            },
        ))
    }
}

pub(super) async fn row(pool: &PgPool) -> sqlx::Result<Option<Row>> {
    sqlx::query_as(
        "SELECT enabled,outside_port,host(inside_address) AS inside_address,inside_port,nonce,
                problem,tried_at,made_way,host(made_inside_address) AS made_inside_address,
                made_inside_port,made_asked_port,made_outside_port,
                host(made_address) AS made_address,made_until
         FROM router_port",
    )
    .fetch_optional(pool)
    .await
}

/// What stands in the way of an open port. When the port leads `elsewhere`, a
/// proxy there can have HTTPS.
pub(super) async fn missing(pool: &PgPool, elsewhere: bool) -> Result<Vec<Missing>> {
    let mut missing = Vec::new();
    if !door::has_tls() && !(elsewhere && secure::possible()) {
        missing.push(Missing::Https);
    }
    if secure::stored(pool).await? != Secure::Required {
        missing.push(Missing::Required);
    }
    if crate::account::guessable_admin(pool).await? {
        missing.push(Missing::Password);
    }
    Ok(missing)
}

/// The address of this computer on the way out. This sends nothing.
fn own_address() -> Option<Ipv4Addr> {
    let way = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    way.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match way.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() && !ip.is_loopback() => Some(ip),
        _ => None,
    }
}

/// Where the router should send the connections, when nobody chose another place.
pub(super) async fn inside(pool: &PgPool) -> Result<Result<(Ipv4Addr, u16), Problem>> {
    let Some(listen) = server::listens() else {
        return Ok(Err(Problem::OnlyHere));
    };
    let own = server::own(&mut *pool.acquire().await?).await?;
    Ok(match discovery::target(listen, &own, server::contained()) {
        Ok(target) => match target
            .ip
            .map_or_else(own_address, |ip| match ip.to_canonical() {
                IpAddr::V4(ip) => Some(ip),
                IpAddr::V6(_) => None,
            }) {
            Some(ip) => Ok((ip, target.port)),
            None => Err(Problem::NoAddress),
        },
        Err(HomeSearch::NoAddress) => Err(Problem::NoAddress),
        Err(_) => Err(Problem::OnlyHere),
    })
}

/// The pretend router of a test, which must never reach a real one.
fn pretend() -> Option<SocketAddr> {
    std::env::var("HEYA_TEST_ROUTER").ok()?.parse().ok()
}

/// Which router to ask.
struct Router {
    pmp: Option<SocketAddr>,
    gateway: Option<IpAddr>,
    upnp: SocketAddr,
}

impl Router {
    async fn here() -> Self {
        if let Some(at) = pretend() {
            return Self {
                pmp: Some(at),
                gateway: Some(at.ip()),
                upnp: at,
            };
        }
        let gateway = gateway().await;
        Self {
            pmp: gateway.map(|ip| SocketAddr::new(ip, pmp::PORT)),
            gateway,
            upnp: upnp::EVERYBODY,
        }
    }

    async fn open(&self, wish: &Wish) -> Result<Given, Problem> {
        let mut problem = Problem::NoRouter;
        if let Some(router) = self.pmp {
            match pmp::open(router, wish).await {
                Ok(given) => return Ok(given),
                Err(why) => problem = why,
            }
        }
        match upnp::find(self.upnp, wish.own, self.gateway).await {
            Some(control) => upnp::open(&control, wish).await,
            None => Err(problem),
        }
    }

    async fn close(&self, way: Way, wish: &Wish) -> bool {
        if way != Way::Upnp {
            return match self.pmp {
                Some(router) => pmp::close(router, way, wish).await,
                None => false,
            };
        }
        match upnp::find(self.upnp, wish.own, self.gateway).await {
            Some(control) => upnp::close(&control, wish).await,
            None => false,
        }
    }
}

/// The router that this computer sends everything to that is not at home.
async fn gateway() -> Option<IpAddr> {
    let said = |program: &'static str, words: &'static [&'static str]| async move {
        let run = tokio::process::Command::new(program)
            .args(words)
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(Duration::from_secs(3), run).await;
        let output = output.ok()?.ok()?.stdout;
        Some(String::from_utf8_lossy(&output).into_owned())
    };
    let ip = if cfg!(target_os = "linux") {
        linux_gateway(&tokio::fs::read_to_string("/proc/net/route").await.ok()?)
    } else if cfg!(windows) {
        windows_gateway(&said("route", &["print", "-4", "0.0.0.0"]).await?)
    } else {
        mac_gateway(&said("/sbin/route", &["-n", "get", "default"]).await?)
    }?;
    // A public one is the internet provider's, which opens no port for anybody.
    crate::addresses::private_ip(ip.into()).then_some(ip.into())
}

fn linux_gateway(table: &str) -> Option<Ipv4Addr> {
    table.lines().skip(1).find_map(|line| {
        let mut parts = line.split_whitespace().skip(1);
        let (to, by) = (parts.next()?, parts.next()?);
        let by = u32::from_str_radix(by, 16).ok().filter(|by| *by != 0)?;
        // The kernel writes the bytes as they lie in memory.
        (to == "00000000").then(|| Ipv4Addr::from(by.to_ne_bytes()))
    })
}

fn mac_gateway(answer: &str) -> Option<Ipv4Addr> {
    answer
        .lines()
        .find_map(|line| line.trim().strip_prefix("gateway:")?.trim().parse().ok())
}

fn windows_gateway(table: &str) -> Option<Ipv4Addr> {
    table.lines().find_map(|line| {
        let parts: Vec<_> = line.split_whitespace().collect();
        (parts.len() >= 5 && parts[..2] == ["0.0.0.0"; 2])
            .then(|| parts[2].parse().ok())
            .flatten()
    })
}

/// Bring the router to what the administrator chose.
async fn step(pool: &PgPool) -> Result<()> {
    let Some(now) = row(pool).await? else {
        return Ok(());
    };
    if !now.enabled && now.made_way.is_none() {
        return Ok(());
    }
    let mut turn = pool.begin().await?;
    let mine: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(LOCK)
        .fetch_one(&mut *turn)
        .await?;
    // Another server is at it. Read again, because it may have been until now.
    let Some(now) = (if mine { row(pool).await? } else { None }) else {
        return Ok(());
    };
    let own = own_address();
    let time = chrono::Utc::now();
    let rested = now
        .tried_at
        .is_none_or(|at| time - at >= chrono::Duration::from_std(AGAIN).unwrap_or_default());
    let wish = if !now.enabled
        || !missing(pool, now.inside_address.is_some())
            .await?
            .is_empty()
    {
        None
    } else if crate::outbound::offline() {
        Some(Err(Problem::Offline))
    } else {
        Some(wish(pool, &now, own).await?)
    };
    let made = now.made(own.unwrap_or(Ipv4Addr::UNSPECIFIED));
    let over = now.made_until.is_some_and(|until| until <= time);
    let same = match (&wish, &made) {
        // Where the server asks from is not part of what the router keeps.
        (Some(Ok(wish)), Some((_, made))) => {
            let own = wish.own;
            *wish == Wish { own, ..*made }
        }
        _ => false,
    };
    let half = chrono::Duration::from_std(LEASE / 2).unwrap_or_default();
    let due = now.made_until.is_none_or(|until| until - time <= half);
    if same && !over && (!due || !rested) {
        return Ok(());
    }
    // Nothing to ask for the time being.
    if !rested && (made.is_none() || !matches!(wish, Some(Ok(_)))) {
        return Ok(());
    }
    let router = Router::here().await;
    if let Some((way, made)) = &made
        && !same
    {
        let closed = over || router.close(*way, made).await;
        if closed || matches!(wish, Some(Ok(_))) {
            forget(pool).await?;
            tracing::info!(
                port = made.outside_port,
                "the router does not forward the port any more"
            );
        }
        if !closed {
            tried(pool, None).await?;
        }
    } else if over {
        forget(pool).await?;
    }
    let wish = match wish {
        None => return Ok(()),
        Some(Err(problem)) => return tried(pool, Some(problem)).await,
        Some(Ok(wish)) => wish,
    };
    match router.open(&wish).await {
        Ok(given) => keep(pool, &wish, &given).await,
        Err(problem) => {
            tracing::warn!(
                problem = problem.name(),
                "the router did not forward the port"
            );
            tried(pool, Some(problem)).await
        }
    }
}

async fn wish(
    pool: &PgPool,
    now: &Row,
    own: Option<Ipv4Addr>,
) -> Result<std::result::Result<Wish, Problem>> {
    let found = inside(pool).await?;
    let address = now.inside_address.as_ref().and_then(|ip| ip.parse().ok());
    let port = now.inside_port.and_then(|port| u16::try_from(port).ok());
    let (inside, inside_port) = match (address, port, found) {
        (Some(ip), Some(port), _) => (ip, port),
        (_, _, Err(problem)) => return Ok(Err(problem)),
        (ip, port, Ok(found)) => (ip.unwrap_or(found.0), port.unwrap_or(found.1)),
    };
    Ok(Ok(Wish {
        own: match own {
            _ if pretend().is_some() => inside,
            Some(own) => own,
            None => return Ok(Err(Problem::NoRouter)),
        },
        inside,
        inside_port,
        outside_port: u16::try_from(now.outside_port)?,
        nonce: now.nonce.as_slice().try_into()?,
    }))
}

async fn forget(pool: &PgPool) -> Result<()> {
    sqlx::query(
        "UPDATE router_port SET made_way=NULL,made_inside_address=NULL,made_inside_port=NULL,
             made_asked_port=NULL,made_outside_port=NULL,made_address=NULL,made_until=NULL",
    )
    .execute(pool)
    .await?;
    Ok(())
}

async fn tried(pool: &PgPool, problem: Option<Problem>) -> Result<()> {
    sqlx::query("UPDATE router_port SET tried_at=now(),problem=$1")
        .bind(problem.map(Problem::name))
        .execute(pool)
        .await?;
    Ok(())
}

async fn keep(pool: &PgPool, wish: &Wish, given: &Given) -> Result<()> {
    let outside = given.address.map(|ip| ip.to_canonical());
    let hidden = outside.is_some_and(|ip| !crate::addresses::public_ip(ip));
    let seconds = given.seconds.min(LEASE.as_secs() as u32);
    sqlx::query(
        "UPDATE router_port SET tried_at=NULL,problem=$1,made_way=$2,
             made_inside_address=$3::inet,made_inside_port=$4,made_asked_port=$5,
             made_outside_port=$6,made_address=$7::inet,
             made_until=now()+make_interval(secs=>$8)",
    )
    .bind(hidden.then(|| Problem::DoubleNat.name()))
    .bind(given.way.name())
    .bind(wish.inside.to_string())
    .bind(i32::from(wish.inside_port))
    .bind(i32::from(wish.outside_port))
    .bind(i32::from(given.port))
    .bind(outside.map(|ip| ip.to_string()))
    .bind(f64::from(seconds))
    .execute(pool)
    .await?;
    tracing::info!(
        way = given.way.name(),
        port = given.port,
        "the router forwards a port"
    );
    Ok(())
}

/// Keep the port open while it is wanted.
pub(crate) async fn follow(pool: PgPool, stop: CancellationToken) {
    loop {
        if let Err(error) = step(&pool).await {
            tracing::warn!(%error, "could not look after the port at the router");
        }
        tokio::select! {
            () = stop.cancelled() => return,
            () = NOW.notified() => {}
            () = tokio::time::sleep(LOOK) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_router_is_read_on_each_system() {
        let linux = "Iface Destination Gateway Flags\neth0 0001A8C0 00000000 0001\neth0 00000000 0101A8C0 0003\n";
        assert_eq!(linux_gateway(linux), Some(Ipv4Addr::new(192, 168, 1, 1)));
        let mac = "   route to: default\n    gateway: 192.168.1.1\n  interface: en0\n";
        assert_eq!(mac_gateway(mac), Some(Ipv4Addr::new(192, 168, 1, 1)));
        let windows = "  0.0.0.0          0.0.0.0      192.168.1.1    192.168.1.20     25\n";
        assert_eq!(
            windows_gateway(windows),
            Some(Ipv4Addr::new(192, 168, 1, 1))
        );
        assert_eq!(mac_gateway("route: not in table"), None);
    }

    #[test]
    fn every_problem_has_a_name() {
        for problem in Problem::ALL {
            assert_eq!(Problem::named(problem.name()), Some(problem));
        }
    }
}
