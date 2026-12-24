//! What apps ask about the server and the account.

use sqlx::PgPool;

use super::{
    answer::{Answer, Node, Refusal},
    lists,
    params::Params,
    session::Caller,
};

/// OpenSubsonic's additions that Heya has.
pub(super) fn extensions() -> Node {
    let entry = |name: &str| Node::new().set("name", name).numbers("versions", vec![1]);
    Node::new().many(
        "openSubsonicExtensions",
        vec![entry("apiKeyAuthentication"), entry("formPost")],
    )
}

/// Heya is free. Some apps stop without this.
pub(super) fn license() -> Node {
    Node::new().one("license", Node::new().set("valid", true))
}

pub(super) fn token_info(caller: &Caller) -> Node {
    Node::new().one(
        "tokenInfo",
        Node::new().set("username", caller.name.as_str()),
    )
}

/// The account of the app itself. What others may do is not told.
pub(super) async fn user(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Node> {
    if params
        .get("username")
        .is_some_and(|name| name != caller.name)
    {
        return Err(Refusal::Forbidden("An app sees its own account only."));
    }
    let folders = lists::libraries(pool, caller, None).await?;
    let rights = &caller.rights;
    let mut user = Node::new()
        .set("username", caller.name.as_str())
        .set("streamRole", true)
        .set("downloadRole", rights.permissions.may_download)
        .maybe("maxBitRate", rights.limits.max_music_kbps);
    // Not offered to an app, or not yet.
    for role in [
        "scrobblingEnabled",
        "adminRole",
        "settingsRole",
        "uploadRole",
        "playlistRole",
        "coverArtRole",
        "commentRole",
        "podcastRole",
        "jukeboxRole",
        "shareRole",
        "videoConversionRole",
    ] {
        user = user.set(role, false);
    }
    let folders = folders.iter().map(|folder| folder.number()).collect();
    Ok(Node::new().one("user", user.numbers("folder", folders)))
}
