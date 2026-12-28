use std::{sync::LazyLock, time::Duration};

use reqwest::{Client, Url, redirect::Policy};
use tokio::time::{Instant, timeout_at};

use super::{MAX_SOURCE_BYTES, Original, Role};
use crate::http::client::display;

// Reserve time in the HTTP request for sidecars and embedded artwork.
const TIMEOUT: Duration = Duration::from_secs(4);
// Leave time for the listed size after a slow full-size download.
const RESERVE: Duration = Duration::from_secs(1);
static CLIENT: LazyLock<Option<Client>> = LazyLock::new(|| {
    crate::outbound::direct()
        .https_only(true)
        .timeout(TIMEOUT)
        .redirect(Policy::custom(|hop| {
            let archive = hop
                .previous()
                .first()
                .is_some_and(|url| url.host_str() == Some("coverartarchive.org"));
            if hop.previous().len() < 5
                && (allowed(hop.url()) || (archive && archive_image(hop.url())))
            {
                hop.follow()
            } else {
                hop.stop()
            }
        }))
        .build()
        .ok()
});

fn https(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

// Keep this list aligned with display::image_url. Its output still needs to
// pass this check before the initial connection and after every redirect.
fn allowed(url: &Url) -> bool {
    https(url)
        && url.host_str().is_some_and(|host| {
            matches!(
                host,
                "image.tmdb.org"
                    | "artworks.thetvdb.com"
                    | "static.tvmaze.com"
                    | "s4.anilist.co"
                    | "media.kitsu.app"
                    | "assets.fanart.tv"
                    | "i.discogs.com"
                    | "resources.tidal.com"
                    | "cdn-images.dzcdn.net"
                    | "e-cdns-images.dzcdn.net"
                    | "coverartarchive.org"
                    | "i.ytimg.com"
            ) || host.ends_with(".mzstatic.com")
                || display::is_audiodb(host)
        })
}

/// Whether the server downloads pictures from this address.
pub(super) fn reads(source: &str) -> bool {
    Url::parse(source).is_ok_and(|url| allowed(&url))
}

/// Download the provider's size for one width, for a picture that keeps no
/// original.
pub(super) async fn sized(identity: &str, role: Role, width: u32) -> Option<Original> {
    let url = Url::parse(identity).ok()?;
    if !allowed(&url) {
        return None;
    }
    let deadline = Instant::now() + patience().0;
    for candidate in variant(&url, width).into_iter().chain([url.clone()]) {
        let Some(bytes) = timeout_at(deadline, fetch(candidate)).await.ok().flatten() else {
            continue;
        };
        if let Some(original) = Original::new(bytes, role, width, false).await {
            return Some(original);
        }
    }
    None
}

// Cover Art Archive delivers its image bytes through the Internet Archive.
// Accept its storage endpoints only in redirects from a Cover Art Archive URL.
fn archive_image(url: &Url) -> bool {
    if !https(url) {
        return false;
    }
    let path = url.path();
    match url.host_str() {
        Some("archive.org") => path.starts_with("/download/mbid-"),
        Some(host) => {
            let Some((server, region)) = host
                .strip_suffix(".archive.org")
                .and_then(|h| h.split_once('.'))
            else {
                return false;
            };
            let number = server
                .strip_prefix("ia")
                .or_else(|| server.strip_prefix("dn"));
            let Some((shard, name)) = path.trim_start_matches('/').split_once('/') else {
                return false;
            };
            matches!(region, "us" | "ca")
                && number.is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
                && shard.parse::<u32>().is_ok()
                && name.starts_with("items/mbid-")
        }
        None => false,
    }
}

fn sizes<'a>(width: u32, variants: &'a [(u32, &'a str)]) -> &'a str {
    variants
        .iter()
        .find(|(w, _)| width <= *w)
        .map_or("original", |(_, name)| name)
}

fn filename(path: &str, name: &str) -> Option<String> {
    Some(format!("{}/{name}", path.rsplit_once('/')?.0))
}

fn square(path: &str, width: u32, widths: &[u32]) -> Option<String> {
    let (a, rest) = path.rsplit('/').next()?.split_once('x')?;
    let n = a.parse::<u32>().ok()?;
    let b = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    if n == 0 || rest.strip_suffix(b)?.parse::<u32>().ok()? != n {
        return None;
    }
    let w = widths
        .iter()
        .find(|w| width <= **w)
        .or_else(|| widths.last())?;
    filename(path, &format!("{w}x{w}{b}"))
}

fn variant(url: &Url, width: u32) -> Option<Url> {
    let path = url.path();
    let host = url.host_str()?;
    let sized = match host {
        "image.tmdb.org" => {
            let (default, name) = path.strip_prefix("/t/p/")?.split_once('/')?;
            let size = match default {
                "w342" => sizes(width, &[(342, "w342"), (780, "w780")]),
                "w780" | "w1280" => sizes(width, &[(780, "w780"), (1280, "w1280")]),
                "w500" => sizes(width, &[(500, "w500")]),
                _ => return None,
            };
            format!("/t/p/{size}/{name}")
        }
        "coverartarchive.org" if path.ends_with("/front-500") => {
            let name = match width {
                0..=250 => "front-250",
                251..=500 => "front-500",
                501..=1200 => "front-1200",
                _ => "front",
            };
            filename(path, name)?
        }
        "assets.fanart.tv" if width <= 400 => {
            let name = path.strip_prefix("/fanart/")?;
            let size = if width <= 200 {
                "preview"
            } else {
                "bigpreview"
            };
            format!("/{size}/{name}")
        }
        "static.tvmaze.com" if width > 240 && path.starts_with("/uploads/images/medium_") => {
            let (_, rest) = path.strip_prefix("/uploads/images/")?.split_once('/')?;
            format!("/uploads/images/original_untouched/{rest}")
        }
        "media.kitsu.app" if path.contains("/poster_images/") => {
            let (name, ext) = path.rsplit('/').next()?.split_once('.')?;
            if !matches!(name, "tiny" | "small" | "medium" | "large" | "original") {
                return None;
            }
            let size = sizes(
                width,
                &[
                    (110, "tiny"),
                    (284, "small"),
                    (390, "medium"),
                    (550, "large"),
                ],
            );
            filename(path, &format!("{size}.{ext}"))?
        }
        "resources.tidal.com" if path.starts_with("/images/") => {
            square(path, width, &[160, 320, 640, 1280])?
        }
        "cdn-images.dzcdn.net" | "e-cdns-images.dzcdn.net" if path.starts_with("/images/") => {
            square(path, width, &[250, 500, 1000])?
        }
        host if host.ends_with(".mzstatic.com") && path.contains("/image/thumb/") => {
            let (w, rest) = path.rsplit('/').next()?.split_once('x')?;
            let w = w.parse::<u32>().ok()?;
            let suffix = rest.trim_start_matches(|c: char| c.is_ascii_digit());
            let h = rest.strip_suffix(suffix)?.parse::<u32>().ok()?;
            let width = width.min(w);
            let height = (u64::from(h) * u64::from(width))
                .checked_div(u64::from(w))?
                .max(1);
            filename(path, &format!("{width}x{height}{suffix}"))?
        }
        _ => return None,
    };
    let mut next = url.clone();
    next.set_path(&sized);
    (next != *url).then_some(next)
}

/// Try the provider's original first, then smaller variants, then the listed URL.
fn candidates(url: &Url) -> Vec<Url> {
    let mut list = Vec::new();
    for width in [u32::MAX, 1200, 780] {
        if let Some(next) = variant(url, width)
            && !list.contains(&next)
        {
            list.push(next);
        }
    }
    list.push(url.clone());
    list
}

#[cfg(debug_assertions)]
static FIXTURE: LazyLock<Option<(Client, Url)>> = LazyLock::new(|| {
    let origin = Url::parse(&std::env::var("HEYA_ARTWORK_TEST_ORIGIN").ok()?).ok()?;
    if origin.scheme() != "https"
        || origin.host_str() != Some("127.0.0.1")
        || origin.path() != "/"
        || origin.query().is_some()
        || origin.fragment().is_some()
        || !origin.username().is_empty()
        || origin.password().is_some()
    {
        return None;
    }
    let pem = std::fs::read(std::env::var_os("HEYA_ARTWORK_TEST_CA")?).ok()?;
    let ca = reqwest::Certificate::from_pem(&pem).ok()?;
    let client = crate::outbound::direct()
        .https_only(true)
        .timeout(TIMEOUT)
        .tls_certs_only([ca])
        .redirect(Policy::none())
        .build()
        .ok()?;
    Some((client, origin))
});

/// The time for one picture, and how much of it stays for the last try. The
/// Cover Art Archive often takes longer than somebody who waits would.
fn patience() -> (Duration, Duration) {
    if crate::background::is_low() {
        (Duration::from_secs(45), Duration::from_secs(15))
    } else {
        (TIMEOUT, RESERVE)
    }
}

async fn download(client: &Client, url: Url) -> Option<Vec<u8>> {
    let request = client.get(url).timeout(patience().0);
    let mut response = request.send().await.ok()?;
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|len| len > MAX_SOURCE_BYTES as u64)
    {
        return None;
    }
    let mut data = Vec::new();
    while let Some(bytes) = response.chunk().await.ok()? {
        if bytes.len() > MAX_SOURCE_BYTES - data.len() {
            return None;
        }
        data.extend_from_slice(&bytes);
    }
    Some(data)
}

async fn fetch(url: Url) -> Option<Vec<u8>> {
    #[cfg(debug_assertions)]
    if matches!(url.host_str(), Some("image.tmdb.org" | "i.discogs.com"))
        && let Some((client, origin)) = FIXTURE.as_ref()
    {
        let mut fixture = origin.clone();
        fixture.set_path(url.path());
        return download(client, fixture).await;
    }
    download(CLIENT.as_ref()?, url).await
}

/// Download the largest usable image once. The item folder keeps it as the original.
pub(super) async fn original(identity: &str, role: Role, width: u32) -> Option<Original> {
    let url = Url::parse(identity).ok()?;
    if !allowed(&url) {
        return None;
    }
    let (time, reserve) = patience();
    let deadline = Instant::now() + time;
    let candidates = candidates(&url);
    let last = candidates.len() - 1;
    for (n, candidate) in candidates.into_iter().enumerate() {
        let until = if n == last {
            deadline
        } else {
            deadline - reserve
        };
        let Some(bytes) = timeout_at(until, fetch(candidate)).await.ok().flatten() else {
            continue;
        };
        if let Some(original) = Original::new(bytes, role, width, true).await {
            return Some(original);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_background_work_waits_for_a_slow_archive() {
        assert_eq!(patience(), (TIMEOUT, RESERVE));
        let (time, reserve) = crate::background::job(async { patience() }).await;
        assert!(time > 5 * TIMEOUT && reserve > 2 * TIMEOUT && reserve < time);
    }

    #[test]
    fn archive_allowlist_accepts_only_https_image_delivery() {
        for input in [
            "https://archive.org/download/mbid-test/test.jpg",
            "https://ia601803.us.archive.org/0/items/mbid-test/test.jpg",
            "https://dn720705.ca.archive.org/0/items/mbid-test/test.jpg",
        ] {
            let url = Url::parse(input).unwrap();
            assert!(archive_image(&url));
            assert!(!allowed(&url));
        }
        for input in [
            "http://archive.org/download/mbid-test/test.jpg",
            "https://dn720705.ca.archive.org.example.org/0/items/mbid-test/test.jpg",
            "https://dn720705.ca.archive.org/redirect/items/mbid-test/test.jpg",
            "https://other.us.archive.org/0/items/mbid-test/test.jpg",
        ] {
            assert!(!archive_image(&Url::parse(input).unwrap()));
        }
    }
}
