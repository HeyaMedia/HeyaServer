//! Sign-ins of Jellyfin's apps, and who sends a request.
//!
//! A token of an app opens these routes only. Its digest is made in another
//! way than that of Heya's own tokens, so neither finds the other.

use axum::{
    Json,
    body::Bytes,
    extract::{FromRequestParts, Path, State},
    http::{HeaderMap, StatusCode, request::Parts},
    response::IntoResponse,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    answer::{Answer, Refusal, id, time},
    near,
    params::Params,
    server,
};
use crate::{
    account::{self, App},
    http::{client, sign_in::Peer},
    rights::{self, Rights},
};

pub(super) use crate::account::jellyfin::{Device, has_token, names_app, plain, says_token, token};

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
        None,
        device,
        Some(App::Jellyfin),
    )
    .await;
    let token = match signed_in {
        Ok(token) => token,
        // An app can forget a password that is refused, so only a wrong one is.
        Err(error) => {
            return Err(match error.into_problem().1.code {
                "invalid_credentials" | "code_required" | "two_step_code_wrong" => {
                    Refusal::SignedOut
                }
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
