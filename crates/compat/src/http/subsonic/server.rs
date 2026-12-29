//! What apps ask about the server and the account.

use sqlx::PgPool;
use uuid::Uuid;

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
        vec![
            entry("apiKeyAuthentication"),
            entry("formPost"),
            entry("songLyrics"),
        ],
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

/// Whether Heya reads a music library of the account now, and how many songs
/// there are. An app gets this too when it asks for a scan: it never starts one.
pub(super) async fn scan(pool: &PgPool, caller: &Caller) -> Answer<Node> {
    let libraries: Vec<Uuid> = lists::chosen(pool, caller, &Params::default()).await?;
    // Stored totals include songs hidden by an age limit.
    let (scanning, songs): (bool, i64) = sqlx::query_as(concat!(
        "SELECT EXISTS(SELECT FROM river_job WHERE kind='library_scan' AND state='running'
                AND args->>'id'=ANY($1::uuid[]::text[])),
            CASE WHEN (SELECT age_ceiling($2))=32767 THEN
                (SELECT coalesce(sum(items),0)::bigint FROM library_deltas
                 WHERE measure='titles' AND library_id=ANY($1) AND kind='track')
            ELSE (SELECT count(*) FROM entities e WHERE e.library_id=ANY($1)
                  AND e.kind='track' AND e.available",
        crate::rights::age_open!("e", "$2"),
        ") END"
    ))
    .bind(&libraries)
    .bind(caller.rights.account)
    .fetch_one(pool)
    .await?;
    let status = Node::new().set("scanning", scanning).set("count", songs);
    Ok(Node::new().one("scanStatus", status))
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
        .set("playlistRole", true)
        .set("scrobblingEnabled", true)
        .set("downloadRole", rights.permissions.may_download)
        .maybe("maxBitRate", rights.limits.max_music_kbps);
    // Not offered to an app.
    for role in [
        "adminRole",
        "settingsRole",
        "uploadRole",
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
