//! What the server says about itself.

use axum::{
    Json,
    http::{HeaderMap, header},
};
use serde_json::{Value, json};

use super::{
    answer::{Answer, Refusal},
    session::Caller,
};
use crate::http::network::Asked;

/// The Jellyfin release whose public API these routes follow. Apps refuse a
/// server that is too old, and choose their requests by this number.
const VERSION: &str = "12.4.0";
/// Apps look for this text to know that they found a server for them.
const PRODUCT: &str = "Jellyfin Server";

/// Stays the same for this data directory. Apps keep their data under it.
pub(super) fn id() -> Answer<String> {
    let mac = crate::smb::secret::mac("heya.jellyfin.server", &[]).map_err(|error| {
        tracing::error!(target: "heya::http::jellyfin::server", %error, "could not read the server key");
        Refusal::Unavailable
    })?;
    Ok(hex::encode(&mac[..16]))
}

/// The address that the app itself used. What a proxy says about it counts only
/// from one that an administrator trusts.
fn address(asked: &Asked, headers: &HeaderMap) -> Option<String> {
    let sent = || headers.get(header::HOST)?.to_str().ok().map(str::to_owned);
    let host = asked.0.host.clone().or_else(sent)?;
    let secure = if asked.0.https { "s" } else { "" };
    Some(format!("http{secure}://{host}"))
}

/// Anyone can read this, so it names neither the computer nor an account.
pub(super) async fn public_info(asked: Asked, headers: HeaderMap) -> Answer<Json<Value>> {
    Ok(Json(json!({
        "LocalAddress": address(&asked, &headers).unwrap_or_default(),
        "ServerName": "Heya",
        "Version": VERSION,
        "ProductName": PRODUCT,
        "OperatingSystem": "",
        "Id": id()?,
        "StartupWizardCompleted": true,
    })))
}

/// Heya does not judge where an app is, because a proxy hides it. An app that is
/// not told that it is near measures its connection and chooses by that.
pub(super) async fn endpoint(_: Caller) -> Json<Value> {
    Json(json!({"IsLocal": false, "IsInNetwork": false}))
}

/// The folders of the server are not shown to an app.
pub(super) async fn info(_: Caller, asked: Asked, headers: HeaderMap) -> Answer<Json<Value>> {
    let Json(mut info) = public_info(asked, headers).await?;
    let more = json!({
        "OperatingSystemDisplayName": "",
        "HasPendingRestart": false,
        "IsShuttingDown": false,
        "SupportsLibraryMonitor": true,
        "WebSocketPortNumber": 0,
        "CompletedInstallations": [],
        "CanSelfRestart": false,
        "CanLaunchWebBrowser": false,
        "ProgramDataPath": "",
        "WebPath": "",
        "ItemsByNamePath": "",
        "CachePath": "",
        "LogPath": "",
        "InternalMetadataPath": "",
        "TranscodingTempPath": "",
        "CastReceiverApplications": [],
        "HasUpdateAvailable": false,
        "EncoderLocation": "System",
        "SystemArchitecture": "X64",
    });
    if let (Value::Object(info), Value::Object(more)) = (&mut info, more) {
        info.extend(more);
    }
    Ok(Json(info))
}

/// The settings of the server. An administrator is an ordinary account here.
pub(super) async fn not_shown(_: Caller) -> Refusal {
    Refusal::Forbidden
}

pub(super) async fn ping() -> Json<&'static str> {
    Json(PRODUCT)
}

/// Names of accounts are not shown before the sign-in.
pub(super) async fn no_accounts() -> Json<[(); 0]> {
    Json([])
}

/// Heya has neither plugins nor packages.
pub(super) async fn none(_: Caller) -> Json<[(); 0]> {
    Json([])
}

pub(super) async fn branding() -> Json<Value> {
    Json(json!({"SplashscreenEnabled": false}))
}
