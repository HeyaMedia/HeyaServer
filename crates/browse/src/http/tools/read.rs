//! Reading titles, playlists and the own statistics.

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    Answer, Caller, Change, Entry, Found, Outcome, Refusal, rows,
    rows::{Titles, shelf},
    rows_wanted, schema,
};
use crate::http::{
    apps::playlists::{self as lists, Playlist},
    client,
};

pub(super) const TITLE: Entry = Entry {
    name: "get_title",
    title: "Read a title",
    description: "Read one song, album, artist, film, show, season or episode, with what it \
        holds: the songs of an album, the albums of an artist, the seasons of a show, the \
        episodes of a season.",
    input: schema::<Title>,
    needs: Change::None,
    history: false,
    history_fields: &[],
};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Title {
    id: Uuid,
}

/// A description is cut here, at a word.
const DESCRIPTION: usize = 1200;

fn cut(text: &str) -> &str {
    match text.char_indices().nth(DESCRIPTION) {
        None => text,
        Some((end, _)) => text[..end]
            .rsplit_once(' ')
            .map_or(&text[..end], |(head, _)| head),
    }
}

pub(super) async fn title(pool: &PgPool, caller: &Caller, asked: Title) -> Outcome {
    let page = client::browse::page_of(
        &caller.session,
        pool,
        json!({"view": "detail", "id": asked.id}),
    )
    .await?;
    let titles = Titles::of(&page);
    let (mut rows, mut found) = titles.rows([asked.id], caller.history);
    let (Some(mut value), Some(item)) = (rows.pop(), titles.get(asked.id)) else {
        return Err(Refusal::missing("There is no title with this ID."));
    };
    if let Some(text) = item["overview"].as_str() {
        value["description"] = cut(text).into();
    }
    if let Some(cast) = item["details"]["cast"].as_array() {
        let names: Vec<&Value> = cast.iter().map(|one| &one["name"]).take(10).collect();
        if !names.is_empty() {
            value["cast"] = json!(names);
        }
    }
    let inside = shelf(&page, "children");
    if !inside.is_empty() {
        let (mut rows, mut titles) =
            titles.rows(inside.iter().copied().take(super::MOST), caller.history);
        if titles.iter().any(|title| title.kind == "song") {
            let songs: Vec<Uuid> = titles.iter().map(|title| title.id).collect();
            rows::with_sounds(&mut rows, &rows::sounds(pool, &songs).await?);
        }
        // An artist with more albums than one page has the rest on the next.
        value["holds"] = json!(rows);
        value["holds_more"] = (inside.len() > super::MOST || !page["next_offset"].is_null()).into();
        found.append(&mut titles);
    }
    Ok(Answer {
        value,
        found,
        proposal: None,
    })
}

pub(super) const PLAYLISTS: Entry = Entry {
    name: "list_playlists",
    title: "Playlists",
    description: "List the person's playlists with their IDs, also those of others that were shared \
        with the person.",
    input: schema::<Playlists>,
    needs: Change::None,
    history: false,
    history_fields: &[],
};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Playlists {
    /// Words of the name.
    name: Option<String>,
    /// How many playlists to pass over, for the next page.
    offset: Option<u32>,
}

pub(super) async fn playlists(pool: &PgPool, caller: &Caller, asked: Playlists) -> Outcome {
    let mut all = lists::find(pool, &caller.session, None).await?;
    if let Some(name) = asked.name.map(|name| name.trim().to_lowercase()) {
        all.retain(|list| list.name.to_lowercase().contains(&name));
    }
    let total = all.len();
    let shown: Vec<&Playlist> = all
        .iter()
        .skip(asked.offset.unwrap_or_default() as usize)
        .take(super::MOST)
        .collect();
    let rows: Vec<Value> = shown.iter().map(|list| described(list)).collect();
    Ok(Answer {
        value: json!({"total": total, "shown": rows.len(), "playlists": rows}),
        found: shown.iter().map(|list| found(list.id)).collect(),
        proposal: None,
    })
}

fn described(list: &Playlist) -> Value {
    let mut row = json!({"id": list.id, "name": list.name});
    if let Some(text) = &list.description {
        row["description"] = cut(text).into();
    }
    if list.smart {
        row["picked_by_rules"] = true.into();
    }
    if !list.may_change {
        row["listen_only"] = true.into();
    }
    row
}

pub(super) fn found(id: Uuid) -> Found {
    Found {
        kind: "playlist",
        id,
    }
}

/// A playlist of the account.
pub(super) async fn own(pool: &PgPool, caller: &Caller, id: Uuid) -> Result<Playlist, Refusal> {
    lists::find(pool, &caller.session, Some(id))
        .await?
        .pop()
        .ok_or_else(|| Refusal::missing("The person has no playlist with this ID."))
}

pub(super) const PLAYLIST: Entry = Entry {
    name: "get_playlist",
    title: "Read a playlist",
    description: "Read the songs of one of the person's playlists in their order.",
    input: schema::<OnePlaylist>,
    needs: Change::None,
    history: false,
    history_fields: &[],
};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct OnePlaylist {
    playlist_id: Uuid,
    /// Songs in the answer, 1 to 50. Null gives 50.
    limit: Option<u32>,
    /// How many songs to pass over, for the next page.
    offset: Option<u32>,
}

pub(super) async fn playlist(pool: &PgPool, caller: &Caller, asked: OnePlaylist) -> Outcome {
    let list = own(pool, caller, asked.playlist_id).await?;
    let ids = lists::songs_of(pool, &caller.session, &list).await?;
    let sum = lists::sum(pool, &caller.session, &ids).await?;
    let shown: Vec<Uuid> = ids
        .into_iter()
        .skip(asked.offset.unwrap_or_default() as usize)
        .take(rows_wanted(asked.limit, super::MOST))
        .collect();
    let (mut songs, mut titles) = rows::songs(pool, caller, &shown).await?;
    rows::with_sounds(&mut songs, &rows::sounds(pool, &shown).await?);
    let mut value = described(&list);
    value["total"] = sum.count.into();
    value["seconds"] = (sum.duration_ms / 1000).into();
    value["songs"] = songs.into();
    titles.insert(0, found(list.id));
    Ok(Answer {
        value,
        found: titles,
        proposal: None,
    })
}

pub(super) const STATISTICS: Entry = Entry {
    name: "my_statistics",
    title: "Own statistics",
    description: "Read what the person played: how much of each kind, and the songs, albums, \
        artists, films and shows with the most plays.",
    input: schema::<Statistics>,
    needs: Change::None,
    history: true,
    history_fields: &[],
};

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Played {
    Music,
    Films,
    Shows,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Statistics {
    /// The last days up to today, 1 to 3650. Not with `year`. Null for both is everything.
    days: Option<i32>,
    /// One whole year.
    year: Option<i32>,
    /// Only this kind.
    of: Option<Played>,
}

pub(super) async fn statistics(pool: &PgPool, caller: &Caller, asked: Statistics) -> Outcome {
    if asked.days.is_some() && asked.year.is_some() {
        return Err(Refusal::arguments("Give days or year, not both."));
    }
    let group = asked.of.map(|of| match of {
        Played::Music => "music",
        Played::Films => "movies",
        Played::Shows => "tv",
    });
    let stats = client::browse::stats_of(
        &caller.session,
        pool,
        json!({"days": asked.days, "year": asked.year, "group": group, "part": "numbers"}),
    )
    .await?;
    let minutes = |value: &Value| value["played_ms"].as_i64().unwrap_or_default() / 60_000;
    let list = |name: &str| stats[name].as_array().cloned().unwrap_or_default();
    let totals: Vec<Value> = list("totals")
        .iter()
        .map(|one| {
            json!({"of": one["group"], "plays": one["plays"], "minutes": minutes(one),
                "different_titles": one["titles"]})
        })
        .collect();
    let mut found = Vec::new();
    let top: Vec<Value> = list("top")
        .iter()
        .take(super::MOST)
        .map(|one| {
            let browse = one["kind"].as_str().unwrap_or_default();
            // Statistics have one kind for all series.
            let kind = match browse {
                "series" => Some("show"),
                other => rows::kind(other),
            };
            if let Some((kind, id)) = kind.zip(rows::id(&one["id"])) {
                found.push(Found { kind, id });
            }
            let mut row = json!({"kind": kind.unwrap_or(browse), "title": one["title"],
                "plays": one["plays"], "minutes": minutes(one)});
            for (name, value) in [("id", &one["id"]), ("artist", &one["artist_title"])] {
                if !value.is_null() {
                    row[name] = value.clone();
                }
            }
            row
        })
        .collect();
    Ok(Answer {
        value: json!({"first_play": stats["since"], "totals": totals, "most_played": top,
            "days_in_a_row": stats["streak"]}),
        found,
        proposal: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_description_ends_at_a_word() {
        assert_eq!(cut("short"), "short");
        let long = "ærø ".repeat(DESCRIPTION);
        let text = cut(&long);
        assert!(text.chars().count() <= DESCRIPTION && text.ends_with('ø'));
    }
}
