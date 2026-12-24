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
    TooLarge,
}

pub(super) fn url(raw: &str) -> Result<Url, Error> {
    let (scheme, address) = raw.split_once("://").ok_or(Error::Url)?;
    let authority = address.split(['/', '?', '#']).next().ok_or(Error::Url)?;
    if !scheme.eq_ignore_ascii_case("https")
        || authority.is_empty()
        || authority.contains('@')
        || raw.len() > 2048
        || raw.contains(|c: char| c == '\\' || c.is_control() || c.is_whitespace())
    {
        return Err(Error::Url);
    }
    let url = Url::parse(raw).map_err(|_| Error::Url)?;
    if url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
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
        || !url.host_str().is_some_and(public_host)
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

async fn addresses(host: &str) -> Result<Vec<SocketAddr>, Error> {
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
    addresses(url.host_str().ok_or(Error::Url)?)
        .await
        .map(|_| ())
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

fn redirect(base: &Url, location: &str) -> Result<Url, Error> {
    if location.is_empty()
        || location.len() > 2048
        || location.contains(|c: char| c == '\\' || c.is_control() || c.is_whitespace())
    {
        return Err(Error::Url);
    }
    url(base.join(location).map_err(|_| Error::Url)?.as_str())
}

/// Ask for an address and follow its redirects. Every address on the way is
/// checked, and the caller reads the body.
pub(super) async fn open(
    mut target: Url,
    headers: &[(header::HeaderName, &str)],
) -> Result<(Url, Response), Error> {
    for hop in 0..=MAX_REDIRECTS {
        let host = target.host_str().ok_or(Error::Url)?;
        let pinned = Pinned {
            host: host.into(),
            addresses: addresses(host).await?,
        };
        let client = Client::builder()
            .no_proxy()
            .user_agent("heya")
            .https_only(true)
            .referer(false)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .dns_resolver(Arc::new(pinned))
            .connect_timeout(Duration::from_secs(3))
            .timeout(TIMEOUT)
            .build()
            .map_err(|_| Error::Unreachable)?;
        let mut request = client.get(target.clone());
        for (name, value) in headers {
            request = request.header(name, *value);
        }
        let response = request.send().await.map_err(|_| Error::Unreachable)?;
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
            target = redirect(&target, location)?;
            continue;
        }
        return Ok((target, response));
    }
    Err(Error::Unreachable)
}

/// Whether the text is an address that a picture can be read from.
pub(in crate::http) fn picture_host(source: &str) -> bool {
    url(source).is_ok()
}

/// Read a picture that a feed or a station directory named. Every address on
/// the way is checked.
pub(in crate::http) async fn picture(source: &str) -> Option<Vec<u8>> {
    const MAX: usize = 12 * 1024 * 1024;
    let target = url(source).ok()?;
    let _slot = PICTURES.acquire().await.ok()?;
    tokio::time::timeout(Duration::from_secs(5), async {
        let headers = [(header::ACCEPT_ENCODING, "identity")];
        let (_, mut response) = open(target, &headers).await.ok()?;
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

pub(super) async fn fetch(target: Url) -> Result<(Url, Vec<u8>), Error> {
    let headers = [
        (
            header::ACCEPT,
            "application/rss+xml, application/atom+xml, application/xml, text/xml",
        ),
        (header::ACCEPT_ENCODING, "identity"),
    ];
    let (target, mut response) = open(target, &headers).await?;
    if response.status() != StatusCode::OK
        || response
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|v| v != "identity")
    {
        return Err(Error::Unreachable);
    }
    if response
        .content_length()
        .is_some_and(|n| n > MAX_BYTES as u64)
    {
        return Err(Error::TooLarge);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Error::Unreachable)? {
        if bytes.len() + chunk.len() > MAX_BYTES {
            return Err(Error::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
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
        assert_eq!(redirect(&target, "/new-feed").unwrap().path(), "/new-feed");
        assert!(redirect(&target, "http://podcasts.example.com/feed").is_err());
        assert!(redirect(&target, "//127.0.0.1/feed").is_err());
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
