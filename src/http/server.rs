//! Where this server can be reached, and the proof that it is this one. A
//! client moves to another address only after the server there has signed the
//! client's random number together with that address.
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    path::Path,
    sync::{Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
};

use aide::axum::{
    ApiRouter,
    routing::{get_with, post_with},
};
use axum::{Json, extract::State, http::StatusCode};
use base64::{Engine, prelude::BASE64_STANDARD};
use ring::signature::{Ed25519KeyPair, KeyPair};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use zeroize::Zeroizing;

use super::{
    ApiError, Problem,
    client::{Session, protected},
    network::Asked,
    sign_in::Peer,
};
use crate::smb::secret;

type Result<T> = std::result::Result<T, ApiError>;

/// The layout of the text that is signed.
const VERSION: u8 = 1;
/// Proofs for one address in a minute.
const PROOFS: u32 = 30;
const MINUTE: Duration = Duration::from_secs(60);

static LISTEN: OnceLock<SocketAddr> = OnceLock::new();

/// Remember where the server listens.
pub(crate) fn listening(at: SocketAddr) {
    let _ = LISTEN.set(at);
}

/// Where the server listens, once it does.
pub(super) fn listens() -> Option<SocketAddr> {
    LISTEN.get().copied()
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/server/addresses",
            get_with(addresses, |op| {
                protected(op)
                    .id("serverAddresses")
                    .tag("Service")
                    .summary("List the addresses of this server")
                    .description("The best address for where the caller is comes first. Keep the list with `server_id` and `key`. Before you use another address of it, ask `POST /v1/server/proof` there and check the signature. Move by yourself only to an `https` address.")
                    .response::<200, Json<Addresses>>()
            }),
        )
        .api_route(
            "/v1/server/proof",
            post_with(proof, |op| {
                op.id("serverProof")
                    .tag("Service")
                    .summary("Prove that this server is the one a client knows")
                    .description("Send a new random `challenge` and the address that you call, as it stands in the list. The signature is Ed25519 over the lines `heya-server-proof-v1`, `server_id`, `challenge` and `url`, joined by one line feed each, without one at the end. `not_here` means that the address is not one of this server, or is for home and the request does not come from home. Do not follow a redirect. Needs no sign-in.")
                    .response::<200, Json<Proof>>()
                    .response::<400, Json<Problem>>()
                    .response::<403, Json<Problem>>()
                    .response::<429, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Place {
    /// Reached only from the home networks.
    Home,
    /// Reached from everywhere.
    Outside,
}

impl Place {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Outside => "outside",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Address {
    /// Scheme, host and port, such as `https://heya.example.com`.
    pub(super) url: String,
    pub(super) place: Place,
}

#[derive(Serialize, JsonSchema)]
struct Addresses {
    /// Stays the same for the data directory of the server.
    server_id: String,
    /// The Ed25519 public key as Base64.
    key: String,
    /// The version of the signed text.
    version: u8,
    addresses: Vec<Address>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Challenge {
    /// 32 random bytes as 64 lower-case hex digits.
    challenge: String,
    url: String,
}

#[derive(Serialize, JsonSchema)]
struct Proof {
    server_id: String,
    version: u8,
    /// The Ed25519 signature as Base64.
    signature: String,
}

/// An address as it is stored and signed: scheme, host and port, and the port
/// only when it is not the usual one.
pub(super) fn plain(text: &str) -> Option<String> {
    let url = reqwest::Url::parse(text.trim()).ok()?;
    let bare = matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none();
    let url = url.origin().ascii_serialization();
    (bare && url.len() <= 300).then_some(url)
}

/// In a container the server sees addresses that nobody else can reach.
pub(super) fn contained() -> bool {
    std::env::var_os("KUBERNETES_SERVICE_HOST").is_some()
        || ["/.dockerenv", "/run/.containerenv"]
            .iter()
            .any(|mark| Path::new(mark).exists())
}

/// The addresses that the server finds itself. They are all for home.
pub(super) fn found() -> Vec<Address> {
    let Some(listen) = LISTEN.get().filter(|_| !contained()) else {
        return Vec::new();
    };
    let cards = sysinfo::Networks::new_with_refreshed_list();
    let cards = cards.iter().flatten().flat_map(|(name, card)| {
        let ips = card.ip_networks().iter();
        ips.map(|net| (name.to_str().unwrap_or_default(), net.addr))
    });
    found_at(*listen, cards)
}

fn found_at<'a>(
    listen: SocketAddr,
    cards: impl Iterator<Item = (&'a str, IpAddr)>,
) -> Vec<Address> {
    // Networks between virtual machines and containers of this computer.
    const INSIDE: [&str; 9] = [
        "docker", "br-", "veth", "virbr", "cni", "cilium", "flannel", "vmnet", "bridge",
    ];
    let ip = listen.ip().to_canonical();
    let mut ips: Vec<IpAddr> = if ip.is_unspecified() {
        cards
            .filter(|(name, _)| !INSIDE.iter().any(|inside| name.starts_with(inside)))
            .map(|(_, ip)| ip.to_canonical())
            // An IPv6 address of a computer changes by itself.
            .filter(IpAddr::is_ipv4)
            .collect()
    } else {
        vec![ip]
    };
    ips.retain(|ip| match ip {
        IpAddr::V4(ip) => !ip.is_loopback() && !ip.is_link_local(),
        IpAddr::V6(ip) => !ip.is_loopback() && !ip.is_unicast_link_local(),
    });
    ips.sort_unstable();
    ips.dedup();
    ips.into_iter()
        .filter_map(|ip| plain(&format!("http://{}", SocketAddr::new(ip, listen.port()))))
        .map(|url| Address {
            url,
            place: Place::Home,
        })
        .collect()
}

/// The addresses that an administrator added.
pub(super) async fn own(conn: &mut sqlx::PgConnection) -> sqlx::Result<Vec<Address>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT url,place FROM server_addresses ORDER BY url")
            .fetch_all(conn)
            .await?;
    let address = |(url, place): (String, String)| Address {
        url,
        place: if place == "home" {
            Place::Home
        } else {
            Place::Outside
        },
    };
    Ok(rows.into_iter().map(address).collect())
}

/// The best address first: one for where the caller is, then one that an
/// administrator added, then one with TLS.
fn ranked(own: Vec<Address>, found: Vec<Address>, home: bool) -> Vec<Address> {
    let mut all: Vec<(bool, Address)> = own.into_iter().map(|a| (false, a)).collect();
    for address in found {
        if !all.iter().any(|(_, known)| known.url == address.url) {
            all.push((true, address));
        }
    }
    all.sort_by_key(|(found, address)| {
        let elsewhere = (address.place == Place::Home) != home;
        (elsewhere, *found, !address.url.starts_with("https:"))
    });
    all.into_iter().map(|(_, address)| address).collect()
}

fn server_id() -> anyhow::Result<String> {
    Ok(hex::encode(&secret::mac("heya.server.id", &[])?[..16]))
}

fn key() -> anyhow::Result<Ed25519KeyPair> {
    let seed = Zeroizing::new(secret::mac("heya.server.proof", &[])?);
    Ed25519KeyPair::from_seed_unchecked(&*seed).map_err(|_| anyhow::anyhow!("make the server key"))
}

fn signed(server_id: &str, challenge: &str, url: &str) -> String {
    format!("heya-server-proof-v{VERSION}\n{server_id}\n{challenge}\n{url}")
}

async fn addresses(
    _: Session,
    State(pool): State<PgPool>,
    Asked(caller): Asked,
) -> Result<Json<Addresses>> {
    let own = own(&mut *pool.acquire().await?).await?;
    let key = key().map_err(ApiError::unavailable)?;
    Ok(Json(Addresses {
        server_id: server_id().map_err(ApiError::unavailable)?,
        key: BASE64_STANDARD.encode(key.public_key()),
        version: VERSION,
        addresses: ranked(own, found(), caller.home),
    }))
}

async fn proof(
    State(pool): State<PgPool>,
    peer: Peer,
    Asked(caller): Asked,
    Json(input): Json<Challenge>,
) -> Result<Json<Proof>> {
    if !allowed(peer.key(), Instant::now()) {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_requests",
        ));
    }
    let digits = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    if input.challenge.len() != 64 || !input.challenge.bytes().all(digits) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_input"));
    }
    let own = own(&mut *pool.acquire().await?).await?;
    // Another server that passes the question on must not get an answer for an
    // address that only somebody at home can use.
    let here = own.iter().chain(&found()).any(|address| {
        address.url == input.url && (address.place == Place::Outside || caller.home)
    });
    if !here {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "not_here"));
    }
    let server_id = server_id().map_err(ApiError::unavailable)?;
    let text = signed(&server_id, &input.challenge, &input.url);
    let key = key().map_err(ApiError::unavailable)?;
    Ok(Json(Proof {
        signature: BASE64_STANDARD.encode(key.sign(text.as_bytes())),
        server_id,
        version: VERSION,
    }))
}

/// Whether this caller may ask once more in this minute.
fn allowed(caller: String, now: Instant) -> bool {
    static ASKED: Mutex<Option<HashMap<String, (Instant, u32)>>> = Mutex::new(None);
    let mut asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
    let asked = asked.get_or_insert_default();
    if asked.len() >= 4096 {
        asked.retain(|_, (since, _)| now.duration_since(*since) < MINUTE);
        if asked.len() >= 4096 {
            return false;
        }
    }
    let (since, count) = asked.entry(caller).or_insert((now, 0));
    if now.duration_since(*since) >= MINUTE {
        (*since, *count) = (now, 0);
    }
    *count += 1;
    *count <= PROOFS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(list: &[Address]) -> Vec<&str> {
        list.iter().map(|a| a.url.as_str()).collect()
    }

    #[test]
    fn an_address_has_one_form() {
        for (text, url) in [
            ("https://Heya.Example.com/", "https://heya.example.com"),
            ("https://heya.example.com:443", "https://heya.example.com"),
            (" http://192.168.1.5:3070 ", "http://192.168.1.5:3070"),
            ("http://[fd00::1]:3070", "http://[fd00::1]:3070"),
        ] {
            assert_eq!(plain(text).as_deref(), Some(url));
        }
        for text in [
            "heya.example.com",
            "ftp://heya.example.com",
            "https://me@heya.example.com",
            "https://heya.example.com/heya",
            "https://heya.example.com?a",
            "https://heya.example.com#a",
        ] {
            assert_eq!(plain(text), None, "{text}");
        }
    }

    #[test]
    fn only_addresses_that_others_reach_are_found() {
        let cards = || {
            [
                ("lo0", "127.0.0.1"),
                ("en0", "192.168.1.5"),
                ("en0", "fd00::5"),
                ("en1", "169.254.3.4"),
                ("docker0", "172.17.0.1"),
                ("tailscale0", "100.100.1.2"),
            ]
            .map(|(name, ip)| (name, ip.parse().unwrap()))
            .into_iter()
        };
        let at = |listen: &str| found_at(listen.parse().unwrap(), cards());
        let all = ["http://100.100.1.2:3070", "http://192.168.1.5:3070"];
        assert_eq!(urls(&at("0.0.0.0:3070")), all);
        assert_eq!(urls(&at("[::]:3070")), all);
        assert_eq!(urls(&at("192.168.1.5:3070")), ["http://192.168.1.5:3070"]);
        assert!(at("127.0.0.1:3070").is_empty());
    }

    #[test]
    fn the_best_address_comes_first() {
        let address = |url: &str, place| Address {
            url: url.into(),
            place,
        };
        let own = || {
            vec![
                address("http://heya.lan:3070", Place::Home),
                address("https://home.example.com", Place::Home),
                address("https://heya.example.com", Place::Outside),
            ]
        };
        let found = || {
            vec![
                address("http://192.168.1.5:3070", Place::Home),
                address("http://heya.lan:3070", Place::Home),
            ]
        };
        assert_eq!(
            urls(&ranked(own(), found(), true)),
            [
                "https://home.example.com",
                "http://heya.lan:3070",
                "http://192.168.1.5:3070",
                "https://heya.example.com",
            ]
        );
        let outside = ranked(own(), found(), false);
        assert_eq!(outside[0].url, "https://heya.example.com");
        assert_eq!(outside.len(), 4);
    }

    #[test]
    fn a_caller_gets_so_many_proofs_in_a_minute() {
        let now = Instant::now();
        for _ in 0..PROOFS {
            assert!(allowed("a".into(), now));
        }
        assert!(!allowed("a".into(), now));
        assert!(allowed("b".into(), now));
        assert!(allowed("a".into(), now + MINUTE));
    }
}
