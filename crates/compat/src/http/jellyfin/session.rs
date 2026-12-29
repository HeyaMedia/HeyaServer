//! Sign-ins of Jellyfin's apps, and who sends a request.
//!
//! A token of an app opens these routes only. Its digest is made in another
//! way than that of Heya's own tokens, so neither finds the other.

use axum::{
    Json,
    body::Bytes,
    extract::{FromRequestParts, Path, State},
    http::{HeaderMap, Method, StatusCode, request::Parts},
    response::IntoResponse,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    answer::{Answer, Refusal, id, time},
    near,
    params::{Params, decode},
    server,
};
use crate::{
    account::{self, App},
    http::{client, sign_in::Peer},
    rights::{self, Rights},
};

/// The account behind a request.
pub(super) struct Caller {
    pub(super) session: Uuid,
    digest: Vec<u8>,
    name: String,
    pub(super) rights: Rights,
}

impl FromRequestParts<PgPool> for Caller {
    type Rejection = Refusal;
    async fn from_request_parts(parts: &mut Parts, pool: &PgPool) -> Answer<Self> {
        let token = token(
            &parts.method,
            parts.uri.path(),
            parts.uri.query(),
            &parts.headers,
        )
        .ok_or(Refusal::SignedOut)?;
        let caller = Self::find(pool, &token).await?;
        // Apps name the account in the query, and older ones in the path.
        let params = Params::read(parts.uri.query().unwrap_or_default());
        caller.is(params.id("userid")?)?;
        if let Some(rest) = parts.uri.path().strip_prefix("/users/")
            && let Some((account, _)) = rest.split_once('/')
        {
            let account = Uuid::parse_str(account).map_err(|_| Refusal::Invalid("userId"))?;
            caller.is(Some(account))?;
        }
        near::heard(parts, &caller.digest);
        Ok(caller)
    }
}

impl Caller {
    async fn find(pool: &PgPool, token: &str) -> Answer<Self> {
        let digest = App::Jellyfin.digest(token);
        Self::of(rights::bearer(pool, &digest).await?, digest)
    }

    /// The sign-in behind a stored digest, while it lives. The app did not show
    /// its token, so this does not count as use.
    pub(super) async fn with_digest(pool: &PgPool, digest: Vec<u8>) -> Answer<Self> {
        Self::of(rights::bearer_unused(pool, &digest).await?, digest)
    }

    /// The same sign-in with the rights that it has now, while it lives.
    pub(super) async fn again(&self, pool: &PgPool) -> Answer<Self> {
        let mut caller = Self::with_digest(pool, self.digest.clone()).await?;
        // A socket goes on after the request that opened it.
        caller.rights = caller.rights.seen_from(self.rights.from_outside);
        Ok(caller)
    }

    fn of(bearer: Option<rights::Bearer>, digest: Vec<u8>) -> Answer<Self> {
        let bearer = bearer.ok_or(Refusal::SignedOut)?;
        Ok(Self {
            session: bearer.session,
            name: bearer.username,
            rights: bearer.rights,
            digest,
        })
    }

    /// The same sign-in for the functions behind Heya's own routes.
    pub(super) fn heya(&self) -> client::Session {
        client::Session::of_app(
            self.rights.clone(),
            self.session,
            self.name.clone(),
            self.digest.clone(),
        )
    }

    /// Apps name the account in many requests. It must be their own.
    pub(super) fn is(&self, account: Option<Uuid>) -> Answer<()> {
        match account {
            Some(account) if account != self.rights.account => Err(Refusal::Forbidden),
            _ => Ok(()),
        }
    }
}

/// What an app says about itself: `MediaBrowser Client="…", Token="…"`.
#[derive(Default)]
pub(super) struct Device {
    pub(super) client: Option<String>,
    pub(super) device: Option<String>,
    pub(super) id: Option<String>,
    pub(super) version: Option<String>,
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
                *slot = Some(decode(value.trim())).filter(|value| !value.is_empty());
            }
            rest = left;
        }
        found
    }

    fn headers(headers: &HeaderMap) -> impl Iterator<Item = Self> {
        ["authorization", "x-emby-authorization"]
            .into_iter()
            .flat_map(move |name| headers.get_all(name))
            .filter_map(|value| value.to_str().ok())
            .map(Self::read)
    }

    /// What an app that is not signed in says about itself, to be shown. None
    /// when it does not say what it is.
    pub(super) fn sent(headers: &HeaderMap) -> Option<Self> {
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
    pub(super) fn label(&self) -> Option<String> {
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
pub(super) fn plain(text: &str) -> Option<String> {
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
    let params = Params::read(query.unwrap_or_default());
    tokens.extend(
        ["apikey", "api_key"]
            .iter()
            .flat_map(|n| params.all(n))
            .map(str::to_owned),
    );
    (tokens, sent)
}

/// Whether a request has a token of any kind, also one that opens nothing.
pub(super) fn says_token(parts: &Parts) -> bool {
    has_token(parts.uri.query(), &parts.headers)
}

pub(super) fn has_token(query: Option<&str>, headers: &HeaderMap) -> bool {
    !tokens(query, headers).0.is_empty()
}

/// Whether a request names an app in the way of Jellyfin's apps.
pub(super) fn names_app(headers: &HeaderMap) -> bool {
    Device::headers(headers).any(|device| device.client.is_some())
}

/// The token of a request. None without one, and when two differ.
pub(super) fn token(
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

#[derive(Deserialize)]
struct Credentials {
    #[serde(rename = "Username", alias = "username")]
    username: String,
    #[serde(rename = "Pw", alias = "pw", default)]
    password: String,
}

/// A sign-in of the account that asks.
pub(super) fn described(caller: &Caller, session: Uuid) -> Answer<Value> {
    Ok(json!({
        "Id": id(session),
        "UserId": id(caller.rights.account),
        "UserName": caller.name,
        "ServerId": server::id()?,
        "IsActive": true,
        "LastActivityDate": time(chrono::Utc::now()),
        // The apps of Android refuse the whole sign-in without this one.
        "LastPlaybackCheckIn": "0001-01-01T00:00:00.0000000Z",
        "PlayState": {"CanSeek": false, "IsPaused": false, "IsMuted": false,
            "RepeatMode": "RepeatNone", "PlaybackOrder": "Default"},
        "AdditionalUsers": [],
        "PlayableMediaTypes": [],
        "SupportedCommands": [],
        "NowPlayingQueue": [],
        "SupportsMediaControl": false,
        "SupportsRemoteControl": false,
        "HasCustomDeviceName": false,
    }))
}

/// Some apps send no media type with the body, so it is read as it is.
pub(super) async fn sign_in(
    peer: Peer,
    place: near::Place,
    State(pool): State<PgPool>,
    headers: HeaderMap,
    body: Bytes,
) -> Answer {
    // The error could quote the password.
    let input: Credentials =
        serde_json::from_slice(&body).map_err(|_| Refusal::Invalid("request"))?;
    let device = Device::headers(&headers).find_map(|device| device.label());
    let signed_in = client::sign_in(
        &pool,
        &peer,
        input.username,
        input.password,
        device,
        Some(App::Jellyfin),
    )
    .await;
    let token = match signed_in {
        Ok(token) => token,
        // An app can forget a password that is refused, so only a wrong one is.
        Err(error) => {
            return Err(match error.into_problem().1.code {
                "invalid_credentials" => Refusal::SignedOut,
                "too_many_attempts" => {
                    tracing::warn!(target: "heya::http::jellyfin::session", "refused a Jellyfin app's sign-in after too many attempts");
                    Refusal::SignedOut
                }
                "busy" => {
                    tracing::warn!(target: "heya::http::jellyfin::session", "too many Jellyfin apps sign in at once");
                    Refusal::Unavailable
                }
                _ => Refusal::Unavailable,
            });
        }
    };
    welcome(&pool, place, token).await
}

/// The answer to a sign-in, with its new token.
pub(super) async fn welcome(pool: &PgPool, place: near::Place, token: String) -> Answer {
    // Nobody knew at the start of this request whose it is, so it may be in the
    // copy of the server for other ages. The answer names no title.
    let digest = App::Jellyfin.digest(&token);
    place.heard(&digest);
    let caller = Caller::with_digest(pool, digest).await?;
    let server = server::id()?;
    Ok(Json(json!({
        "User": user(&caller)?,
        "SessionInfo": described(&caller, caller.session)?,
        "AccessToken": token,
        "ServerId": server,
    }))
    .into_response())
}

pub(super) async fn sign_out(caller: Caller, State(pool): State<PgPool>) -> Answer<StatusCode> {
    account::revoke(
        &pool,
        account::Revoke::One {
            id: caller.session,
            owner: Some(caller.rights.account),
        },
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// An app reports something that means nothing here.
pub(super) async fn nothing(_: Caller) -> StatusCode {
    StatusCode::NO_CONTENT
}

pub(super) async fn me(caller: Caller) -> Answer<Json<Value>> {
    user(&caller).map(Json)
}

pub(super) async fn by_id(caller: Caller, Path(account): Path<String>) -> Answer<Json<Value>> {
    let account = Uuid::parse_str(&account).map_err(|_| Refusal::Invalid("userId"))?;
    caller.is(Some(account))?;
    user(&caller).map(Json)
}

/// Heya does not offer these to an app, or not yet. An administrator is an
/// ordinary account here: no route changes the server.
const NOT_ALLOWED: [&str; 16] = [
    "IsAdministrator",
    "IsDisabled",
    "EnableCollectionManagement",
    "EnableSubtitleManagement",
    "EnableLyricManagement",
    "EnableRemoteControlOfOtherUsers",
    "EnableSharedDeviceControl",
    "EnableLiveTvManagement",
    "EnableLiveTvAccess",
    "ForceRemoteSourceTranscoding",
    "EnableContentDeletion",
    "EnableSyncTranscoding",
    "EnableMediaConversion",
    "EnableAllChannels",
    "EnableAllFolders",
    "EnablePublicSharing",
];
const EMPTY: [&str; 9] = [
    "BlockedTags",
    "AllowedTags",
    "AccessSchedules",
    "BlockUnratedItems",
    "EnableContentDeletionFromFolders",
    "EnabledDevices",
    "EnabledChannels",
    "BlockedMediaFolders",
    "BlockedChannels",
];

fn policy(caller: &Caller) -> Value {
    let libraries: Vec<String> = caller.rights.libraries.iter().copied().map(id).collect();
    let mut policy = json!({
        "IsHidden": true,
        "EnableUserPreferenceAccess": true,
        "EnableRemoteAccess": true,
        "EnableMediaPlayback": true,
        "EnableAllDevices": true,
        // Apps offer a choice of quality by these.
        "EnableAudioPlaybackTranscoding": true,
        "EnablePlaybackRemuxing": true,
        "EnableContentDownloading": caller.rights.permissions.may_download,
        "EnableVideoPlaybackTranscoding": caller.rights.limits.may_convert_video,
        "EnabledFolders": libraries,
        "InvalidLoginAttemptCount": 0,
        "LoginAttemptsBeforeLockout": -1,
        "MaxActiveSessions": 0,
        "RemoteClientBitrateLimit": 0,
        "AuthenticationProviderId": "Heya",
        "PasswordResetProviderId": "Heya",
        "SyncPlayAccess": "None",
    });
    for name in NOT_ALLOWED {
        policy[name] = json!(false);
    }
    for name in EMPTY {
        policy[name] = json!([]);
    }
    policy
}

fn user(caller: &Caller) -> Answer<Value> {
    let configuration = json!({
        "PlayDefaultAudioTrack": true,
        "SubtitleLanguagePreference": "",
        "DisplayMissingEpisodes": false,
        "GroupedFolders": [],
        "SubtitleMode": "Default",
        "DisplayCollectionsView": false,
        "EnableLocalPassword": false,
        "OrderedViews": [],
        "LatestItemsExcludes": [],
        "MyMediaExcludes": [],
        "HidePlayedInLatest": true,
        "RememberAudioSelections": true,
        "RememberSubtitleSelections": true,
        "EnableNextEpisodeAutoPlay": true,
    });
    Ok(json!({
        "Name": caller.name,
        "ServerId": server::id()?,
        "Id": id(caller.rights.account),
        "HasPassword": true,
        "HasConfiguredPassword": true,
        "HasConfiguredEasyPassword": false,
        "EnableAutoLogin": false,
        "Configuration": configuration,
        "Policy": policy(caller),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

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
