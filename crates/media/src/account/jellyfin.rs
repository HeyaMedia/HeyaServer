//! How Jellyfin apps identify the server and present a token.
use super::App;
use axum::http::{HeaderMap, Method, request::Parts};
use uuid::Uuid;

/// Stays the same for this data directory. Apps keep their data under it.
pub fn id() -> Option<String> {
    let mac = crate::smb::secret::mac("heya.jellyfin.server", &[]).inspect_err(|error| {
        tracing::error!(target: "heya::http::jellyfin::server", %error, "could not read the server key");
    }).ok()?;
    Some(hex::encode(&mac[..16]))
}

/// What the server stores of the token in a request, before it is checked.
pub fn asker(
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
) -> Option<Vec<u8>> {
    token(method, &path.to_ascii_lowercase(), query, headers)
        .map(|token| crate::account::App::Jellyfin.digest(&token))
}

/// What an app says about itself: `MediaBrowser Client="…", Token="…"`.
#[derive(Default)]
pub struct Device {
    pub client: Option<String>,
    pub device: Option<String>,
    pub id: Option<String>,
    pub version: Option<String>,
    token: Option<String>,
}

impl Device {
    fn read(text: &str) -> Self {
        let mut found = Self::default();
        let Some((scheme, mut rest)) = text.trim().split_once(' ') else {
            return found;
        };
        if !["mediabrowser", "emby"].contains(&scheme.to_ascii_lowercase().as_str()) {
            return found;
        }
        while let Some((name, after)) = rest.split_once('=') {
            // A value in quotation marks can contain commas.
            let after = after.trim_start();
            let (value, left) = match after.strip_prefix('"') {
                Some(quoted) => quoted.split_once('"').unwrap_or((quoted, "")),
                None => after.split_once(',').unwrap_or((after, "")),
            };
            let slot = match name.trim_matches([',', ' ']).to_ascii_lowercase().as_str() {
                "client" => Some(&mut found.client),
                "device" => Some(&mut found.device),
                "deviceid" => Some(&mut found.id),
                "version" => Some(&mut found.version),
                "token" => Some(&mut found.token),
                _ => None,
            };
            if let Some(slot) = slot {
                *slot = Some(
                    percent_encoding::percent_decode_str(value.trim())
                        .decode_utf8_lossy()
                        .into_owned(),
                )
                .filter(|value| !value.is_empty());
            }
            rest = left;
        }
        found
    }

    pub fn headers(headers: &HeaderMap) -> impl Iterator<Item = Self> {
        ["authorization", "x-emby-authorization"]
            .into_iter()
            .flat_map(move |name| headers.get_all(name))
            .filter_map(|value| value.to_str().ok())
            .map(Self::read)
    }

    /// What an app that is not signed in says about itself, to be shown. None
    /// when it does not say what it is.
    pub fn sent(headers: &HeaderMap) -> Option<Self> {
        let said = Self::headers(headers).find(|device| device.client.is_some())?;
        Some(Self {
            client: said.client.as_deref().and_then(plain),
            device: said.device.as_deref().and_then(plain),
            id: said.id.as_deref().and_then(plain),
            version: said.version.as_deref().and_then(plain),
            token: None,
        })
    }

    /// The name in the list of devices, such as `Infuse, Living Room`.
    pub fn label(&self) -> Option<String> {
        let text = [&self.client, &self.device]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        plain(&text)
    }
}

/// Text from outside, without control characters and with a limited length.
pub fn plain(text: &str) -> Option<String> {
    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
    let short: String = clean.trim().chars().take(80).collect();
    Some(short.trim_end().to_owned()).filter(|text| !text.is_empty())
}

/// Players and picture loaders cannot always send headers. Nothing else takes
/// a token from the address, because addresses end up in logs and histories.
fn token_in_address(method: &Method, path: &str) -> bool {
    (method == Method::GET || method == Method::HEAD)
        && (["/videos/", "/audio/"].iter().any(|p| path.starts_with(p))
            || path.starts_with("/items/") && path.contains("/images/")
            || file_of_title(path)
            || path == "/socket")
}

/// `/items/{id}/file` and `/items/{id}/download`, by which apps play songs.
/// Nothing else that begins or ends like them.
fn file_of_title(path: &str) -> bool {
    let mut parts = path.split('/').skip(1);
    parts.next() == Some("items")
        && parts.next().is_some_and(|id| Uuid::parse_str(id).is_ok())
        && matches!(parts.next(), Some("file" | "download"))
        && parts.next().is_none()
}

/// Every token in a request, and how many of them came in headers.
fn tokens(query: Option<&str>, headers: &HeaderMap) -> (Vec<String>, usize) {
    let mut tokens: Vec<String> = Device::headers(headers).filter_map(|d| d.token).collect();
    tokens.extend(
        ["x-emby-token", "x-mediabrowser-token"]
            .into_iter()
            .flat_map(|name| headers.get_all(name))
            .filter_map(|value| Some(value.to_str().ok()?.to_owned())),
    );
    let sent = tokens.len();
    tokens.extend(
        super::form(query.unwrap_or_default()).filter_map(|(name, value)| {
            (matches!(name.to_ascii_lowercase().as_str(), "apikey" | "api_key")
                && !value.is_empty())
            .then_some(value)
        }),
    );
    (tokens, sent)
}

/// Whether a request has a token of any kind, also one that opens nothing.
pub fn says_token(parts: &Parts) -> bool {
    has_token(parts.uri.query(), &parts.headers)
}

pub fn has_token(query: Option<&str>, headers: &HeaderMap) -> bool {
    !tokens(query, headers).0.is_empty()
}

/// Whether a request names an app in the way of Jellyfin's apps.
pub fn names_app(headers: &HeaderMap) -> bool {
    Device::headers(headers).any(|device| device.client.is_some())
}

/// The token of a request. None without one, and when two differ.
pub fn token(
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
) -> Option<String> {
    let (tokens, sent) = tokens(query, headers);
    let first = tokens.first()?;
    if tokens.iter().any(|token| token != first) || sent == 0 && !token_in_address(method, path) {
        return None;
    }
    (first.len() == App::TOKEN_DIGITS && first.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| first.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    const OTHER: &str = "ffffffffffffffffffffffffffffffff";

    fn headers(pairs: &[(&'static str, String)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, value.parse().unwrap());
        }
        headers
    }

    #[test]
    fn reads_what_an_app_says_about_itself() {
        let device = Device::read(&format!(
            "MediaBrowser Client=\"Infuse, Direct\", Device=\"Living%20Room\", DeviceId=\"x=1\", Token=\"{TOKEN}\""
        ));
        assert_eq!(device.label().unwrap(), "Infuse, Direct, Living Room");
        assert_eq!(device.token.unwrap(), TOKEN);
        let bare = Device::read(&format!("Emby Token={TOKEN}, Client=App"));
        assert_eq!(
            (bare.token.as_deref(), bare.client.as_deref()),
            (Some(TOKEN), Some("App"))
        );
        assert!(Device::read(&format!("Bearer {TOKEN}")).token.is_none());
        assert!(Device::read("MediaBrowser Client=\"").label().is_none());
    }

    #[test]
    fn a_device_name_is_cleaned_and_cut_by_characters() {
        let device = Device {
            client: Some("A\u{7}pp\r\n".into()),
            device: Some("ø".repeat(200)),
            ..Device::default()
        };
        let label = device.label().unwrap();
        assert!(label.starts_with("App, ø"));
        assert_eq!(label.chars().count(), 80);
    }

    #[test]
    fn a_token_in_the_address_opens_media_only() {
        let none = HeaderMap::new();
        for name in ["api_key", "ApiKey"] {
            let query = format!("{name}={TOKEN}");
            let read = |method, path: &str| token(&method, path, Some(&query), &none);
            assert!(read(Method::GET, "/videos/1/stream").is_some());
            assert!(read(Method::HEAD, "/audio/1/universal").is_some());
            assert!(read(Method::GET, "/items/1/images/primary").is_some());
            assert!(read(Method::GET, "/socket").is_some());
            assert!(read(Method::POST, "/videos/1/stream").is_none());
            let song = "/items/00000000000000000000000000000001";
            for end in ["file", "download"] {
                let path = format!("{song}/{end}");
                assert!(read(Method::GET, &path).is_some());
                assert!(read(Method::HEAD, &path).is_some());
                assert!(read(Method::POST, &path).is_none());
                assert!(read(Method::DELETE, &path).is_none());
                assert!(read(Method::GET, &format!("{path}/more")).is_none());
                assert!(read(Method::GET, &format!("{path}s")).is_none());
                assert!(read(Method::GET, &format!("/items/x/{end}")).is_none());
                assert!(read(Method::GET, &format!("/users{path}")).is_none());
            }
            assert!(read(Method::GET, song).is_none());
            assert!(read(Method::GET, &format!("{song}/playbackinfo")).is_none());
            assert!(read(Method::GET, "/items").is_none());
            assert!(read(Method::GET, "/users/me").is_none());
            assert!(read(Method::POST, "/sessions/logout").is_none());
        }
    }

    #[test]
    fn two_different_tokens_are_refused() {
        let read = |sent: &str, query: &str| {
            let headers = headers(&[
                ("authorization", format!("MediaBrowser Token=\"{TOKEN}\"")),
                ("x-emby-token", sent.to_owned()),
            ]);
            token(&Method::GET, "/users/me", Some(query), &headers)
        };
        assert_eq!(read(TOKEN, "").as_deref(), Some(TOKEN));
        assert_eq!(
            read(TOKEN, &format!("api_key={TOKEN}")).as_deref(),
            Some(TOKEN)
        );
        assert!(read(OTHER, "").is_none());
        assert!(read(TOKEN, &format!("api_key={OTHER}")).is_none());
    }

    #[test]
    fn a_token_of_heya_itself_is_not_one_of_an_app() {
        let own = account::token();
        let headers = headers(&[("x-emby-token", own.clone())]);
        assert!(token(&Method::GET, "/users/me", None, &headers).is_none());
        assert_ne!(App::Jellyfin.digest(TOKEN), account::digest(TOKEN));
    }
}
