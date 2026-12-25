//! Keep untrusted feed URLs out of the server's private network.
use reqwest::{
    Client, Response, StatusCode, Url,
    dns::{Addrs, Name, Resolve, Resolving},
    header,
};
use std::{
    io,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::sync::Semaphore;

const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_FEED_BYTES: usize = 32 * 1024 * 1024;
const MAX_ADDRESSES: usize = 16;
const MAX_REDIRECTS: usize = 3;
pub(super) const TIMEOUT: Duration = Duration::from_secs(8);
pub(super) static IMPORTS: Semaphore = Semaphore::const_new(8);
static PICTURES: Semaphore = Semaphore::const_new(8);
static DNS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(16)));

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Error {
    Url,
    Unreachable,
    /// The server answered that it does not want this now.
    Refused,
    TooLarge,
}

pub(super) fn url(raw: &str) -> Result<Url, Error> {
    let url = address(raw)?;
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.host_str().is_some_and(public_host)
    {
        return Err(Error::Url);
    }
    Ok(url)
}

/// The address of a radio stream. Many stations have no HTTPS, and many use a
/// port of their own. The host must be public as for every other address.
pub(super) fn stream(raw: &str) -> Result<Url, Error> {
    let url = typed_stream(raw)?;
    if !url.host_str().is_some_and(public_host) {
        return Err(Error::Url);
    }
    Ok(url)
}

/// An address that a person typed. It may be at home, so the server keeps it
/// for the player and never opens it without the check of `stream`.
pub(super) fn typed_stream(raw: &str) -> Result<Url, Error> {
    let url = address(raw)?;
    let port = url.port_or_known_default().ok_or(Error::Url)?;
    if !matches!(port, 80 | 443 | 1024..) {
        return Err(Error::Url);
    }
    Ok(url)
}

fn address(raw: &str) -> Result<Url, Error> {
    let (scheme, address) = raw.split_once("://").ok_or(Error::Url)?;
    let authority = address.split(['/', '?', '#']).next().ok_or(Error::Url)?;
    if !["http", "https"]
        .iter()
        .any(|s| scheme.eq_ignore_ascii_case(s))
        || authority.is_empty()
        || authority.contains('@')
        || raw.len() > 2048
        || raw.contains(|c: char| c == '\\' || c.is_control() || c.is_whitespace())
    {
        return Err(Error::Url);
    }
    let url = Url::parse(raw).map_err(|_| Error::Url)?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.as_str().len() > 2048
        || url.query_pairs().any(|(key, _)| {
            matches!(
                key.to_ascii_lowercase().as_str(),
                "token"
                    | "access_token"
                    | "auth"
                    | "authorization"
                    | "apikey"
                    | "api_key"
                    | "password"
                    | "secret"
                    | "signature"
                    | "x-amz-credential"
                    | "x-amz-signature"
            )
        })
    {
        return Err(Error::Url);
    }
    Ok(url)
}

fn public_host(host: &str) -> bool {
    if let Ok(ip) = host.trim_matches(['[', ']']).parse() {
        return public_ip(ip);
    }
    let labels: Vec<_> = host.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && !matches!(
            labels.last().copied(),
            Some("localhost" | "local" | "internal" | "invalid" | "test" | "example" | "onion")
        )
        && host != "home.arpa"
        && !host.ends_with(".home.arpa")
}

// Exclude local, special-use, and transition networks before opening a socket.
// The IPv6 allowlist starts with assigned global unicast space.
fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            a & 0xe000 == 0x2000
                && a != 0x2002
                && !(a == 0x2001 && (b < 0x0200 || b == 0x0db8))
                && !(a == 0x3fff && b < 0x1000)
        }
    }
}

fn checked_addresses(
    addresses: impl Iterator<Item = SocketAddr>,
) -> Result<Vec<SocketAddr>, Error> {
    let mut resolved = Vec::new();
    for addr in addresses.take(MAX_ADDRESSES + 1) {
        if !public_ip(addr.ip()) || matches!(addr, SocketAddr::V6(v6) if v6.scope_id() != 0) {
            return Err(Error::Url);
        }
        resolved.push(SocketAddr::new(addr.ip(), 443));
    }
    if resolved.is_empty() || resolved.len() > MAX_ADDRESSES {
        return Err(Error::Unreachable);
    }
    resolved.sort_unstable();
    resolved.dedup();
    Ok(resolved)
}

/// Where a host is, on the port of the address.
async fn addresses(url: &Url) -> Result<Vec<SocketAddr>, Error> {
    let port = url.port_or_known_default().ok_or(Error::Url)?;
    let mut found = resolve(url.host_str().ok_or(Error::Url)?).await?;
    for address in &mut found {
        address.set_port(port);
    }
    Ok(found)
}

async fn resolve(host: &str) -> Result<Vec<SocketAddr>, Error> {
    if let Ok(ip) = host.trim_matches(['[', ']']).parse() {
        return checked_addresses(std::iter::once(SocketAddr::new(ip, 443)));
    }
    let host = host.to_owned();
    let permit = DNS
        .clone()
        .try_acquire_owned()
        .map_err(|_| Error::Unreachable)?;
    // Keep the slot until the OS resolver returns, even if the request times out.
    tokio::time::timeout(
        Duration::from_secs(3),
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            checked_addresses(
                (host.trim_matches(['[', ']']), 443)
                    .to_socket_addrs()
                    .map_err(|_| Error::Unreachable)?,
            )
        }),
    )
    .await
    .map_err(|_| Error::Unreachable)?
    .map_err(|_| Error::Unreachable)?
}

pub(super) async fn public(url: &Url) -> Result<(), Error> {
    addresses(url).await.map(|_| ())
}

struct Pinned {
    host: String,
    addresses: Vec<SocketAddr>,
}

impl Resolve for Pinned {
    fn resolve(&self, name: Name) -> Resolving {
        let addresses = (name.as_str() == self.host).then(|| self.addresses.clone());
        Box::pin(async move {
            let addresses = addresses.ok_or_else(|| io::Error::other("unexpected DNS name"))?;
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

/// `accept` is `url` or `stream`.
fn redirect(
    base: &Url,
    location: &str,
    accept: fn(&str) -> Result<Url, Error>,
) -> Result<Url, Error> {
    if location.is_empty()
        || location.len() > 2048
        || location.contains(|c: char| c == '\\' || c.is_control() || c.is_whitespace())
    {
        return Err(Error::Url);
    }
    accept(base.join(location).map_err(|_| Error::Url)?.as_str())
}

/// Ask for an address and follow its redirects. Every address on the way is
/// checked, and the caller reads the body.
pub(super) async fn open(
    target: Url,
    headers: &[(header::HeaderName, &str)],
) -> Result<(Url, Response), Error> {
    travel(target, headers, true, TIMEOUT).await
}

/// The same for the address of a radio stream.
pub(super) async fn open_stream(
    target: Url,
    headers: &[(header::HeaderName, &str)],
) -> Result<(Url, Response), Error> {
    travel(target, headers, false, TIMEOUT).await
}

/// One request to a public address. A redirect is not followed.
async fn step(
    target: &Url,
    headers: &[(header::HeaderName, &str)],
    secure: bool,
    patience: Duration,
) -> Result<Response, Error> {
    let host = target.host_str().ok_or(Error::Url)?;
    let pinned = Pinned {
        host: host.into(),
        addresses: addresses(target).await?,
    };
    let client = Client::builder()
        .no_proxy()
        .user_agent("heya")
        .https_only(secure)
        .referer(false)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .dns_resolver(Arc::new(pinned))
        .connect_timeout(Duration::from_secs(3))
        .timeout(patience)
        .build()
        .map_err(|_| Error::Unreachable)?;
    let mut request = client.get(target.clone());
    for (name, value) in headers {
        request = request.header(name, *value);
    }
    request.send().await.map_err(|_| Error::Unreachable)
}

/// Read a file from exactly this address, up to `most` bytes. The caller has
/// checked the host, this makes sure that it is a public one.
pub(in crate::http) async fn direct(target: &Url, most: usize) -> Option<Vec<u8>> {
    let headers = [(header::ACCEPT_ENCODING, "identity")];
    let mut response = step(target, &headers, true, TIMEOUT).await.ok()?;
    if response.status() != StatusCode::OK
        || response
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|value| value != "identity")
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > most {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(bytes)
}

async fn travel(
    mut target: Url,
    headers: &[(header::HeaderName, &str)],
    secure: bool,
    patience: Duration,
) -> Result<(Url, Response), Error> {
    let accept = if secure { url } else { stream };
    for hop in 0..=MAX_REDIRECTS {
        let response = step(&target, headers, secure, patience).await?;
        if matches!(
            response.status(),
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            if hop == MAX_REDIRECTS {
                return Err(Error::Unreachable);
            }
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or(Error::Unreachable)?;
            target = redirect(&target, location, accept)?;
            continue;
        }
        return Ok((target, response));
    }
    Err(Error::Unreachable)
}

/// Whether the text says where a picture can be read from.
pub(in crate::http) fn picture_host(source: &str) -> bool {
    url(source).is_ok() || super::icons::station(source).is_some()
}

/// Read a picture that a feed or a station directory named. Every address on
/// the way is checked.
pub(in crate::http) async fn picture(source: &str) -> Option<Vec<u8>> {
    read_picture(url(source).ok()?, true).await
}

/// The same for the icon of a home page, which may have no HTTPS.
pub(super) async fn icon(source: &str) -> Option<Vec<u8>> {
    read_picture(stream(source).ok()?, false).await
}

/// The first part of a station's home page, which holds its links, and where
/// the page was in the end.
pub(super) async fn page(homepage: &str) -> Result<(Url, Vec<u8>), Error> {
    const MAX: usize = 512 * 1024;
    let mut target = Url::parse(homepage).map_err(|_| Error::Url)?;
    target.set_fragment(None);
    let target = stream(target.as_str())?;
    let headers = [
        (header::ACCEPT, "text/html"),
        (header::ACCEPT_ENCODING, "identity"),
    ];
    tokio::time::timeout(Duration::from_secs(6), async {
        let (base, mut response) = travel(target, &headers, false, TIMEOUT).await?;
        let status = response.status();
        if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
            return Err(Error::Refused);
        }
        // Some stations list a stream or a playlist as their home page.
        let html = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|kind| kind.to_str().ok())
            .is_some_and(|kind| kind.to_ascii_lowercase().contains("html"));
        // A site's page for a wrong address names the same icon.
        if !matches!(status, StatusCode::OK | StatusCode::NOT_FOUND) || !html {
            return Err(Error::Url);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::Unreachable)? {
            let room = MAX - bytes.len();
            bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
            if bytes.len() == MAX {
                break;
            }
        }
        Ok((base, bytes))
    })
    .await
    .map_err(|_| Error::Unreachable)?
}

async fn read_picture(target: Url, secure: bool) -> Option<Vec<u8>> {
    const MAX: usize = 12 * 1024 * 1024;
    let _slot = PICTURES.acquire().await.ok()?;
    tokio::time::timeout(Duration::from_secs(5), async {
        let headers = [(header::ACCEPT_ENCODING, "identity")];
        let (_, mut response) = travel(target, &headers, secure, TIMEOUT).await.ok()?;
        if response.status() != StatusCode::OK
            || response.content_length().is_some_and(|n| n > MAX as u64)
        {
            return None;
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if bytes.len() + chunk.len() > MAX {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        Some(bytes)
    })
    .await
    .ok()?
}

/// Where a feed can be cut: after the last episode that is kept. It follows the
/// bytes as they arrive and skips comments and CDATA.
struct Cut {
    at: usize,
    episodes: usize,
}

impl Cut {
    /// The closed document, once it holds `wanted` episodes.
    fn read(&mut self, bytes: &[u8], wanted: usize) -> Option<Vec<u8>> {
        const SKIPPED: [(&[u8], &[u8]); 2] = [(b"<![CDATA[", b"]]>"), (b"<!--", b"-->")];
        const ENDS: [(&[u8], &[u8]); 2] =
            [(b"</item>", b"</channel></rss>"), (b"</entry>", b"</feed>")];
        while let Some(found) = bytes[self.at..].iter().position(|&b| b == b'<') {
            self.at += found;
            let rest = &bytes[self.at..];
            // Wait for enough bytes to tell what this is.
            if rest.len() < 9 {
                return None;
            }
            if let Some((open, close)) = SKIPPED.iter().find(|(open, _)| rest.starts_with(open)) {
                let end = rest[open.len()..]
                    .windows(close.len())
                    .position(|window| window == *close)?;
                self.at += open.len() + end + close.len();
                continue;
            }
            self.at += 1;
            if let Some((end, closing)) = ENDS.iter().find(|(end, _)| rest.starts_with(end)) {
                self.episodes += 1;
                if self.episodes == wanted {
                    let kept = &bytes[..self.at - 1 + end.len()];
                    return Some([kept, closing].concat());
                }
            }
        }
        self.at = bytes.len();
        None
    }
}

/// Read a feed up to its first `episodes` episodes, or all of a shorter one.
pub(super) async fn fetch_feed(
    target: Url,
    episodes: usize,
    patience: Duration,
) -> Result<(Url, Vec<u8>), Error> {
    download(target, MAX_FEED_BYTES, Some(episodes), patience).await
}

pub(super) async fn fetch(target: Url) -> Result<(Url, Vec<u8>), Error> {
    download(target, MAX_BYTES, None, TIMEOUT).await
}

async fn download(
    target: Url,
    max: usize,
    episodes: Option<usize>,
    patience: Duration,
) -> Result<(Url, Vec<u8>), Error> {
    let headers = [
        (
            header::ACCEPT,
            "application/rss+xml, application/atom+xml, application/xml, text/xml",
        ),
        (header::ACCEPT_ENCODING, "identity"),
    ];
    let (target, mut response) = travel(target, &headers, true, patience).await?;
    if response.status() == StatusCode::TOO_MANY_REQUESTS || response.status().is_server_error() {
        return Err(Error::Refused);
    }
    if response.status() != StatusCode::OK
        || response
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|v| v != "identity")
    {
        return Err(Error::Unreachable);
    }
    // A feed that is too long may still hold its episodes early enough.
    if episodes.is_none() && response.content_length().is_some_and(|n| n > max as u64) {
        return Err(Error::TooLarge);
    }
    let mut bytes = Vec::new();
    let mut cut = Cut { at: 0, episodes: 0 };
    while let Some(chunk) = response.chunk().await.map_err(|_| Error::Unreachable)? {
        if bytes.len() + chunk.len() > max {
            return Err(Error::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
        if let Some(wanted) = episodes
            && let Some(feed) = cut.read(&bytes, wanted)
        {
            return Ok((target, feed));
        }
    }
    Ok((target, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outbound_accepts_only_public_https() {
        for value in [
            "file:///tmp/show.xml",
            "https://127.1/feed",
            "https://[::ffff:7f00:1]/feed",
            "https://[2002:7f00:1::1]/feed",
            "https://169.254.169.254/feed",
            "https://radio.example.internal/feed",
            "https://podcasts.example.com:8443/feed",
            "https://user:password@podcasts.example.com/feed",
            "https://podcasts.example.com/feed?access_token=secret",
            "https://podcasts.example.com/feed#fragment",
        ] {
            assert_eq!(url(value), Err(Error::Url), "{value}");
        }
        let target = url("https://podcasts.example.com/feed?format=rss").unwrap();
        assert_eq!(
            redirect(&target, "/new-feed", url).unwrap().path(),
            "/new-feed"
        );
        assert!(redirect(&target, "http://podcasts.example.com/feed", url).is_err());
        assert!(redirect(&target, "//127.0.0.1/feed", stream).is_err());
    }

    #[test]
    fn a_radio_stream_may_lack_https_but_not_a_public_host() {
        assert!(stream("http://radio.example.com:8000/live").is_ok());
        assert!(stream("https://radio.example.com/live").is_ok());
        for value in [
            "http://192.168.1.3:8000/live",
            "http://localhost:8000/live",
            "http://radio.example.com:22/live",
            "ftp://radio.example.com/live",
            "http://user:password@radio.example.com/live",
        ] {
            assert_eq!(stream(value), Err(Error::Url), "{value}");
        }
    }

    #[test]
    fn dns_rejects_mixed_answers_and_too_many_addresses() {
        let public: SocketAddr = "8.8.8.8:443".parse().unwrap();
        let local: SocketAddr = "[::1]:443".parse().unwrap();
        assert!(checked_addresses([public].into_iter()).is_ok());
        assert_eq!(
            checked_addresses([public, local].into_iter()),
            Err(Error::Url)
        );
        assert_eq!(
            checked_addresses([public; MAX_ADDRESSES + 1].into_iter()),
            Err(Error::Unreachable)
        );
    }
}
