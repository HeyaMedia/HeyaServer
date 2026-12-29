//! What an account loves and plays.

use chrono::{TimeDelta, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    answer::{Answer, Node, Refusal},
    lists,
    params::Params,
    session::Caller,
    songs,
};
use crate::http::{
    apps::music::{self, best_file},
    profile,
};

/// How many titles or plays one request can name.
const MANY: usize = 500;
/// The length of a song that nobody knows, long enough to count as played.
const UNKNOWN_MS: i64 = 240_000;

/// The loved artists, albums and songs, the newest first.
pub(super) async fn starred(
    pool: &PgPool,
    caller: &Caller,
    params: &Params,
    tagged: bool,
) -> Answer<Node> {
    let libraries = lists::chosen(pool, caller, params).await?;
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT e.id,e.kind FROM lists l JOIN list_items i ON l.origin='saved' AND i.origin='saved' AND i.list_id=l.id
         JOIN entities e ON e.id=i.entity_id AND e.available AND e.library_id=ANY($2)
         WHERE l.account_id=$1 AND l.type='loved' ORDER BY i.position DESC",
    )
    .bind(caller.rights.account)
    .bind(&libraries)
    .fetch_all(pool)
    .await?;
    let of = |kind: &str| -> Vec<Uuid> {
        let rows = rows.iter().filter(|(_, found)| found == kind);
        rows.map(|(id, _)| *id).collect()
    };
    let (artists, albums, songs) = (of("artist"), of("album"), of("track"));
    let (artists, albums, songs) = tokio::try_join!(
        music::artists(pool, &caller.rights, &artists),
        songs::albums(pool, caller, &albums, tagged),
        songs::songs(pool, caller, &songs),
    )?;
    let content = Node::new()
        .many(
            "artist",
            artists.into_iter().map(|a| a.node(tagged)).collect(),
        )
        .many("album", albums)
        .many("song", songs);
    let name = if tagged { "starred2" } else { "starred" };
    Ok(Node::new().one(name, content))
}

/// Love or stop loving. Apps that browse folders send each ID as `id`, so its
/// kind comes from the library.
pub(super) async fn star(
    pool: &PgPool,
    caller: &Caller,
    params: &Params,
    loved: bool,
) -> Answer<Node> {
    let mut ids = params.ids("id")?;
    ids.extend(params.ids("albumId")?);
    ids.extend(params.ids("artistId")?);
    if ids.is_empty() {
        return Err(Refusal::Lacking("id"));
    }
    if ids.len() > MANY {
        return Err(Refusal::Invalid("Send at most 500 IDs."));
    }
    let kinds: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT e.kind FROM unnest($1::uuid[]) WITH ORDINALITY w(id,place)
         LEFT JOIN entities e ON e.id=w.id AND e.available AND e.library_id=ANY($2)
             AND e.kind IN ('artist','album','track')
         ORDER BY w.place",
    )
    .bind(&ids)
    .bind(&caller.rights.libraries)
    .fetch_all(pool)
    .await?;
    // Nothing changes when one of them is unknown.
    let kinds: Option<Vec<String>> = kinds.into_iter().collect();
    for (id, kind) in ids.iter().zip(kinds.ok_or(Refusal::Missing)?) {
        profile::set_loved(pool, caller.rights.account, *id, &kind, loved).await?;
    }
    Ok(Node::new())
}

/// The ID of a play. An app that sends one twice, because it got no answer,
/// makes the same ID again.
fn play_id(account: Uuid, song: Uuid, time: i64) -> Option<Uuid> {
    use sha2::Digest;
    let hash = sha2::Sha256::new()
        .chain_update(account)
        .chain_update(song)
        .chain_update(time.to_be_bytes())
        .finalize();
    let random: [u8; 10] = hash[..10].try_into().ok()?;
    let millis = u64::try_from(time).ok().filter(|ms| *ms < 1 << 48)?;
    Some(uuid::Builder::from_unix_timestamp_millis(millis, &random).into_uuid())
}

/// Count plays that an app reports. Heya keeps no list of what plays now, so
/// that report only gets its answer.
pub(super) async fn scrobble(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Node> {
    let ids = params.ids("id")?;
    if ids.is_empty() {
        return Err(Refusal::Lacking("id"));
    }
    if ids.len() > MANY {
        return Err(Refusal::Invalid("Send at most 500 plays."));
    }
    let times = params
        .all("time")
        .map(|time| time.parse::<i64>().ok().filter(|time| *time >= 0))
        .collect::<Option<Vec<i64>>>()
        .ok_or(Refusal::Invalid("A time is not valid."))?;
    if !times.is_empty() && times.len() != ids.len() {
        return Err(Refusal::Invalid("Send one time for each song."));
    }
    let found: Vec<(Uuid, Uuid, Option<i64>)> = sqlx::query_as(concat!(
        "SELECT e.id,f.id,coalesce(nullif(f.duration_ms,0),e.duration_ms) FROM entities e
         JOIN libraries l ON l.id=e.library_id AND l.kind::text='music'
         JOIN LATERAL (SELECT f.id,f.duration_ms,f.size_bytes FROM entity_files m
             JOIN library_files f ON f.id=m.file_id
             WHERE m.entity_id=e.id AND f.class='primary' AND f.status='ok' ORDER BY ",
        best_file!(),
        " LIMIT 1) f ON true
         WHERE e.id=ANY($1) AND e.kind='track' AND e.available AND e.library_id=ANY($2)"
    ))
    .bind(&ids)
    .bind(&caller.rights.libraries)
    .fetch_all(pool)
    .await?;
    let file_of = |song: Uuid| found.iter().find(|(id, _, _)| *id == song);
    if ids.iter().any(|song| file_of(*song).is_none()) {
        return Err(Refusal::Missing);
    }
    if !params.flag("submission", true) {
        return Ok(Node::new());
    }
    let session = caller.heya();
    for (place, song) in ids.iter().enumerate() {
        let Some((_, file, length)) = file_of(*song) else {
            continue;
        };
        let length = length.filter(|ms| *ms > 0).unwrap_or(UNKNOWN_MS);
        // The time is the start for some apps and the end for others.
        let latest = Utc::now() - TimeDelta::milliseconds(length);
        let (id, started) = match times.get(place) {
            Some(time) => (
                play_id(caller.rights.account, *song, *time),
                chrono::DateTime::from_timestamp_millis(*time).map(|at| at.min(latest)),
            ),
            None => (Some(Uuid::now_v7()), Some(latest)),
        };
        let (Some(id), Some(started)) = (id, started) else {
            return Err(Refusal::Invalid("A time is not valid."));
        };
        match session
            .played(pool, id, (*song, *file), started, length)
            .await?
        {
            Ok(()) => {}
            Err("too_old") => {
                return Err(Refusal::Invalid("Heya counts plays of the last 30 days."));
            }
            Err("not_found") => return Err(Refusal::Missing),
            Err(_) => return Err(Refusal::Invalid("The play is not valid.")),
        }
    }
    Ok(Node::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_play_sent_twice_has_one_id() {
        let (account, song) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let id = play_id(account, song, 1_766_500_000_000).unwrap();
        assert_eq!(id.get_version_num(), 7);
        assert_eq!(play_id(account, song, 1_766_500_000_000), Some(id));
        assert_ne!(play_id(account, song, 1_766_500_000_001), Some(id));
        assert_ne!(play_id(song, account, 1_766_500_000_000), Some(id));
        assert_eq!(play_id(account, song, -1), None);
        assert_eq!(play_id(account, song, i64::MAX), None);
    }
}
