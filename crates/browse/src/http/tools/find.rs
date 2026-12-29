//! Finding titles.

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    Answer, Caller, Change, Entry, Outcome, Refusal, rows,
    rows::{Sound, Titles, shelf},
    rows_wanted, schema,
};
use crate::http::{client, sonic};

pub(super) const SEARCH: Entry = Entry {
    name: "search",
    title: "Search",
    description: "Find titles by name or find films and shows by what happens in the story. \
        Pass a remembered scene as described, without guessing the name. For songs of a kind, such as \
        a genre or a mood, use find_songs.",
    input: schema::<Search>,
    needs: Change::None,
    history: false,
    history_fields: &[],
};

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Named {
    Song,
    Album,
    Artist,
    Film,
    Show,
    Episode,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Search {
    /// A name or a description of a film or show. An artist and a title together also work.
    query: String,
    /// Only titles of this kind. Null looks for all kinds.
    kind: Option<Named>,
    /// Results of each kind, 1 to 50. Null gives 8.
    limit: Option<u32>,
}

pub(super) async fn search(pool: &PgPool, caller: &Caller, asked: Search) -> Outcome {
    if asked.query.trim().is_empty() {
        return Err(Refusal::arguments("query is empty."));
    }
    let most = rows_wanted(asked.limit, 8);
    let (group, shelves): (_, &[&str]) = match asked.kind {
        Some(Named::Song) => (Some("songs"), &["results"]),
        Some(Named::Album) => (Some("albums"), &["results"]),
        Some(Named::Artist) => (Some("music"), &["results"]),
        Some(Named::Film) => (Some("movies"), &["results"]),
        Some(Named::Show) => (Some("tv"), &["results"]),
        Some(Named::Episode) => (Some("episodes"), &["results"]),
        None => (
            None,
            &[
                "top", "track", "album", "artist", "movie", "tv", "anime", "episode",
            ],
        ),
    };
    let page = client::browse::page_of(
        &caller.session,
        pool,
        json!({"view": "search", "q": asked.query.trim(), "group": group, "limit": most}),
    )
    .await?;
    let titles = Titles::of(&page);
    let mut ids: Vec<Uuid> = Vec::new();
    for name in shelves {
        for id in shelf(&page, name).into_iter().take(most) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    let (mut rows, mut found) = titles.rows(ids, caller.history);
    rows.truncate(super::MOST);
    found.truncate(super::MOST);
    Ok(Answer {
        value: json!({"shown": rows.len(), "results": rows}),
        found,
        proposal: None,
    })
}

pub(super) const SONGS: Entry = Entry {
    name: "find_songs",
    title: "Find songs",
    description: "Find songs by genre, year, mood, tempo, energy, length or a description of the \
        sound. All given values must fit. Each song comes with its length in seconds, its energy \
        from 0 (very calm) to 100 (very hard), its tempo in BPM and its musical key, each where \
        the music analysis has run. A measured tempo can be half or two thirds of what people \
        count, so prefer energy for how calm or hard a song is. For a playlist that changes over \
        time, call it once for each part with another range of energy. If a genre gives nothing, \
        look at list_genres. At most 500 songs are drawn before energy and tempo are looked at, \
        by chance for the order `random`.",
    input: schema::<Songs>,
    needs: Change::None,
    history: false,
    history_fields: &["not_played_days", "most_played"],
};

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Mood {
    Relaxed,
    Happy,
    Sad,
    Aggressive,
    Party,
    Acoustic,
    Electronic,
    Instrumental,
}

impl Mood {
    fn id(self) -> &'static str {
        match self {
            Self::Relaxed => "relaxed",
            Self::Happy => "happy",
            Self::Sad => "sad",
            Self::Aggressive => "aggressive",
            Self::Party => "party",
            Self::Acoustic => "acoustic",
            Self::Electronic => "electronic",
            Self::Instrumental => "instrumental",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SongOrder {
    Random,
    CalmFirst,
    CalmLast,
    NewestRelease,
    NewestInLibrary,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Songs {
    /// One genre by its exact name, such as `trance` or `hip hop`.
    genre: Option<String>,
    /// The first release year.
    year_from: Option<i32>,
    /// The last release year.
    year_to: Option<i32>,
    mood: Option<Mood>,
    /// The slowest tempo in BPM. Leaves out songs without a known tempo.
    tempo_from: Option<i32>,
    /// The fastest tempo in BPM. Leaves out songs without a known tempo.
    tempo_to: Option<i32>,
    /// The least energy, 0 to 100.
    energy_from: Option<i32>,
    /// The most energy, 0 to 100.
    energy_to: Option<i32>,
    /// The shortest length in minutes.
    minutes_from: Option<i32>,
    /// The longest length in minutes.
    minutes_to: Option<i32>,
    /// The sound in a few English words, such as `dreamy piano without vocals`.
    sound: Option<String>,
    /// Words of the title, album or artist.
    words: Option<String>,
    /// True for loved songs only.
    loved: Option<bool>,
    /// Only songs that were not played for this many days.
    not_played_days: Option<i32>,
    /// True for the most played songs first, in place of `order`.
    most_played: Option<bool>,
    /// Null is `random`, or the closest first with `sound`.
    order: Option<SongOrder>,
    /// Songs in the answer, 1 to 50. Null gives 25.
    limit: Option<u32>,
    /// How many songs to pass over, for the next page. The order `random` stays the same for a day.
    offset: Option<u32>,
}

impl Songs {
    /// The same wishes as the rules of a smart playlist.
    fn rules(&self) -> Value {
        let mut rules = Vec::new();
        let mut range = |field: &str, from: Option<i32>, to: Option<i32>| {
            if from.is_some() || to.is_some() {
                rules.push(json!({"field": field, "from": from, "to": to}));
            }
        };
        range("year", self.year_from, self.year_to);
        range("length", self.minutes_from, self.minutes_to);
        let mut text = |field: &str, text: Option<&str>| {
            if let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) {
                rules.push(json!({"field": field, "text": text}));
            }
        };
        text("genre", self.genre.as_deref());
        text("mood", self.mood.map(Mood::id));
        text("describe", self.sound.as_deref());
        text("text", self.words.as_deref());
        if let Some(loved) = self.loved {
            rules.push(json!({"field": "loved", "not": !loved}));
        }
        if let Some(days) = self.not_played_days {
            rules.push(json!({"field": "played", "not": true, "days": days}));
        }
        let described = rules.iter().any(|rule| rule["field"] == "describe");
        let sort = match self.order {
            _ if self.most_played == Some(true) => "plays",
            Some(SongOrder::NewestRelease) => "year",
            Some(SongOrder::NewestInLibrary) => "added",
            None if described => "closest",
            _ => "random",
        };
        json!({"rules": rules, "sort": sort, "limit": 500})
    }
}

pub(super) async fn songs(pool: &PgPool, caller: &Caller, asked: Songs) -> Outcome {
    for (name, from, to, most) in [
        ("year", asked.year_from, asked.year_to, 3000),
        ("tempo", asked.tempo_from, asked.tempo_to, 1000),
        ("energy", asked.energy_from, asked.energy_to, 100),
        ("minutes", asked.minutes_from, asked.minutes_to, 100_000),
    ] {
        let outside = [from, to]
            .into_iter()
            .flatten()
            .any(|n| !(0..=most).contains(&n));
        if outside || from.zip(to).is_some_and(|(from, to)| from > to) {
            return Err(Refusal::arguments(format!(
                "{name}_from and {name}_to must be from 0 to {most}, and {name}_from not above {name}_to."
            )));
        }
    }
    if asked
        .not_played_days
        .is_some_and(|days| !(1..=3650).contains(&days))
    {
        return Err(Refusal::arguments(
            "not_played_days must be from 1 to 3650.",
        ));
    }
    let too_long = |text: &Option<String>| text.as_ref().is_some_and(|text| text.len() > 200);
    if too_long(&asked.genre) || too_long(&asked.sound) || too_long(&asked.words) {
        return Err(Refusal::arguments(
            "genre, sound and words take at most 200 characters.",
        ));
    }
    let mut ids = client::songs_by_rules(&caller.session, pool, &asked.rules()).await?;
    let drawn = ids.len();
    let ordered = matches!(
        asked.order,
        Some(SongOrder::CalmFirst | SongOrder::CalmLast)
    ) && asked.most_played != Some(true);
    let ranged = asked.energy_from.is_some() || asked.energy_to.is_some();
    let timed = asked.tempo_from.is_some() || asked.tempo_to.is_some();
    let mut sounds = HashMap::new();
    if ordered || ranged || timed {
        sounds = rows::sounds(pool, &ids).await?;
        let energy = |id: &Uuid| sounds.get(id).and_then(|sound: &Sound| sound.energy);
        if ranged {
            let range = asked.energy_from.unwrap_or(0)..=asked.energy_to.unwrap_or(100);
            ids.retain(|id| energy(id).is_some_and(|energy| range.contains(&energy)));
        }
        if timed {
            let range = asked.tempo_from.unwrap_or(0)..=asked.tempo_to.unwrap_or(1000);
            let tempo = |id: &Uuid| sounds.get(id).and_then(|sound| sound.tempo);
            ids.retain(|id| tempo(id).is_some_and(|tempo| range.contains(&tempo)));
        }
        if ordered {
            ids.retain(|id| energy(id).is_some());
            ids.sort_by_key(energy);
            if asked.order == Some(SongOrder::CalmLast) {
                ids.reverse();
            }
        }
    }
    let total = ids.len();
    let skipped = asked.offset.unwrap_or_default() as usize;
    let ids: Vec<Uuid> = ids
        .into_iter()
        .skip(skipped)
        .take(rows_wanted(asked.limit, 25))
        .collect();
    if sounds.is_empty() {
        sounds = rows::sounds(pool, &ids).await?;
    }
    let (mut songs, found) = rows::songs(pool, caller, &ids).await?;
    rows::with_sounds(&mut songs, &sounds);
    let mut value = json!({"total": total, "shown": songs.len(), "songs": songs});
    // The rules stop at 500 songs, so more can fit.
    if drawn >= 500 {
        value["more_in_library"] = true.into();
    }
    Ok(Answer {
        value,
        found,
        proposal: None,
    })
}

pub(super) const SIMILAR: Entry = Entry {
    name: "similar_music",
    title: "Similar music",
    description: "Find what sounds like a song, an album or an artist: songs for a song, albums \
        for an album, artists for an artist. The closest comes first.",
    input: schema::<Similar>,
    needs: Change::None,
    history: false,
    history_fields: &[],
};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Similar {
    /// The ID of a song, an album or an artist.
    id: Uuid,
    /// Results, 1 to 50. Null gives 20.
    limit: Option<u32>,
}

pub(super) async fn similar(pool: &PgPool, caller: &Caller, asked: Similar) -> Outcome {
    let mut ids = sonic::similar_to(pool, caller.session.user, asked.id).await?;
    ids.truncate(rows_wanted(asked.limit, 20));
    let page = resolved(pool, caller, &ids).await?;
    let (mut rows, found) = Titles::of(&page).rows(ids.iter().copied(), caller.history);
    if found.iter().any(|title| title.kind == "song") {
        rows::with_sounds(&mut rows, &rows::sounds(pool, &ids).await?);
    }
    Ok(Answer {
        value: json!({"shown": rows.len(), "results": rows}),
        found,
        proposal: None,
    })
}

/// These titles as a page of the browse API.
async fn resolved(pool: &PgPool, caller: &Caller, ids: &[Uuid]) -> Result<Value, Refusal> {
    let listed = client::listed_songs(pool, caller.session.user, ids.to_vec()).await?;
    Ok(json!({ "items": listed.items }))
}

pub(super) const GENRES: Entry = Entry {
    name: "list_genres",
    title: "Genres",
    description: "List the genres of the library by how many titles they have, the largest first. \
        find_songs and find_films_and_shows take these names.",
    input: schema::<Genres>,
    needs: Change::None,
    history: false,
    history_fields: &[],
};

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Shelf {
    Songs,
    Films,
    Shows,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Genres {
    of: Shelf,
    /// How many genres to pass over, for the next page. Null gives the first 50.
    offset: Option<u32>,
}

pub(super) async fn genres(pool: &PgPool, caller: &Caller, asked: Genres) -> Outcome {
    let group = match asked.of {
        Shelf::Songs => "songs",
        Shelf::Films => "movies",
        Shelf::Shows => "tv",
    };
    let offset = asked.offset.unwrap_or_default();
    let page = client::browse::page_of(
        &caller.session,
        pool,
        json!({"view": "facets", "group": group, "field": "genre", "sort": "count",
            "limit": super::MOST, "offset": offset}),
    )
    .await?;
    let genres: Vec<Value> = page["values"]
        .as_array()
        .into_iter()
        .flatten()
        .take(super::MOST)
        .map(|value| json!({"name": value["label"], "titles": value["count"]}))
        .collect();
    let mut value = json!({"shown": genres.len(), "genres": genres});
    if let Some(total) = page["total"].as_i64() {
        value["total"] = total.into();
    }
    Ok(Answer {
        value,
        ..Answer::default()
    })
}

pub(super) const TITLES: Entry = Entry {
    name: "find_films_and_shows",
    title: "Find films and shows",
    description: "Find films and shows by genre, year, rating, length, keyword, and whether the \
        person has watched them. All given values must fit. For a title by its name use search.",
    input: schema::<Films>,
    needs: Change::None,
    history: false,
    history_fields: &["watched"],
};

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Media {
    Films,
    /// Shows that are not anime.
    Shows,
    Anime,
    All,
}

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[expect(
    clippy::enum_variant_names,
    reason = "The tool schema uses watched for both the filter and one of its values."
)]
enum Watched {
    Unwatched,
    InProgress,
    Watched,
}

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum FilmOrder {
    BestRated,
    NewestRelease,
    NewestInLibrary,
    Random,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Films {
    of: Media,
    /// One genre by its exact name, such as `Drama`.
    genre: Option<String>,
    year_from: Option<i32>,
    year_to: Option<i32>,
    /// The lowest rating, 0 to 10.
    rating_from: Option<f32>,
    /// The longest film in minutes.
    minutes_to: Option<i32>,
    /// A theme, such as `time travel`.
    keyword: Option<String>,
    watched: Option<Watched>,
    /// Null is `best_rated`.
    order: Option<FilmOrder>,
    /// Titles in the answer, 1 to 50. Null gives 20.
    limit: Option<u32>,
    /// How many titles to pass over, for the next page.
    offset: Option<u32>,
}

impl Films {
    fn rules(&self) -> Value {
        let mut rules = Vec::new();
        if self.year_from.is_some() || self.year_to.is_some() {
            rules.push(json!({"field": "year", "from": self.year_from, "to": self.year_to}));
        }
        if let Some(rating) = self.rating_from {
            rules.push(json!({"field": "rating", "from": (rating * 10.0).round() as i32}));
        }
        if let Some(minutes) = self.minutes_to {
            rules.push(json!({"field": "length", "to": minutes}));
        }
        let watched = self.watched.map(|watched| match watched {
            Watched::Unwatched => "unwatched",
            Watched::InProgress => "in_progress",
            Watched::Watched => "watched",
        });
        for (field, text) in [
            ("genre", self.genre.as_deref()),
            ("keyword", self.keyword.as_deref()),
            ("watched", watched),
        ] {
            if let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) {
                rules.push(json!({"field": field, "text": text}));
            }
        }
        let media = match self.of {
            Media::Films => "movies",
            Media::Shows => "shows",
            Media::Anime => "anime",
            Media::All => "video",
        };
        let sort = match self.order {
            None | Some(FilmOrder::BestRated) => "rating",
            Some(FilmOrder::NewestRelease) => "year",
            Some(FilmOrder::NewestInLibrary) => "added",
            Some(FilmOrder::Random) => "random",
        };
        json!({"media": media, "rules": rules, "sort": sort})
    }
}

pub(super) async fn titles(pool: &PgPool, caller: &Caller, asked: Films) -> Outcome {
    if asked
        .rating_from
        .is_some_and(|rating| !(0.0..=10.0).contains(&rating))
    {
        return Err(Refusal::arguments("rating_from must be from 0 to 10."));
    }
    let page = client::browse::page_of(
        &caller.session,
        pool,
        json!({"view": "smart", "rules": asked.rules().to_string(),
            "limit": rows_wanted(asked.limit, 20), "offset": asked.offset.unwrap_or_default()}),
    )
    .await?;
    let (rows, found) = Titles::of(&page).rows(shelf(&page, "results"), caller.history);
    Ok(Answer {
        value: json!({"total": page["total"], "shown": rows.len(), "titles": rows}),
        found,
        proposal: None,
    })
}

pub(super) const NEXT_EPISODES: Entry = Entry {
    name: "next_episodes",
    title: "Next episodes",
    description: "List the episode to watch next of each show that the person has started, \
        the last watched show first.",
    input: schema::<NextEpisodes>,
    needs: Change::None,
    history: true,
    history_fields: &[],
};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct NextEpisodes {
    /// Episodes, 1 to 50. Null gives 20.
    limit: Option<u32>,
}

pub(super) async fn next_episodes(pool: &PgPool, caller: &Caller, asked: NextEpisodes) -> Outcome {
    let session = &caller.session;
    let (ids, total) = client::next_episodes(
        pool,
        session.user,
        &session.rights.libraries,
        0,
        rows_wanted(asked.limit, 20) as i64,
    )
    .await?;
    let page = resolved(pool, caller, &ids).await?;
    let (rows, found) = Titles::of(&page).rows(ids, true);
    Ok(Answer {
        value: json!({"total": total, "shown": rows.len(), "episodes": rows}),
        found,
        proposal: None,
    })
}
