//! Plex: plex.tv for the sign-in, a server at home for playlists. This file is
//! the only place where a Plex token leaves the server.
//!
//! The token of the plex.tv account lives in memory during a sign-in only. The
//! token of one server is kept, sealed, and goes to that server alone, as a
//! header, after the server has given its machine ID.
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use chrono::{DateTime, Utc};
use futures_util::{StreamExt, stream};
use reqwest::{
    Client, Method, RequestBuilder, Response, Url,
    header::{ACCEPT, HeaderValue, RETRY_AFTER},
};
use serde_json::Value;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::Stop;
use crate::addresses::private_ip;

/// The longest playlist that is read.
pub(crate) const MAX_ENTRIES: usize = 10_000;
const PAGE: usize = 200;
/// Titles added with one request.
const ADD_AT_ONCE: usize = 50;
/// Playlists of one account.
const MAX_LISTS: usize = 2_000;
const MAX_BODY: usize = 16 << 20;
/// How long one answer may take.
const TIMEOUT: Duration = Duration::from_secs(30);
const PRODUCT: &str = "Heya";

const PLEX_TV: &str = "https://plex.tv";
const SIGN_IN_PAGE: &str = "https://app.plex.tv/auth";

/// plex.tv, or an imitation of it on this computer for the tests.
static ACCOUNT_SERVICE: LazyLock<String> = LazyLock::new(|| {
    std::env::var("HEYA_PLEX_TV_URL")
        .ok()
        .filter(|value| loopback(value))
        .map_or_else(
            || PLEX_TV.to_owned(),
            |value| value.trim_end_matches('/').to_owned(),
        )
});

/// Whether the account service is the tests' imitation.
pub(crate) fn imitated() -> bool {
    *ACCOUNT_SERVICE != PLEX_TV
}

fn loopback(address: &str) -> bool {
    Url::parse(address).is_ok_and(|url| {
        url.username().is_empty()
            && url.password().is_none()
            && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
    })
}

fn configured(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    builder
        .timeout(TIMEOUT)
        .connect_timeout(Duration::from_secs(10))
        .user_agent("heya")
        .referer(false)
        .redirect(reqwest::redirect::Policy::none())
}

static ONLINE: LazyLock<Option<Client>> =
    LazyLock::new(|| configured(crate::outbound::builder()).build().ok());
/// A server at home is asked directly, never through a proxy.
static HOME: LazyLock<Option<Client>> =
    LazyLock::new(|| configured(crate::outbound::direct()).build().ok());

/// One request at a time for each server.
static TURNS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);

/// A token. Never serialized, logged or shown by `Debug`, and wiped on drop.
pub(crate) struct Secret(Zeroizing<String>);

impl Secret {
    pub(crate) fn new(value: &str) -> Option<Self> {
        (!value.is_empty() && value.len() <= 4096 && value.bytes().all(|b| b.is_ascii_graphic()))
            .then(|| Self(Zeroizing::new(value.to_owned())))
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    pub(crate) fn copy(&self) -> Self {
        Self(self.0.clone())
    }

    fn header(&self) -> Result<HeaderValue, Stop> {
        let mut header =
            HeaderValue::from_bytes(self.0.as_bytes()).map_err(|_| Stop("token_refused"))?;
        header.set_sensitive(true);
        Ok(header)
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(redacted)")
    }
}

/// An address that an administrator may enter: http or https, a host and a
/// port, nothing else.
pub(crate) fn address(text: &str) -> Option<String> {
    let url = Url::parse(text.trim()).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.path() == "/"
        && url.as_str().len() <= 2048)
        .then(|| url.as_str().trim_end_matches('/').to_owned())
}

/// The status, or how long the service asks to wait.
async fn send(call: RequestBuilder, unreachable: &'static str) -> Result<Response, Stop> {
    for _ in 0..4 {
        let again = call.try_clone().ok_or(Stop("service_unavailable"))?;
        // The error names the address, so it is dropped.
        let response = again.send().await.map_err(|_| Stop(unreachable))?;
        match response.status().as_u16() {
            200 | 201 | 204 => return Ok(response),
            401 | 498 => return Err(Stop("token_refused")),
            403 => return Err(Stop("no_access")),
            404 => return Err(Stop("remote_missing")),
            429 | 503 => {
                let pause = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(5);
                tokio::time::sleep(Duration::from_secs(pause).min(Duration::from_secs(30))).await;
            }
            _ => return Err(Stop("service_unavailable")),
        }
    }
    Err(Stop("service_unavailable"))
}

async fn json(mut response: Response) -> Result<Value, Stop> {
    let mut body = Zeroizing::new(Vec::new());
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| Stop("service_unavailable"))?
    {
        if body.len() + chunk.len() > MAX_BODY {
            return Err(Stop("unreadable"));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| Stop("unreadable"))
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.len() <= 32 && text.bytes().all(|b| b.is_ascii_digit())
}

/// A number or a text that names something.
fn id(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() && text.len() <= 160 => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn text(value: &Value) -> String {
    value
        .as_str()
        .unwrap_or_default()
        .trim()
        .chars()
        .take(500)
        .collect()
}

// The account service.

fn account_call(
    method: Method,
    path: &str,
    client_id: &str,
    token: Option<&Secret>,
) -> Result<RequestBuilder, Stop> {
    let client = ONLINE.as_ref().ok_or(Stop("service_unavailable"))?;
    let mut call = client
        .request(method, format!("{}{path}", *ACCOUNT_SERVICE))
        .header(ACCEPT, "application/json")
        .header("X-Plex-Product", PRODUCT)
        .header("X-Plex-Client-Identifier", client_id);
    if let Some(token) = token {
        call = call.header("X-Plex-Token", token.header()?);
    }
    Ok(call)
}

pub(crate) struct Pin {
    pub(crate) id: String,
    pub(crate) code: String,
    /// The page where the person allows Heya.
    pub(crate) url: String,
}

pub(crate) async fn pin(client_id: &str) -> Result<Pin, Stop> {
    let call = account_call(Method::POST, "/api/v2/pins?strong=true", client_id, None)?;
    let answer = json(send(call, "service_unavailable").await?).await?;
    let id = id(&answer["id"])
        .filter(|id| id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .ok_or(Stop("service_unavailable"))?;
    let code = answer["code"]
        .as_str()
        .filter(|code| !code.is_empty() && code.len() <= 128)
        .filter(|code| code.bytes().all(|b| b.is_ascii_alphanumeric()))
        .ok_or(Stop("service_unavailable"))?
        .to_owned();
    // The page reads its parameters after the `#`.
    let url = format!(
        "{SIGN_IN_PAGE}#?clientID={client_id}&code={code}&context%5Bdevice%5D%5Bproduct%5D={PRODUCT}"
    );
    Ok(Pin { id, code, url })
}

/// The account token, once the person has allowed Heya.
pub(crate) async fn pin_token(client_id: &str, pin: &str) -> Result<Option<Secret>, Stop> {
    let call = account_call(Method::GET, &format!("/api/v2/pins/{pin}"), client_id, None)?;
    let mut answer = json(send(call, "service_unavailable").await?).await?;
    let token = match answer["authToken"].take() {
        Value::String(token) => {
            let token = Zeroizing::new(token);
            Secret::new(&token)
        }
        _ => None,
    };
    Ok(token)
}

pub(crate) struct User {
    pub(crate) id: String,
    pub(crate) name: String,
}

pub(crate) async fn user(client_id: &str, token: &Secret) -> Result<User, Stop> {
    let call = account_call(Method::GET, "/api/v2/user", client_id, Some(token))?;
    let answer = json(send(call, "service_unavailable").await?).await?;
    Ok(User {
        id: id(&answer["id"]).ok_or(Stop("service_unavailable"))?,
        name: Some(text(&answer["username"]))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| text(&answer["title"])),
    })
}

/// One address of a server, as plex.tv names it.
struct Way {
    uri: String,
    address: String,
    port: u16,
    local: bool,
    relay: bool,
}

/// A server that this account can reach, with its token for that account.
pub(crate) struct Offered {
    pub(crate) machine_id: String,
    pub(crate) name: String,
    /// Who shares it. `None` for an own server.
    pub(crate) owner: Option<String>,
    pub(crate) owned: bool,
    pub(crate) home: bool,
    /// plex.tv sees the server behind the address that Heya comes from.
    pub(crate) local: bool,
    pub(crate) online: bool,
    ways: Vec<Way>,
    pub(crate) token: Secret,
}

impl Offered {
    /// Its addresses, the best first: HTTPS at home, plain HTTP at home for a
    /// network that does not resolve those names, HTTPS from outside, a relay.
    pub(crate) fn addresses(&self) -> Vec<String> {
        let home = |way: &&Way| way.local && !way.relay;
        let https = |way: &Way| way.uri.starts_with("https://");
        let plain = |way: &Way| {
            let ip: IpAddr = way.address.parse().ok()?;
            private_ip(ip).then(|| format!("http://{}", SocketAddr::new(ip, way.port)))
        };
        let mut all: Vec<String> = Vec::new();
        for url in (self.ways.iter().filter(home))
            .filter(|way| https(way))
            .map(|way| way.uri.clone())
            .chain(self.ways.iter().filter(home).filter_map(plain))
            .chain(
                (self.ways.iter())
                    .filter(|way| !way.local && !way.relay && https(way))
                    .map(|way| way.uri.clone()),
            )
            .chain(
                (self.ways.iter())
                    .filter(|way| way.relay && https(way))
                    .map(|way| way.uri.clone()),
            )
            .filter_map(|url| address(&url))
        {
            if !all.contains(&url) && all.len() < MAX_ADDRESSES {
                all.push(url);
            }
        }
        all
    }
}

/// The servers of this account.
pub(crate) async fn resources(client_id: &str, token: &Secret) -> Result<Vec<Offered>, Stop> {
    let call = account_call(
        Method::GET,
        "/api/v2/resources?includeHttps=1&includeRelay=1&includeIPv6=1",
        client_id,
        Some(token),
    )?;
    let mut answer = json(send(call, "service_unavailable").await?).await?;
    let mut all: Vec<Offered> = Vec::new();
    for resource in answer.as_array_mut().ok_or(Stop("service_unavailable"))? {
        let token = match resource["accessToken"].take() {
            Value::String(value) => Secret::new(&Zeroizing::new(value)),
            _ => None,
        };
        let serves = resource["provides"]
            .as_str()
            .is_some_and(|provides| provides.split(',').any(|kind| kind == "server"));
        let machine_id = resource["clientIdentifier"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 160);
        let (Some(token), Some(machine_id), true) = (token, machine_id, serves) else {
            continue;
        };
        let owned = resource["owned"].as_bool().unwrap_or(false);
        let ways = resource["connections"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|way| {
                Some(Way {
                    uri: way["uri"].as_str()?.to_owned(),
                    address: way["address"].as_str()?.to_owned(),
                    port: way["port"].as_u64()?.try_into().ok()?,
                    local: way["local"].as_bool().unwrap_or(false),
                    relay: way["relay"].as_bool().unwrap_or(false),
                })
            })
            .collect();
        let offered = Offered {
            machine_id: machine_id.to_owned(),
            name: Some(text(&resource["name"]))
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "Plex".to_owned()),
            owner: (!owned)
                .then(|| text(&resource["sourceTitle"]))
                .filter(|owner| !owner.is_empty()),
            owned,
            home: resource["home"].as_bool().unwrap_or(false),
            local: resource["publicAddressMatches"].as_bool().unwrap_or(false),
            online: resource["presence"].as_bool().unwrap_or(false),
            ways,
            token,
        };
        // A machine is listed once, and the account's own entry wins: a shared
        // one never gives the address of an own server.
        match all.iter_mut().find(|o| o.machine_id == offered.machine_id) {
            Some(listed) if offered.owned && !listed.owned => *listed = offered,
            Some(_) => {}
            None => all.push(offered),
        }
    }
    Ok(all)
}

// An address that plex.tv names.

/// Addresses that are tried for one server.
const MAX_ADDRESSES: usize = 12;
const PROBE: Duration = Duration::from_secs(5);
const ALL_PROBES: Duration = Duration::from_secs(20);

/// Never asked: this computer, link-local (where clouds keep their metadata) and
/// what is no single machine. The tests' imitation is on this computer.
fn refused(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    let special = match ip {
        IpAddr::V4(ip) => {
            ip.is_link_local() || ip.is_broadcast() || ip.octets() == [100, 100, 100, 200]
        }
        IpAddr::V6(ip) => {
            ip.is_unicast_link_local() || ip.segments() == [0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254]
        }
    };
    special || ip.is_unspecified() || ip.is_multicast() || (ip.is_loopback() && !imitated())
}

/// Whether the machine `machine_id` answers at `url`. No token is sent.
async fn probe(url: &str, machine_id: &str) -> Result<(), Stop> {
    let unreachable = || Stop("server_unreachable");
    let parsed = Url::parse(url).map_err(|_| unreachable())?;
    let host = parsed
        .host_str()
        .ok_or_else(unreachable)?
        .trim_matches(['[', ']']);
    let port = parsed.port_or_known_default().ok_or_else(unreachable)?;
    let ask = async {
        if crate::outbound::blocked(host) {
            return Err(unreachable());
        }
        let found: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
            .await
            .map_err(|_| unreachable())?
            .collect();
        if found.is_empty()
            || found.iter().any(|address| refused(address.ip()))
            || (parsed.scheme() == "http" && !found.iter().all(|address| private_ip(address.ip())))
        {
            return Err(unreachable());
        }
        let client = configured(crate::outbound::direct())
            .resolve_to_addrs(host, &found)
            .build()
            .map_err(|_| unreachable())?;
        match ask_identity(&client, url).await {
            Ok(found) if found == machine_id => Ok(()),
            Ok(_) => Err(Stop("wrong_machine")),
            Err(_) => Err(unreachable()),
        }
    };
    tokio::time::timeout(PROBE, ask)
        .await
        .map_err(|_| unreachable())?
}

/// The first address in this order where the machine answers. A few are asked
/// at once.
pub(crate) async fn find(urls: Vec<String>, machine_id: &str) -> Result<String, Stop> {
    let first = async {
        let mut answers = stream::iter(urls)
            .map(|url| async move { probe(&url, machine_id).await.map(|()| url) })
            .buffered(3);
        let mut why = Stop("server_unreachable");
        while let Some(answer) = answers.next().await {
            match answer {
                Ok(url) => return Ok(url),
                Err(stop) if stop.0 == "wrong_machine" => why = stop,
                Err(_) => {}
            }
        }
        Err(why)
    };
    tokio::time::timeout(ALL_PROBES, first)
        .await
        .map_err(|_| Stop("server_unreachable"))?
}

// A server at home.

/// The client for a server at `url`. Plain HTTP carries the token readably, so
/// it is for addresses at home only, and the client goes to the addresses that
/// were checked. HTTPS may go anywhere.
async fn reach(url: &str) -> Result<Client, Stop> {
    let unreachable = || Stop("server_unreachable");
    let parsed = Url::parse(url).map_err(|_| unreachable())?;
    if parsed.scheme() == "https" {
        return HOME.clone().ok_or_else(unreachable);
    }
    let host = parsed
        .host_str()
        .ok_or_else(unreachable)?
        .trim_matches(['[', ']']);
    let port = parsed.port_or_known_default().ok_or_else(unreachable)?;
    if crate::outbound::blocked(host) {
        return Err(unreachable());
    }
    let found: Vec<SocketAddr> = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::net::lookup_host((host, port)),
    )
    .await
    .map_err(|_| unreachable())?
    .map_err(|_| unreachable())?
    .collect();
    if found.is_empty() {
        return Err(unreachable());
    }
    if !found.iter().all(|address| private_ip(address.ip())) {
        return Err(Stop("needs_https"));
    }
    configured(crate::outbound::direct())
        .resolve_to_addrs(host, &found)
        .build()
        .map_err(|_| unreachable())
}

/// The machine ID that the server at `url` gives. No token is sent.
pub(crate) async fn identity(url: &str) -> Result<String, Stop> {
    ask_identity(&reach(url).await?, url).await
}

async fn ask_identity(client: &Client, url: &str) -> Result<String, Stop> {
    let call = client
        .get(format!("{url}/identity"))
        .header(ACCEPT, "application/json");
    // A server that is starting or busy does not answer either.
    let not_plex = |stop: Stop| match stop.0 {
        "server_unreachable" | "service_unavailable" => Stop("server_unreachable"),
        _ => Stop("not_plex"),
    };
    let answer = json(send(call, "server_unreachable").await.map_err(not_plex)?)
        .await
        .map_err(not_plex)?;
    answer["MediaContainer"]["machineIdentifier"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 160)
        .map(str::to_owned)
        .ok_or(Stop("not_plex"))
}

/// A server that has just given the expected machine ID.
pub(crate) struct Server {
    client: Client,
    url: String,
    machine_id: String,
    client_id: String,
    token: Secret,
    turn: Arc<tokio::sync::Mutex<()>>,
}

pub(crate) struct Playlist {
    pub(crate) id: String,
    pub(crate) name: String,
    /// `audio` or `video`.
    pub(crate) kind: &'static str,
    pub(crate) smart: bool,
    /// Plex also counts entries whose file is gone.
    pub(crate) count: usize,
    /// The account may not change it.
    pub(crate) read_only: bool,
    pub(crate) changed_at: Option<DateTime<Utc>>,
}

/// Named, so that serde does not take it as borrowed.
pub(crate) type Kind = &'static str;

/// A stored kind, as one that an entry can have.
fn kind<'de, D: serde::Deserializer<'de>>(from: D) -> Result<&'static str, D::Error> {
    let kind = <String as serde::Deserialize>::deserialize(from)?;
    Ok(["track", "movie", "episode"]
        .into_iter()
        .find(|known| *known == kind)
        .unwrap_or_default())
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Entry {
    /// The title there.
    pub(crate) item: String,
    /// The place in the list there. A smart list has none.
    pub(crate) entry: Option<String>,
    /// `track`, `movie` or `episode`.
    #[serde(deserialize_with = "kind")]
    pub(crate) kind: Kind,
    pub(crate) title: String,
    /// The artist of a song, the show of an episode.
    pub(crate) artist: String,
    /// The album of a song, the season of an episode.
    pub(crate) album: String,
    pub(crate) season_number: Option<i32>,
    pub(crate) episode_number: Option<i32>,
    pub(crate) duration_ms: Option<i64>,
    pub(crate) path: Option<String>,
    pub(crate) size_bytes: Option<i64>,
    pub(crate) mbid: Option<Uuid>,
    pub(crate) imdb: Option<String>,
    pub(crate) tmdb: Option<String>,
    pub(crate) tvdb: Option<String>,
}

/// A title with what the user of the token watched of it.
pub(crate) struct Watched {
    pub(crate) entry: Entry,
    pub(crate) view_count: i32,
    pub(crate) offset_ms: i64,
    pub(crate) viewed_at: Option<DateTime<Utc>>,
}

fn time(value: &Value) -> Option<DateTime<Utc>> {
    value
        .as_i64()
        .filter(|&at| at > 0)
        .and_then(|at| DateTime::from_timestamp(at, 0))
}

fn playlist(value: &Value) -> Option<Playlist> {
    let kind = match value["playlistType"].as_str()? {
        "audio" => "audio",
        "video" => "video",
        _ => return None,
    };
    Some(Playlist {
        id: id(&value["ratingKey"]).filter(|id| id.bytes().all(|b| b.is_ascii_digit()))?,
        name: text(&value["title"]),
        kind,
        smart: value["smart"] == Value::Bool(true) || value["smart"] == 1 || value["smart"] == "1",
        count: value["leafCount"].as_u64().unwrap_or(0) as usize,
        read_only: value["readOnly"] == Value::Bool(true)
            || value["readOnly"] == 1
            || value["readOnly"] == "1",
        changed_at: value["updatedAt"]
            .as_i64()
            .and_then(|seconds| DateTime::from_timestamp(seconds, 0)),
    })
}

fn entry(value: &Value) -> Result<Entry, Stop> {
    let kind = match value["type"].as_str() {
        Some("track") => "track",
        Some("episode") => "episode",
        // Clips and home videos are matched as films are.
        Some("movie" | "clip") => "movie",
        _ => return Err(Stop("unreadable")),
    };
    let number = |key: &str| value[key].as_i64().and_then(|n| i32::try_from(n).ok());
    let part = &value["Media"][0]["Part"][0];
    let mut entry = Entry {
        item: id(&value["ratingKey"]).ok_or(Stop("unreadable"))?,
        entry: id(&value["playlistItemID"]),
        kind,
        title: text(&value["title"]),
        duration_ms: value["duration"].as_i64().filter(|&ms| ms >= 0),
        path: part["file"]
            .as_str()
            .filter(|path| !path.is_empty() && path.len() <= 4096 && !path.contains('\0'))
            .map(str::to_owned),
        size_bytes: part["size"].as_i64().filter(|&size| size >= 0),
        ..Entry::default()
    };
    match kind {
        "track" => {
            entry.artist = Some(text(&value["originalTitle"]))
                .filter(|artist| !artist.is_empty())
                .unwrap_or_else(|| text(&value["grandparentTitle"]));
            entry.album = text(&value["parentTitle"]);
        }
        "episode" => {
            entry.artist = text(&value["grandparentTitle"]);
            entry.album = text(&value["parentTitle"]);
            entry.season_number = number("parentIndex");
            entry.episode_number = number("index");
        }
        _ => {}
    }
    for guid in value["Guid"].as_array().into_iter().flatten() {
        let Some((scheme, rest)) = guid["id"].as_str().and_then(|id| id.split_once("://")) else {
            continue;
        };
        let rest = rest.trim_matches('/');
        if rest.is_empty() || rest.len() > 80 {
            continue;
        }
        match scheme {
            "mbid" => entry.mbid = rest.parse().ok(),
            "imdb" => entry.imdb = Some(rest.to_owned()),
            "tmdb" => entry.tmdb = Some(rest.to_owned()),
            "tvdb" => entry.tvdb = Some(rest.to_owned()),
            _ => {}
        }
    }
    Ok(entry)
}

impl Server {
    /// Check that `url` still is the machine that was added, then hold its token.
    pub(crate) async fn open(
        url: &str,
        machine_id: &str,
        client_id: &str,
        token: Secret,
    ) -> Result<Self, Stop> {
        let client = reach(url).await?;
        if ask_identity(&client, url).await? != machine_id {
            return Err(Stop("not_this_server"));
        }
        let turn = TURNS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(url.to_owned())
            .or_default()
            .clone();
        Ok(Self {
            client,
            url: url.to_owned(),
            machine_id: machine_id.to_owned(),
            client_id: client_id.to_owned(),
            token,
            turn,
        })
    }

    fn call(&self, method: Method, path: &str) -> Result<RequestBuilder, Stop> {
        Ok(self
            .client
            .request(method, format!("{}{path}", self.url))
            .header(ACCEPT, "application/json")
            .header("X-Plex-Product", PRODUCT)
            .header("X-Plex-Client-Identifier", &self.client_id)
            .header("X-Plex-Token", self.token.header()?))
    }

    /// `path` is built here from digits alone.
    async fn get(&self, path: &str) -> Result<Value, Stop> {
        self.container(self.call(Method::GET, path)?).await
    }

    async fn container(&self, call: RequestBuilder) -> Result<Value, Stop> {
        let _turn = self.turn.lock().await;
        let mut answer = json(send(call, "server_unreachable").await?).await?;
        match answer["MediaContainer"].take() {
            Value::Object(container) => Ok(Value::Object(container)),
            _ => Err(Stop("unreadable")),
        }
    }

    /// A change. The answer is not read.
    async fn change(&self, method: Method, path: &str) -> Result<(), Stop> {
        let call = self.call(method, path)?;
        let _turn = self.turn.lock().await;
        send(call, "server_unreachable").await.map(drop)
    }

    // Writing. Only a confirmed plan calls these.

    /// Put titles at the end of an ordinary playlist, in this order.
    pub(crate) async fn add(&self, list: &str, items: &[String]) -> Result<(), Stop> {
        let machine = &self.machine_id;
        if !digits(list)
            || !items.iter().all(|item| digits(item))
            || !machine
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(Stop("unreadable"));
        }
        for batch in items.chunks(ADD_AT_ONCE) {
            let keys = batch.join(",");
            let uri =
                format!("server://{machine}/com.plexapp.plugins.library/library/metadata/{keys}");
            let call = self
                .call(Method::PUT, &format!("/playlists/{list}/items"))?
                .query(&[("uri", uri.as_str())]);
            let _turn = self.turn.lock().await;
            send(call, "server_unreachable").await?;
        }
        Ok(())
    }

    pub(crate) async fn remove(&self, list: &str, entry: &str) -> Result<(), Stop> {
        if !digits(list) || !digits(entry) {
            return Err(Stop("unreadable"));
        }
        self.change(Method::DELETE, &format!("/playlists/{list}/items/{entry}"))
            .await
    }

    /// Put an entry after another one, or first.
    pub(crate) async fn move_entry(
        &self,
        list: &str,
        entry: &str,
        after: Option<&str>,
    ) -> Result<(), Stop> {
        if !digits(list) || !digits(entry) || !after.is_none_or(digits) {
            return Err(Stop("unreadable"));
        }
        let after = after.map_or_else(String::new, |after| format!("?after={after}"));
        self.change(
            Method::PUT,
            &format!("/playlists/{list}/items/{entry}/move{after}"),
        )
        .await
    }

    /// The sections that hold films, shows or music, with the kind of their
    /// titles.
    pub(crate) async fn sections(&self) -> Result<Vec<(String, &'static str)>, Stop> {
        let sections = self.get("/library/sections").await?;
        Ok(sections["Directory"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|directory| {
                let kind = match directory["type"].as_str()? {
                    "movie" => "movie",
                    "show" => "episode",
                    "artist" => "track",
                    _ => return None,
                };
                Some((id(&directory["key"]).filter(|key| digits(key))?, kind))
            })
            .collect())
    }

    /// One page of the titles of a section that have a `viewCount` or a
    /// `viewOffset`, and how many there are.
    pub(crate) async fn watched(
        &self,
        section: &str,
        kind: &str,
        filter: &str,
        offset: usize,
    ) -> Result<(usize, Vec<Watched>), Stop> {
        let number = match kind {
            "track" => "10",
            "episode" => "4",
            _ => "1",
        };
        // Plex writes "greater than" as `>>=`.
        let mut page = self
            .get(&format!(
                "/library/sections/{section}/all?type={number}&{filter}%3E%3E=0&includeGuids=1\
                 &X-Plex-Container-Start={offset}&X-Plex-Container-Size={PAGE}"
            ))
            .await?;
        let rows = match page["Metadata"].take() {
            Value::Array(rows) => rows,
            Value::Null => Vec::new(),
            _ => return Err(Stop("unreadable")),
        };
        let total = page["totalSize"]
            .as_u64()
            .map(|n| n as usize)
            .ok_or(Stop("incomplete"))?;
        let mut titles = Vec::with_capacity(rows.len());
        for row in &rows {
            let title = Watched {
                entry: entry(row)?,
                view_count: row["viewCount"]
                    .as_i64()
                    .map_or(0, |n| n.clamp(0, i64::from(i32::MAX)) as i32),
                offset_ms: row["viewOffset"].as_i64().unwrap_or(0).max(0),
                viewed_at: time(&row["lastViewedAt"]),
            };
            // A server that ignores the filter gives every title, and the
            // whole song list is never read.
            if title.view_count == 0 && title.offset_ms == 0 && title.viewed_at.is_none() {
                return Err(Stop("filter_ignored"));
            }
            titles.push(title);
        }
        Ok((total, titles))
    }

    /// One page of the history of an account of this server, newest first, as
    /// title and time. Nothing where this user may not read it.
    pub(crate) async fn history(
        &self,
        account: &str,
        offset: usize,
    ) -> Result<Option<(usize, Vec<(String, DateTime<Utc>)>)>, Stop> {
        if !digits(account) {
            return Ok(None);
        }
        let page = self
            .get(&format!(
                "/status/sessions/history/all?accountID={account}&sort=viewedAt%3Adesc\
                 &X-Plex-Container-Start={offset}&X-Plex-Container-Size={PAGE}"
            ))
            .await;
        let page = match page {
            Ok(page) => page,
            Err(Stop("server_unreachable")) => return Err(Stop("server_unreachable")),
            Err(_) => return Ok(None),
        };
        let total = page["totalSize"]
            .as_u64()
            .or_else(|| page["size"].as_u64())
            .map_or(0, |n| n as usize);
        let rows = page["Metadata"]
            .as_array()
            .into_iter()
            .flatten()
            // Never the plays of another user, whatever the server answers.
            .filter(|row| id(&row["accountID"]).as_deref() == Some(account))
            .filter_map(|row| Some((id(&row["ratingKey"])?, time(&row["viewedAt"])?)))
            .collect::<Vec<_>>();
        Ok(Some((total, rows)))
    }

    /// The titles of one kind that carry this title, from every section that
    /// holds that kind.
    pub(crate) async fn search(&self, kind: &str, title: &str) -> Result<Vec<Entry>, Stop> {
        let (section, number) = match kind {
            "track" => ("artist", "10"),
            "episode" => ("show", "4"),
            _ => ("movie", "1"),
        };
        let sections = self.get("/library/sections").await?;
        let mut found = Vec::new();
        for directory in sections["Directory"].as_array().into_iter().flatten() {
            let key = id(&directory["key"]).filter(|key| digits(key));
            let (Some(key), true) = (key, directory["type"] == section) else {
                continue;
            };
            let call = self
                .call(Method::GET, &format!("/library/sections/{key}/all"))?
                .query(&[
                    ("type", number),
                    ("title", title),
                    ("includeGuids", "1"),
                    ("X-Plex-Container-Start", "0"),
                    ("X-Plex-Container-Size", "50"),
                ]);
            let rows = self.container(call).await?;
            for row in rows["Metadata"].as_array().into_iter().flatten() {
                found.push(entry(row)?);
            }
        }
        Ok(found)
    }

    /// Every entry of one paged answer. The service may ignore the paging, so
    /// what came is counted.
    async fn all(&self, path: &str, limit: usize) -> Result<Vec<Value>, Stop> {
        let mut rows: Vec<Value> = Vec::new();
        let mut total = None;
        let join = if path.contains('?') { '&' } else { '?' };
        loop {
            let mut page = self
                .get(&format!(
                    "{path}{join}X-Plex-Container-Start={}&X-Plex-Container-Size={PAGE}",
                    rows.len()
                ))
                .await?;
            let size = page["size"].as_u64().map(|n| n as usize);
            // An answer without paging holds everything and says no total.
            let now = page["totalSize"]
                .as_u64()
                .map(|n| n as usize)
                .or(size.filter(|_| rows.is_empty()))
                .ok_or(Stop("incomplete"))?;
            if total.is_some_and(|before| before != now) {
                return Err(Stop("remote_changed"));
            }
            total = Some(now);
            if now > limit {
                return Err(Stop("too_long"));
            }
            if page["offset"]
                .as_u64()
                .is_some_and(|offset| offset as usize != rows.len())
            {
                return Err(Stop("incomplete"));
            }
            let found = match page["Metadata"].take() {
                Value::Array(found) => found,
                Value::Null => Vec::new(),
                _ => return Err(Stop("unreadable")),
            };
            let empty = found.is_empty();
            rows.extend(found);
            if rows.len() == now {
                return Ok(rows);
            }
            if empty || rows.len() > now {
                return Err(Stop("incomplete"));
            }
        }
    }

    /// The audio and video playlists of the account.
    pub(crate) async fn playlists(&self) -> Result<Vec<Playlist>, Stop> {
        let rows = self.all("/playlists?type=15", MAX_LISTS).await?;
        Ok(rows.iter().filter_map(playlist).collect())
    }

    async fn playlist(&self, list: &str) -> Result<Playlist, Stop> {
        let mut answer = self.get(&format!("/playlists/{list}")).await?;
        answer["Metadata"]
            .take()
            .get(0)
            .and_then(playlist)
            .ok_or(Stop("remote_missing"))
    }

    /// The whole playlist, or an error. `progress` hears how much was read.
    pub(crate) async fn read(
        &self,
        list: &str,
        progress: &(dyn Fn(usize, usize) -> Result<(), Stop> + Send + Sync),
    ) -> Result<(Playlist, Vec<Entry>), Stop> {
        if list.is_empty() || !list.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Stop("remote_missing"));
        }
        let before = self.playlist(list).await?;
        let mut entries = Vec::new();
        let mut total = None;
        loop {
            let mut page = self
                .get(&format!(
                    "/playlists/{list}/items?includeGuids=1&X-Plex-Container-Start={}&X-Plex-Container-Size={PAGE}",
                    entries.len()
                ))
                .await?;
            let size = page["size"].as_u64().map(|n| n as usize);
            let now = page["totalSize"]
                .as_u64()
                .map(|n| n as usize)
                .or(size.filter(|_| entries.is_empty()))
                .ok_or(Stop("incomplete"))?;
            if total.is_some_and(|before| before != now) {
                return Err(Stop("remote_changed"));
            }
            total = Some(now);
            if now > MAX_ENTRIES {
                return Err(Stop("too_long"));
            }
            if page["offset"]
                .as_u64()
                .is_some_and(|offset| offset as usize != entries.len())
            {
                return Err(Stop("incomplete"));
            }
            let found = match page["Metadata"].take() {
                Value::Array(found) => found,
                Value::Null => Vec::new(),
                _ => return Err(Stop("unreadable")),
            };
            let empty = found.is_empty();
            for row in &found {
                entries.push(entry(row)?);
            }
            progress(entries.len(), now)?;
            if entries.len() == now {
                break;
            }
            if empty || entries.len() > now {
                return Err(Stop("incomplete"));
            }
        }
        let after = self.playlist(list).await?;
        if after.changed_at != before.changed_at || after.count != before.count {
            return Err(Stop("remote_changed"));
        }
        Ok((after, entries))
    }
}
