//! What an account has watched, how far it came, and what it keeps on its list.
//!
//! Jellyfin's favourites are the account's own list in Heya, the one that films
//! and shows are saved to. Of music they are what the account loves.

use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    answer::{Answer, Refusal},
    conversion, item,
    lists::{Names, exists, named},
    media, music,
    params::Params,
    remote,
    session::Caller,
};
use crate::http::{bulk, playback, profile};

const TICKS_PER_MS: i64 = 10_000;

async fn set_watched(pool: &PgPool, caller: &Caller, item: Uuid, watched: bool) -> Answer<()> {
    exists(pool, caller, item).await?;
    // Heya counts the plays of music, and nobody marks it.
    if music::kind_of(pool, caller, item).await?.is_some() {
        return Err(Refusal::Unsupported);
    }
    let account = caller.rights.account;
    bulk::apply(pool, account, item, bulk::Scope::Catalog, watched).await?;
    Ok(())
}

async fn set_saved(pool: &PgPool, caller: &Caller, item: Uuid, saved: bool) -> Answer<()> {
    exists(pool, caller, item).await?;
    let account = caller.rights.account;
    if let Some(kind) = music::kind_of(pool, caller, item).await? {
        return Ok(profile::set_loved(pool, account, item, kind, saved).await?);
    }
    Ok(profile::set_saved(pool, account, item, saved).await?)
}

pub(super) async fn watched(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    let item = named(&names, "item")?;
    set_watched(&pool, &caller, item, true).await?;
    item::user_data(&pool, &caller, item).await
}

pub(super) async fn not_watched(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    let item = named(&names, "item")?;
    set_watched(&pool, &caller, item, false).await?;
    item::user_data(&pool, &caller, item).await
}

pub(super) async fn saved(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    let item = named(&names, "item")?;
    set_saved(&pool, &caller, item, true).await?;
    item::user_data(&pool, &caller, item).await
}

pub(super) async fn not_saved(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    let item = named(&names, "item")?;
    set_saved(&pool, &caller, item, false).await?;
    item::user_data(&pool, &caller, item).await
}

pub(super) async fn read(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    item::user_data(&pool, &caller, named(&names, "item")?).await
}

/// Several marks in one request. What it does not name stays as it is.
pub(super) async fn change(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
    body: Bytes,
) -> Answer<Json<Value>> {
    let item = named(&names, "item")?;
    let body = Params::body(&body)?;
    exists(&pool, &caller, item).await?;
    if let Some(saved) = body.flag("isfavorite") {
        set_saved(&pool, &caller, item, saved).await?;
    }
    if music::kind_of(&pool, &caller, item).await?.is_some() {
        return item::user_data(&pool, &caller, item).await;
    }
    let position = position(&body, "playbackpositionticks");
    // Either mark forgets the position, so it is written last.
    if let Some(watched) = body.flag("played") {
        set_watched(&pool, &caller, item, watched).await?;
    }
    if let Some(position) = position.filter(|_| body.flag("played") != Some(true)) {
        caller
            .heya()
            .save_position(&pool, item, None, position)
            .await?;
    }
    item::user_data(&pool, &caller, item).await
}

/// A position in milliseconds. Zero says nothing: players also send it when
/// they have not opened the file yet, and it would forget a saved position.
fn position(params: &Params, name: &str) -> Option<i64> {
    let text = params.get(name)?;
    let ticks = text
        .parse::<i64>()
        .ok()
        .or_else(|| Some(text.parse::<f64>().ok()? as i64))?;
    Some(ticks / TICKS_PER_MS).filter(|ms| *ms > 0)
}

/// What a player reports. New apps send a body, and older ones an address.
fn report(names: &Names, query: Params, body: &[u8]) -> Answer<(Uuid, Params)> {
    let said = Params::body(body)?.or(query);
    let item = match names.contains_key("item") {
        true => named(names, "item")?,
        false => said.id("itemid")?.ok_or(Refusal::Invalid("itemId"))?,
    };
    Ok((item, said))
}

/// A player that starts has nothing to save yet.
pub(super) async fn started(
    caller: Caller,
    State(pool): State<PgPool>,
    headers: HeaderMap,
    names: Names,
    query: Params,
    body: Bytes,
) -> Answer<StatusCode> {
    let (item, said) = report(&names, query, &body)?;
    exists(&pool, &caller, item).await?;
    playback::heard(&pool, caller.session, item, said.is("ispaused")).await;
    // Only the account's other apps read this, so an unknown version is no error.
    let file = media::chosen(&pool, &caller, item, said.get("mediasourceid"))
        .await
        .unwrap_or_default();
    remote::heard(&caller, &headers, item, file, &said);
    Ok(StatusCode::NO_CONTENT)
}

/// A player that plays, pauses or stops says where it is. Heya decides whether
/// that finishes the title, as for its own players.
pub(super) async fn moved(
    caller: Caller,
    State(pool): State<PgPool>,
    headers: HeaderMap,
    names: Names,
    query: Params,
    body: Bytes,
) -> Answer<StatusCode> {
    let (item, said) = report(&names, query, &body)?;
    exists(&pool, &caller, item).await?;
    playback::heard(&pool, caller.session, item, said.is("ispaused")).await;
    // Only the account's other apps read this, so an unknown version is no error.
    let file = media::chosen(&pool, &caller, item, said.get("mediasourceid"))
        .await
        .unwrap_or_default();
    remote::heard(&caller, &headers, item, file, &said);
    save(&pool, &caller, item, &said).await
}

async fn save(pool: &PgPool, caller: &Caller, item: Uuid, said: &Params) -> Answer<StatusCode> {
    // A song counts when it stops. Heya keeps no place in one.
    if music::kind_of(pool, caller, item).await?.is_some() {
        return Ok(StatusCode::NO_CONTENT);
    }
    let file = media::chosen(pool, caller, item, said.get("mediasourceid")).await?;
    if let Some(position) = position(said, "positionticks").filter(|_| !said.is("failed")) {
        caller
            .heya()
            .save_position(pool, item, file, position)
            .await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The same, and a stream that Heya makes for the player ends with it.
pub(super) async fn stopped(
    caller: Caller,
    State(state): State<PgPool>,
    names: Names,
    query: Params,
    body: Bytes,
) -> Answer<StatusCode> {
    let said = Params::body(&body)?.or(query.clone());
    let (item, _) = report(&names, query, &body)?;
    exists(&state, &caller, item).await?;
    playback::silent(&state, caller.session, Some(item)).await;
    remote::silent(&caller);
    if music::kind_of(&state, &caller, item).await? == Some("track") {
        // An app cannot do anything about a play that is too short to count.
        if let Some(position) = position(&said, "positionticks").filter(|_| !said.is("failed")) {
            let file = media::chosen(&state, &caller, item, said.get("mediasourceid")).await?;
            music::played(&state, &caller, item, file, position).await?;
        }
        return Ok(StatusCode::NO_CONTENT);
    }
    let ended = conversion::stop(&state, &caller, &said).await;
    // The place is saved, whatever became of the stream.
    let saved = save(&state, &caller, item, &said).await?;
    ended.map(|()| saved)
}

/// A paused player says that it is still there.
pub(super) async fn still_there(caller: Caller, State(pool): State<PgPool>) -> StatusCode {
    remote::still_there(&caller);
    playback::still_there(&pool, caller.session).await;
    StatusCode::NO_CONTENT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_position_is_read_from_a_body_or_an_address() {
        let body = Params::body(br#"{"ItemId":"1","PositionTicks":600000000,"IsPaused":true}"#);
        assert_eq!(position(&body.unwrap(), "positionticks"), Some(60_000));
        let old = Params::read("positionTicks=20000.0");
        assert_eq!(position(&old, "positionticks"), Some(2));
        for nothing in ["positionTicks=0", "positionTicks=-5", "positionTicks=x", ""] {
            assert_eq!(position(&Params::read(nothing), "positionticks"), None);
        }
    }
}
