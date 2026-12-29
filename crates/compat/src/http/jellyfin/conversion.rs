//! Streams that Heya makes for an app that cannot play a file as it is.
//!
//! The address of a stream says what the app takes. Heya's own player API plans
//! and sends it, so the limits of the account count as for every other player.
//! An app names each time that it plays something. This keeps which stream
//! belongs to that name, and nothing that would open one.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, MutexGuard},
    time::Instant,
};

use axum::{
    extract::State,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    answer::{Answer, Refusal},
    media,
    params::Params,
    profile::Wish,
    session::Caller,
    stream::Opened,
};
use crate::http::playback;

/// Of one sign-in, or fewer when the account may have fewer streams at once. The
/// oldest ends when there are more. Heya counts devices for that limit, so
/// without this one sign-in could play on many screens.
const MOST_STREAMS: usize = 8;
const LONGEST_NAME: usize = 64;

struct Running {
    playback: Uuid,
    file: Uuid,
    wish: Wish,
}

/// The place of one name. Its lock is held while a stream starts or ends.
struct Place {
    since: Instant,
    now: tokio::sync::Mutex<Option<Running>>,
}

/// By the sign-in and the name that the app gave.
type Places = HashMap<(Uuid, String), Arc<Place>>;
static PLACES: LazyLock<Mutex<Places>> = LazyLock::new(Mutex::default);

fn places() -> MutexGuard<'static, Places> {
    PLACES.lock().unwrap_or_else(|e| e.into_inner())
}

/// The place of a name, and those that have to end for it.
fn place(
    places: &mut Places,
    session: Uuid,
    name: &str,
    most: usize,
) -> (Arc<Place>, Vec<Arc<Place>>) {
    let key = (session, name.to_owned());
    let found = places.get(&key).cloned();
    // Nobody can take one of these while the map is locked.
    places.retain(|_, place| {
        Arc::strong_count(place) > 1
            || place.now.try_lock().is_ok_and(|now| {
                now.as_ref()
                    .is_some_and(|stream| playback::lives(stream.playback))
            })
    });
    let mut own: Vec<_> = places
        .iter()
        .filter(|(other, _)| other.0 == session && **other != key)
        .map(|(key, place)| (place.since, key.clone()))
        .collect();
    own.sort();
    let spare = (own.len() + 1).saturating_sub(most);
    let old = own.into_iter().take(spare);
    let ended = old.filter_map(|(_, key)| places.remove(&key)).collect();
    if let Some(found) = found {
        return (found, ended);
    }
    let new = Arc::new(Place {
        since: Instant::now(),
        now: tokio::sync::Mutex::default(),
    });
    places.insert(key, new.clone());
    (new, ended)
}

async fn finish(pool: &PgPool, caller: &Caller, now: &mut Option<Running>) -> Answer<()> {
    if let Some(stream) = now.take() {
        playback::end_for_app(pool, &caller.heya(), stream.playback).await?;
    }
    Ok(())
}

fn name(params: &Params) -> Answer<&str> {
    let name = params.get("playsessionid").unwrap_or_default();
    if name.len() > LONGEST_NAME {
        return Err(Refusal::Invalid("playSessionId"));
    }
    Ok(name)
}

/// Send the player on to the stream. The address there opens this stream only,
/// and has nothing of the app's sign-in.
fn send_on(playback: Uuid) -> Answer<Response> {
    let address = playback::app_address(playback)?;
    let address = HeaderValue::from_str(&address).map_err(|_| Refusal::Unavailable)?;
    Ok((StatusCode::FOUND, [(header::LOCATION, address)]).into_response())
}

/// `master.m3u8`. The same address again gives the same stream. Another one
/// under the same name, such as for another quality, ends the first.
pub(super) async fn playlist(
    pool: &PgPool,
    opened: Opened,
    params: &Params,
    only_asks: bool,
) -> Answer<Response> {
    let name = name(params)?;
    if only_asks {
        let kind = [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")];
        return Ok((StatusCode::OK, kind).into_response());
    }
    let Opened {
        caller,
        title,
        file,
    } = opened;
    let session = caller.heya();
    let wish = Wish::from_address(params);
    let most = match caller.rights.max_streams {
        Some(most) => MOST_STREAMS.min(usize::try_from(most).unwrap_or(0).max(1)),
        None => MOST_STREAMS,
    };
    loop {
        let (place, ended) = place(&mut places(), caller.session, name, most);
        for old in ended {
            finish(pool, &caller, &mut *old.now.lock().await).await?;
        }
        let mut now = place.now.lock().await;
        // It can have ended while this waited.
        let key = (caller.session, name.to_owned());
        if !places()
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, &place))
        {
            continue;
        }
        if let Some(stream) = &*now
            && stream.file == file
            && stream.wish == wish
            && playback::plays_for_app(pool, &session, stream.playback, file).await?
        {
            return send_on(stream.playback);
        }
        finish(pool, &caller, &mut now).await?;
        let mut sources = media::sources(pool, &caller, &[title]).await?;
        let source = sources
            .remove(&title)
            .into_iter()
            .flatten()
            .find(|source| source.file == file)
            .ok_or(Refusal::Missing)?;
        let player = wish.player(&source, Default::default());
        let playback = playback::play_for_app(pool, &session, title, file, &player).await?;
        *now = Some(Running {
            playback,
            file,
            wish,
        });
        // Turning the API off ends the streams. This one can be newer than that.
        if !super::SWITCH.enabled(pool).await? {
            finish(pool, &caller, &mut now).await?;
            return Err(Refusal::Missing);
        }
        return send_on(playback);
    }
}

/// End what plays under the name that the app says, if it is of this sign-in.
pub(super) async fn stop(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<()> {
    let key = (caller.session, name(params)?.to_owned());
    let Some(place) = places().get(&key).cloned() else {
        return Ok(());
    };
    let mut now = place.now.lock().await;
    finish(pool, caller, &mut now).await?;
    let mut places = places();
    if places
        .get(&key)
        .is_some_and(|current| Arc::ptr_eq(current, &place))
    {
        places.remove(&key);
    }
    Ok(())
}

pub(super) async fn stopped(
    caller: Caller,
    State(pool): State<PgPool>,
    params: Params,
) -> Answer<StatusCode> {
    stop(&pool, &caller, &params).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sign_in_has_only_so_many_streams() {
        let mut places = Places::new();
        let [one, other] = [1, 2].map(Uuid::from_u128);
        let mut held = vec![place(&mut places, other, "0", MOST_STREAMS).0];
        for n in 0..MOST_STREAMS {
            let (new, ended) = place(&mut places, one, &n.to_string(), MOST_STREAMS);
            assert!(ended.is_empty());
            held.push(new);
        }
        let (same, ended) = place(&mut places, one, "0", MOST_STREAMS);
        assert!(ended.is_empty() && Arc::ptr_eq(&same, &held[1]));
        let (_, ended) = place(&mut places, one, "more", MOST_STREAMS);
        assert!(ended.len() == 1 && Arc::ptr_eq(&ended[0], &held[1]));
        assert!(places.contains_key(&(other, "0".into())));
        // A lower limit counts at once, and not against the same name.
        let (_, ended) = place(&mut places, one, "more", 1);
        assert_eq!(ended.len(), MOST_STREAMS - 1);
        drop(ended);
        // Those that nobody uses and that play nothing go.
        drop((held, same));
        place(&mut places, other, "1", MOST_STREAMS);
        assert_eq!(places.len(), 1);
    }

    #[test]
    fn a_long_name_is_refused() {
        let named = |name: String| Params::read(&format!("PlaySessionId={name}"));
        assert!(name(&named("a".repeat(65))).is_err());
        assert!(name(&named("a".repeat(64))).is_ok());
        assert_eq!(name(&Params::default()).unwrap(), "");
    }
}
