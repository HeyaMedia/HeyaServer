//! Making and changing playlists, and loving titles.

use std::collections::HashSet;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    Answer, Caller, Change, Entry, Outcome, Proposal, Refusal, read, rows, rows::Titles, schema,
};
use crate::http::{
    apps::playlists::{self as lists, MOST},
    client, profile, sonic,
};

/// The length of these songs together. A song that is not there refuses the
/// call, because a model that makes up an ID should look it up.
pub(super) async fn checked(
    pool: &PgPool,
    caller: &Caller,
    songs: &[Uuid],
) -> Result<(i64, Vec<super::Found>), Refusal> {
    if songs.is_empty() || songs.len() > MOST {
        return Err(Refusal::arguments(format!("Give 1 to {MOST} song IDs.")));
    }
    let (rows, found) = rows::songs(pool, caller, songs).await?;
    let there: HashSet<Uuid> = found.iter().map(|song| song.id).collect();
    let missing: Vec<String> = songs
        .iter()
        .filter(|id| !there.contains(id))
        .map(Uuid::to_string)
        .collect();
    if !missing.is_empty() {
        return Err(Refusal::missing(format!(
            "{} of the IDs are no songs here: {}. Take IDs only from the answers of other tools.",
            missing.len(),
            missing[..missing.len().min(10)].join(", ")
        )));
    }
    let seconds = rows.iter().filter_map(|row| row["seconds"].as_i64()).sum();
    Ok((seconds, found))
}

fn each_once(songs: Vec<Uuid>) -> Vec<Uuid> {
    let mut seen = HashSet::new();
    songs.into_iter().filter(|id| seen.insert(*id)).collect()
}

pub(super) const CREATE: Entry = Entry {
    name: "create_playlist",
    title: "Create a playlist",
    description: "Make a playlist of these songs. Give them in the order of its course, such as \
        calmer towards the end. Neighbours of about the same energy then change places so that a \
        player can mix them, by tempo and key; you do not have to do that. Take the song IDs from \
        the answers of other tools. The answer says whether it was saved, or is a proposal that the \
        person can save, and how long it is, so that you can check a wish for a length.",
    input: schema::<Create>,
    needs: Change::Propose,
    history: false,
    history_fields: &[],
};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Create {
    /// A short name, at most 120 characters.
    name: String,
    /// 1 to 500 song IDs in the order to play them.
    songs: Vec<Uuid>,
    /// One sentence on what the playlist is, kept as its description.
    description: Option<String>,
    /// True if each song has its fixed place, such as in a countdown or in an album.
    keep_order: Option<bool>,
}

/// How much energy may differ in one part of a playlist. Neighbouring genres,
/// such as trance and hardcore, are about this far from each other.
const PART: i32 = 10;

/// The songs in parts of about equal energy, in their order. A song without a
/// known energy stays where it is.
fn parts(songs: &[Uuid], energy: impl Fn(&Uuid) -> Option<i32>) -> Vec<Vec<Uuid>> {
    let mut parts: Vec<Vec<Uuid>> = Vec::new();
    let mut span: Option<(i32, i32)> = None;
    for song in songs {
        let own = energy(song);
        let wider = span
            .zip(own)
            .map(|((low, high), own)| (low.min(own), high.max(own)))
            .filter(|(low, high)| high - low <= PART);
        match parts.last_mut() {
            Some(part) if wider.is_some() => {
                part.push(*song);
                span = wider;
            }
            _ => {
                parts.push(vec![*song]);
                span = own.map(|own| (own, own));
            }
        }
    }
    parts
}

/// The songs with their course as it is, and in each part so that a player can
/// mix them.
async fn mixable(pool: &PgPool, caller: &Caller, songs: Vec<Uuid>) -> Result<Vec<Uuid>, Refusal> {
    let sounds = rows::sounds(pool, &songs).await?;
    let parts = parts(&songs, |id| sounds.get(id).and_then(|sound| sound.energy));
    Ok(sonic::in_parts(pool, caller.session.user, parts).await?)
}

pub(super) async fn create(pool: &PgPool, caller: &Caller, asked: Create) -> Outcome {
    let name = asked.name.trim().to_owned();
    if name.is_empty() || name.chars().count() > 120 || name.chars().any(char::is_control) {
        return Err(Refusal::arguments("name must have 1 to 120 characters."));
    }
    let why = asked
        .description
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    let mut songs = each_once(asked.songs);
    let (seconds, mut found) = checked(pool, caller, &songs).await?;
    if asked.keep_order != Some(true) {
        songs = mixable(pool, caller, songs).await?;
    }
    let mut value = json!({"name": name, "songs": songs.len(), "seconds": seconds});
    if caller.change != Change::Save {
        value["saved"] = false.into();
        return Ok(Answer {
            value,
            found,
            proposal: Some(Proposal { name, songs, why }),
        });
    }
    let id = profile::new_playlist(pool, caller.session.user, name, &songs, why).await?;
    value["saved"] = true.into();
    value["id"] = json!(id);
    found.insert(0, read::found(id));
    Ok(Answer {
        value,
        found,
        proposal: None,
    })
}

pub(super) const CHANGE: Entry = Entry {
    name: "change_playlist",
    title: "Change a playlist",
    description: "Rename one of the person's playlists, describe it, add songs at its end or take \
        songs out. Songs taken out of a playlist stay in the library. A playlist whose songs are \
        picked by rules can only get a name and a description.",
    input: schema::<ChangeList>,
    needs: Change::Save,
    history: false,
    history_fields: &[],
};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ChangeList {
    playlist_id: Uuid,
    /// The new name.
    name: Option<String>,
    /// The new description. An empty text removes it.
    description: Option<String>,
    /// Song IDs to add at the end. A song that is there already stays where it is.
    add: Option<Vec<Uuid>>,
    /// Song IDs to take out.
    remove: Option<Vec<Uuid>>,
}

pub(super) async fn change(pool: &PgPool, caller: &Caller, asked: ChangeList) -> Outcome {
    let list = read::own(pool, caller, asked.playlist_id).await?;
    changeable(&list)?;
    let add = each_once(asked.add.unwrap_or_default());
    let remove = asked.remove.unwrap_or_default();
    if list.smart && !(add.is_empty() && remove.is_empty()) {
        return Err(picked_by_rules());
    }
    if add.is_empty() && remove.is_empty() && asked.name.is_none() && asked.description.is_none() {
        return Err(Refusal::arguments("Give name, description, add or remove."));
    }
    if !add.is_empty() {
        checked(pool, caller, &add).await?;
    }
    let edit = profile::PlaylistEdit {
        name: asked.name,
        description: asked.description,
        clear: false,
        remove,
        add,
    };
    profile::edit_playlist(pool, caller.session.user, list.id, edit).await?;
    now(pool, caller, list.id).await
}

fn changeable(list: &lists::Playlist) -> Result<(), Refusal> {
    if !list.may_change {
        return Err(Refusal::arguments(
            "This playlist belongs to somebody else, who lets the person listen only.",
        ));
    }
    Ok(())
}

fn picked_by_rules() -> Refusal {
    Refusal::arguments(
        "Rules pick the songs of this playlist, so they cannot be changed one by one.",
    )
}

/// The playlist after a change, without its songs.
async fn now(pool: &PgPool, caller: &Caller, id: Uuid) -> Outcome {
    let list = read::own(pool, caller, id).await?;
    let songs = lists::songs_of(pool, &caller.session, &list).await?;
    let sum = lists::sum(pool, &caller.session, &songs).await?;
    Ok(Answer {
        value: json!({"id": list.id, "name": list.name, "songs": sum.count,
            "seconds": sum.duration_ms / 1000, "saved": true}),
        found: vec![read::found(list.id)],
        proposal: None,
    })
}

pub(super) const ORDER: Entry = Entry {
    name: "order_playlist",
    title: "Order a playlist",
    description: "Put the songs of one of the person's playlists in a new order. Give every song \
        of the playlist once; get_playlist lists them.",
    input: schema::<Order>,
    needs: Change::Save,
    history: false,
    history_fields: &[],
};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Order {
    playlist_id: Uuid,
    /// All song IDs of the playlist in the new order.
    songs: Vec<Uuid>,
}

pub(super) async fn order(pool: &PgPool, caller: &Caller, asked: Order) -> Outcome {
    let list = read::own(pool, caller, asked.playlist_id).await?;
    changeable(&list)?;
    if list.smart {
        return Err(picked_by_rules());
    }
    let there = lists::songs_of(pool, &caller.session, &list).await?;
    let (mut old, mut new) = (there, asked.songs.clone());
    old.sort_unstable();
    new.sort_unstable();
    if old != new {
        return Err(Refusal::arguments(format!(
            "The playlist has {} songs. Give each of them once and no others.",
            old.len()
        )));
    }
    let edit = profile::PlaylistEdit {
        clear: true,
        add: asked.songs,
        ..Default::default()
    };
    profile::edit_playlist(pool, caller.session.user, list.id, edit).await?;
    now(pool, caller, list.id).await
}

pub(super) const LOVE: Entry = Entry {
    name: "set_loved",
    title: "Love a title",
    description: "Mark a song, an album or an artist as loved, or take the mark away.",
    input: schema::<Love>,
    needs: Change::Save,
    history: false,
    history_fields: &[],
};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Love {
    /// The ID of a song, an album or an artist.
    id: Uuid,
    loved: bool,
}

pub(super) async fn love(pool: &PgPool, caller: &Caller, asked: Love) -> Outcome {
    let user = caller.session.user;
    let listed = client::listed_songs(pool, user, vec![asked.id]).await?;
    let page = json!({ "items": listed.items });
    let titles = Titles::of(&page);
    let kind = titles.get(asked.id).and_then(|item| item["kind"].as_str());
    let Some(kind @ ("track" | "album" | "artist")) = kind else {
        return Err(Refusal::missing(
            "There is no song, album or artist with this ID.",
        ));
    };
    profile::set_loved(pool, user, asked.id, kind, asked.loved).await?;
    let (mut rows, found) = titles.rows([asked.id], caller.history);
    let mut value = rows.pop().unwrap_or(Value::Null);
    value["loved"] = asked.loved.into();
    Ok(Answer {
        value,
        found,
        proposal: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_ends_where_the_energy_changes() {
        let songs: Vec<Uuid> = (1..=8).map(Uuid::from_u128).collect();
        let energy = [70, 62, 68, 58, 55, 0, 50, 49];
        let known = |id: &Uuid| {
            let energy = energy[id.as_u128() as usize - 1];
            (energy > 0).then_some(energy)
        };
        let sizes: Vec<_> = parts(&songs, known).iter().map(Vec::len).collect();
        assert_eq!(sizes, [3, 2, 1, 2]);
        assert_eq!(parts(&songs, known).concat(), songs);
        assert!(parts(&[], known).is_empty());
    }
}
