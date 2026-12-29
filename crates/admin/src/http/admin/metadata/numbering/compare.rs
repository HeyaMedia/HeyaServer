//! Which files disagree with their numbers. A title inside the video that
//! names the current episode clears the file. Otherwise that title and the IDs
//! in the info file can each name another episode, and agreeing is strongest.
//! An ID that no stored episode holds is read from the provider's TVDB list,
//! by its title: TVDB numbers episodes differently.
//! The title in the info file is never evidence, because it can be a copy of
//! our own record.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use heya_metadata_client::{
    Client,
    api::{Link, LinkQuery},
};
use regex::Regex;
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use tokio::time::Instant;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use uuid::Uuid;

use crate::metadata::{SeasonList, review_client};

mod load;

pub(super) use load::infos as read_infos;
use load::{Linked, Stored};

/// A title in a comparable form. `part` is the number of "(2)", "Part 2" or
/// "Pt. II".
#[derive(Debug)]
struct Title {
    words: String,
    part: Option<u32>,
    /// Letters and digits before anything was left out.
    letters: usize,
}

impl PartialEq for Title {
    fn eq(&self, other: &Self) -> bool {
        self.words == other.words && self.part == other.part
    }
}

impl Title {
    /// `None` for a title that says nothing, such as "Episode 54".
    fn new(text: &str) -> Option<Self> {
        static PART: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"(?i)[\s,:;\-]*(?:\(\s*(\d{1,2}|iv|v|i{1,3})\s*\)|\(?\s*\b(?:part|pt\.?)\s*(\d{1,2}|one|two|three|four|five|iv|v|i{1,3})\s*\)?)\s*$",
            )
            .expect("valid part pattern")
        });
        let letters = text.chars().filter(|c| c.is_alphanumeric()).count();
        let mut rest = text.trim();
        let mut part = None;
        if let Some(found) = PART.captures(rest)
            && let Some(number) = found.get(1).or_else(|| found.get(2))
        {
            part = match number.as_str().to_ascii_lowercase().as_str() {
                "one" | "i" => Some(1),
                "two" | "ii" => Some(2),
                "three" | "iii" => Some(3),
                "four" | "iv" => Some(4),
                "five" | "v" => Some(5),
                digits => digits.parse().ok(),
            };
            rest = &rest[..found.get(0).map_or(rest.len(), |m| m.start())];
        }
        let folded: String = rest
            .nfkd()
            .filter(|c| !is_combining_mark(*c))
            .flat_map(char::to_lowercase)
            .filter(|c| !matches!(c, '\'' | '’' | '`'))
            .collect::<String>()
            .replace('&', " and ");
        let mut words: Vec<&str> = folded
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect();
        if words.len() > 1 && matches!(words[0], "the" | "a" | "an") {
            words.remove(0);
        }
        let words = words.concat();
        let number = words.strip_prefix("episode").unwrap_or(&words);
        let placeholder =
            number.chars().all(|c| c.is_ascii_digit()) && (number != words || words.is_empty());
        (!placeholder && words != "tba" && words != "tbd").then_some(Self {
            words,
            part,
            letters,
        })
    }

    /// The same title, where a missing part number fits any.
    fn fits(&self, other: &Self) -> bool {
        self.words == other.words
            && (self.part.is_none() || other.part.is_none() || self.part == other.part)
    }
}

/// An episode that a title or an ID can name.
#[derive(Clone)]
pub(super) struct Target {
    /// The episode in the library, when it has one.
    pub id: Option<Uuid>,
    /// Its record in the shared catalog.
    pub record: Option<Uuid>,
    pub season: i32,
    pub number: i32,
    pub title: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Evidence {
    /// The title inside the video and an ID name the same other episode.
    Both,
    /// Only the title inside the video.
    VideoTitle,
    /// Only an ID in the info file.
    Id,
}

impl Evidence {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Both => "both",
            Self::VideoTitle => "video_title",
            Self::Id => "id",
        }
    }
}

/// What the ID of a file says, next to the title in its video.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum IdSays {
    /// The file has no ID that can tell.
    Nothing,
    /// An episode that the file is on.
    Current,
    /// Some other episode.
    Other,
    /// Not read yet.
    Unread,
}

/// A file that disagrees with its number.
#[derive(Clone)]
pub(super) struct Mismatch {
    pub file_id: Uuid,
    pub season: i32,
    /// The numbers of the episodes that the file is on.
    pub numbers: Vec<i32>,
    pub evidence: Evidence,
    /// The episode name inside the video, when it decided.
    pub says: Option<String>,
    /// Empty when the evidence does not settle on episodes.
    pub proposed: Vec<Target>,
    id: IdSays,
    series: Uuid,
    /// The TVDB ID to read from the provider's list.
    tvdb: Option<String>,
}

/// "episode 4", "episodes 4 and 5" or "season 2, episode 3".
fn episodes(season: i32, home: i32, numbers: &[i32]) -> String {
    let numbers = numbers
        .iter()
        .map(i32::to_string)
        .collect::<Vec<_>>()
        .join(" and ");
    let noun = if numbers.contains(" and ") {
        "episodes"
    } else {
        "episode"
    };
    if season == home {
        format!("{noun} {numbers}")
    } else {
        format!("season {season}, {noun} {numbers}")
    }
}

/// What a disagreement says, for a client that writes the sentence itself.
#[derive(Serialize, JsonSchema)]
pub(super) struct Disagreement {
    /// `both`, `video_title` or `id`.
    evidence: &'static str,
    season: i32,
    /// The numbers of the episodes that the file is on.
    episodes: Vec<i32>,
    /// The title inside the video, when it decided.
    video_title: Option<String>,
    /// The episodes that the evidence names. Empty when it does not point to
    /// one place.
    named: Vec<NamedEpisode>,
    /// What the ID says next to a title in the video: `current` for the episode
    /// that the file is on, `unconfirmed`, or `unread`. Null when the ID itself
    /// is the evidence.
    id_says: Option<&'static str>,
}

#[derive(Serialize, JsonSchema)]
struct NamedEpisode {
    season: i32,
    number: i32,
    title: String,
}

impl Mismatch {
    pub(super) fn say(&self) -> Disagreement {
        Disagreement {
            evidence: self.evidence.name(),
            season: self.season,
            episodes: self.numbers.clone(),
            video_title: self.says.clone(),
            named: self
                .proposed
                .iter()
                .map(|target| NamedEpisode {
                    season: target.season,
                    number: target.number,
                    title: target.title.clone(),
                })
                .collect(),
            id_says: (self.evidence == Evidence::VideoTitle || self.proposed.is_empty()).then_some(
                match self.id {
                    IdSays::Nothing | IdSays::Other => "unconfirmed",
                    IdSays::Current => "current",
                    IdSays::Unread => "unread",
                },
            ),
        }
    }

    pub(super) fn sentence(&self) -> String {
        let current = episodes(self.season, self.season, &self.numbers);
        let named = self.proposed.first().map(|first| {
            let numbers: Vec<_> = self.proposed.iter().map(|t| t.number).collect();
            let titles: Vec<_> = self
                .proposed
                .iter()
                .map(|t| format!("\"{}\"", t.title))
                .collect();
            let verb = if self.numbers.len() > 1 { "are" } else { "is" };
            format!(
                "{current} {verb} {}, {}",
                episodes(first.season, self.season, &numbers),
                titles.join(" and ")
            )
        });
        let says = self.says.as_deref().unwrap_or_default();
        let id = match self.id {
            IdSays::Nothing | IdSays::Other => " The ID does not confirm it.".to_owned(),
            IdSays::Current => format!(" The ID says {current}."),
            IdSays::Unread => String::new(),
        };
        match (self.evidence, named) {
            (Evidence::Both, Some(named)) => {
                format!("The title in the video and the ID both say that {named}.")
            }
            (Evidence::VideoTitle, Some(named)) => {
                format!("The title in the video says that {named}.{id}")
            }
            (Evidence::Id, Some(named)) => format!("Only the ID says that {named}."),
            (_, None) => format!(
                "The title in the video of {current} says \"{says}\", which does not point to one \
                 episode.{id}"
            ),
        }
    }
}

#[test]
fn a_disagreement_gives_the_parts_of_its_sentence() {
    let target = |number| Target {
        id: None,
        record: None,
        season: 2,
        number,
        title: format!("Part {number}"),
    };
    let mut file = Mismatch {
        file_id: Uuid::nil(),
        season: 1,
        numbers: vec![4],
        evidence: Evidence::Both,
        says: Some("Part 5".into()),
        proposed: vec![target(5), target(6)],
        id: IdSays::Other,
        series: Uuid::nil(),
        tvdb: None,
    };
    let said = |file: &Mismatch| (file.sentence(), serde_json::json!(file.say()));
    let (text, say) = said(&file);
    assert_eq!(
        text,
        "The title in the video and the ID both say that episode 4 is season 2, episodes 5 and 6, \
         \"Part 5\" and \"Part 6\"."
    );
    assert_eq!(
        say,
        serde_json::json!({"evidence":"both","season":1,"episodes":[4],"video_title":"Part 5",
            "named":[{"season":2,"number":5,"title":"Part 5"},{"season":2,"number":6,"title":"Part 6"}],
            "id_says":null})
    );
    file.evidence = Evidence::VideoTitle;
    file.id = IdSays::Current;
    let (text, say) = said(&file);
    assert!(text.ends_with(" The ID says episode 4."), "{text}");
    assert_eq!(say["id_says"], "current");
    file.proposed.clear();
    file.id = IdSays::Nothing;
    let (text, say) = said(&file);
    assert!(text.ends_with(" The ID does not confirm it."), "{text}");
    assert_eq!(say["named"], serde_json::json!([]));
    assert_eq!(say["id_says"], "unconfirmed");
}

/// The disagreements by season.
pub(super) type Disagreements = BTreeMap<Uuid, Vec<Mismatch>>;

#[derive(Default)]
pub(super) struct Comparison {
    pub seasons: Disagreements,
    /// Every TVDB list that was needed has been read.
    pub complete: bool,
}

struct Named {
    target: Target,
    titles: Vec<Title>,
    /// Episodes with files come first among equals.
    available: bool,
}

/// The episodes of one series, from the library and the provider's lists.
#[derive(Default)]
struct Series {
    episodes: Vec<Named>,
}

impl Series {
    fn add_lists(&mut self, lists: &[SeasonList]) {
        let mut slots: HashMap<(i32, i32), usize> = HashMap::new();
        for (index, episode) in self.episodes.iter().enumerate() {
            let slot = (episode.target.season, episode.target.number);
            if episode.available || !slots.contains_key(&slot) {
                slots.insert(slot, index);
            }
        }
        for list in lists {
            for listed in &list.episodes {
                let Some(title) = listed.title.as_deref() else {
                    continue;
                };
                let Some(key) = Title::new(title) else {
                    continue;
                };
                if let Some(&index) = slots.get(&(list.number, listed.number)) {
                    let known = &mut self.episodes[index];
                    // "Episode 4" gives way to the listed title.
                    if Title::new(&known.target.title).is_none() {
                        known.target.title = title.to_owned();
                        known.target.record = known.target.record.or(listed.id);
                        known.titles.push(key);
                    }
                } else if !self
                    .episodes
                    .iter()
                    .any(|named| named.titles.contains(&key))
                {
                    self.episodes.push(Named {
                        target: Target {
                            id: None,
                            record: listed.id,
                            season: list.number,
                            number: listed.number,
                            title: title.to_owned(),
                        },
                        titles: vec![key],
                        available: false,
                    });
                }
            }
        }
    }

    /// Episodes of this title. An exact part number wins over a missing one.
    fn titled(&self, title: &Title) -> Vec<&Named> {
        let found: Vec<_> = self
            .episodes
            .iter()
            .filter(|named| named.titles.contains(title))
            .collect();
        if !found.is_empty() {
            return found;
        }
        let near: Vec<_> = self
            .episodes
            .iter()
            .filter(|named| named.titles.iter().any(|t| t.fits(title)))
            .collect();
        if near.len() == 1 { near } else { Vec::new() }
    }
}

/// The episode name in the title inside a video: without the show and episode
/// code before it and the quality words after it.
fn episode_name(tag: &str) -> String {
    static CODE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^.*?s\d{1,4}[ ._]?e\d{1,4}(-?e\d{1,4})*").expect("valid code pattern")
    });
    static QUALITY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)[\s._\[(\-]*\b((480|576|720|1080|2160)[pi]|webrip|web[-. ]?dl|blu-?ray|hdtv|dvdrip|bdrip|[xh][. ]?26[45]|hevc)\b.*$",
        )
        .expect("valid quality pattern")
    });
    static NOTES: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\[[^\]]*\]|\((19|20)\d\d\)").expect("valid note pattern"));
    let rest = CODE.replace(tag, "");
    let rest = QUALITY.replace(&rest, "");
    let mut rest = NOTES.replace_all(&rest, "").into_owned();
    if !rest.trim().contains(' ') {
        rest = rest.replace(['.', '_'], " ");
    }
    rest.trim_matches(|c: char| c.is_whitespace() || "-–_.:".contains(c))
        .to_owned()
}

/// What the video's episode name can be: the whole of it, the parts of
/// "A / B", and the pieces around a dash.
fn readings(name: &str) -> (Option<Title>, Vec<Option<Title>>, Vec<Title>) {
    let slashed: Vec<_> = name.split('/').map(str::trim).collect();
    let dashed: Vec<_> = name.split([' ']).collect();
    let whole = Title::new(name);
    let parts = if slashed.len() > 1 {
        slashed.into_iter().map(Title::new).collect()
    } else {
        Vec::new()
    };
    let pieces = if dashed.iter().any(|word| matches!(*word, "-" | "–")) {
        name.replace(" – ", " - ")
            .split(" - ")
            .filter_map(Title::new)
            .collect()
    } else {
        Vec::new()
    };
    (whole, parts, pieces)
}

/// The video names one of these episodes.
fn names_one_of(name: &str, current: &[&Title]) -> bool {
    let (whole, parts, pieces) = readings(name);
    whole
        .iter()
        .chain(parts.iter().flatten())
        .chain(&pieces)
        .any(|reading| current.iter().any(|own| own.fits(reading)))
}

/// A title that can identify an episode: not generic, very short or the
/// show's name.
fn telling(title: &Title, show: Option<&Title>) -> bool {
    let chapter = |prefix: &str| {
        title
            .words
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit()))
    };
    title.letters >= 5
        && !chapter("chapter")
        && !chapter("part")
        && show.is_none_or(|show| show.words != title.words)
}

/// The other episodes that the video's name points to: `None` when it names no
/// episode of the series, empty when it does not point to one place.
fn video_target(series: &Series, show: Option<&Title>, name: &str) -> Option<Vec<Target>> {
    let (whole, parts, pieces) = readings(name);
    let find = |title: &Title| -> Vec<&Named> {
        if telling(title, show) {
            series.titled(title)
        } else {
            Vec::new()
        }
    };
    let found = whole.as_ref().map(find).unwrap_or_default();
    let groups: Vec<Vec<&Named>> = if !found.is_empty() {
        vec![found]
    } else {
        let split: Vec<_> = parts
            .iter()
            .map(|part| part.as_ref().map(find).unwrap_or_default())
            .collect();
        if split.iter().any(|group| !group.is_empty()) {
            split
        } else {
            let around: Vec<&Named> = pieces.iter().flat_map(&find).collect();
            if around.is_empty() {
                return None;
            }
            vec![around]
        }
    };
    let slot = |n: &Named| (n.target.season, n.target.number);
    let mut proposed = Vec::new();
    for group in &groups {
        // A title of several episodes settles nothing.
        let Some(first) = group.first().copied() else {
            return Some(Vec::new());
        };
        if group.iter().any(|n| slot(n) != slot(first)) {
            return Some(Vec::new());
        }
        let best = group.iter().max_by_key(|n| n.available).unwrap_or(&first);
        proposed.push(best.target.clone());
    }
    proposed.sort_by_key(|t| (t.season, t.number));
    proposed.dedup_by_key(|t| (t.season, t.number));
    Some(if proposed.len() == groups.len() {
        proposed
    } else {
        Vec::new()
    })
}

/// The provider's season lists of these series, from their saved documents.
async fn lists(pool: &PgPool, series: &[Uuid]) -> sqlx::Result<HashMap<Uuid, Vec<SeasonList>>> {
    let documents: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT t.id,m.document_key FROM entity_specs t JOIN entity_metadata m ON t.kind='series' AND m.entity_id=t.id
         WHERE t.id=ANY($1) AND NOT t.anime AND t.episode_order IS NULL
           AND m.season_order IS NULL AND m.document_key IS NOT NULL",
    )
    .bind(series)
    .fetch_all(pool)
    .await?;
    let mut found = HashMap::new();
    for (id, key) in documents {
        let lists = crate::metadata::document(&key)
            .await
            .ok()
            .and_then(|document| serde_json::from_value(document["season_lists"].clone()).ok());
        if let Some(lists) = lists {
            found.insert(id, lists);
        }
    }
    Ok(found)
}

fn distinct(series: impl Iterator<Item = Uuid>) -> Vec<Uuid> {
    series.collect::<HashSet<_>>().into_iter().collect()
}

fn sits_on(on: &[&Named], target: &Target) -> bool {
    on.iter()
        .any(|named| (named.target.season, named.target.number) == (target.season, target.number))
}

/// A read TVDB list, kept so that every view counts the same.
type Links = Arc<Vec<Link>>;

static LINKS: LazyLock<Mutex<HashMap<Uuid, (Instant, Links)>>> = LazyLock::new(Default::default);
const LINKS_FRESH: Duration = Duration::from_secs(3600);

/// The TVDB episodes of a series. `None` when not all of them were read.
async fn tvdb_links(client: &Client, series: Uuid, until: Instant) -> Option<Links> {
    let cache = || {
        LINKS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    };
    if let Some((at, links)) = cache().get(&series)
        && at.elapsed() < LINKS_FRESH
    {
        return Some(links.clone());
    }
    let mut links = Vec::new();
    let mut offset = 0;
    for _ in 0..50 {
        let query = LinkQuery {
            relation: Some("placement".into()),
            order: Some("tvdb".into()),
            limit: Some(100),
            offset: Some(offset),
            ..Default::default()
        };
        let page = tokio::time::timeout_at(until, client.links(series, &query))
            .await
            .ok()?
            .ok()?;
        links.extend(page.links);
        match page.next {
            Some(next) if next > offset => offset = next,
            _ => {
                let links = Arc::new(links);
                cache().insert(series, (Instant::now(), links.clone()));
                return Some(links);
            }
        }
    }
    None
}

/// The TVDB lists of these series, and whether all of them were read.
async fn provider_links(
    pool: &PgPool,
    series: &[Uuid],
    until: Instant,
) -> sqlx::Result<(HashMap<Uuid, Links>, bool)> {
    let mut found = HashMap::new();
    if series.is_empty() {
        return Ok((found, true));
    }
    let Ok(client) = review_client() else {
        return Ok((found, true));
    };
    let providers: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT entity_id,provider_entity_key FROM entity_metadata
         WHERE entity_id=ANY($1) AND provider_entity_key IS NOT NULL",
    )
    .bind(series)
    .fetch_all(pool)
    .await?;
    let mut complete = true;
    // A few series at a time, to go easy on the metadata service.
    for chunk in providers.chunks(4) {
        let reads = futures_util::future::join_all(
            chunk
                .iter()
                .map(|&(_, provider)| tvdb_links(&client, provider, until)),
        )
        .await;
        for (&(series, _), links) in chunk.iter().zip(reads) {
            match links {
                Some(links) => {
                    found.insert(series, links);
                }
                None => complete = false,
            }
        }
    }
    Ok((found, complete))
}

fn linked_to<'a>(links: &'a [Link], tvdb: &str) -> Option<&'a Link> {
    links.iter().find(|link| {
        link.target
            .as_ref()
            .is_some_and(|target| target.scheme == "tvdb" && target.value == tvdb)
    })
}

/// The episode of the series that a TVDB entry is, by record or title and never
/// by number.
fn same_episode<'a>(series: &'a Series, link: &Link, season: i32) -> Option<&'a Named> {
    let record = link.entity_id.filter(|id| !id.is_nil());
    if let Some(found) = record.and_then(|record| {
        series
            .episodes
            .iter()
            .filter(|named| named.target.record == Some(record))
            .max_by_key(|named| named.available)
    }) {
        return Some(found);
    }
    let found = series.titled(&Title::new(&link.title)?);
    let slot = |n: &Named| (n.target.season, n.target.number);
    let only = found
        .iter()
        .all(|n| Some(slot(n)) == found.first().map(|f| slot(f)));
    let here: Vec<_> = found
        .iter()
        .filter(|n| only || n.target.season == season)
        .copied()
        .collect();
    let one = here
        .iter()
        .all(|n| Some(slot(n)) == here.first().map(|f| slot(f)));
    here.into_iter()
        .max_by_key(|named| named.available)
        .filter(|_| one)
}

/// A file that only the provider's list may doubt.
struct Open {
    file_id: Uuid,
    season_id: Uuid,
    series: Uuid,
    season: i32,
    numbers: Vec<i32>,
    episodes: Vec<Uuid>,
    tvdb: String,
}

/// The disagreements of a library, or of one series. `stored` gets what stored
/// data alone says, before the provider's TVDB lists are read until `until`.
pub(super) async fn mismatches(
    pool: &PgPool,
    library: Uuid,
    series: Option<Uuid>,
    until: Instant,
    stored: &(dyn Fn(&Disagreements) + Sync),
) -> sqlx::Result<Comparison> {
    let Stored {
        mut titled,
        mut tags,
        mut odd,
        infos,
        local,
        holders,
        names,
        vague,
    } = load::read(pool, library, series).await?;
    let mut comparison = Comparison {
        complete: true,
        ..Comparison::default()
    };
    // Most videos name the episode they are on. Those need nothing further.
    titled.retain(|file_id, rows| {
        let Some(tag) = tags.get(file_id) else {
            return false;
        };
        let name = episode_name(tag);
        let current: Vec<Title> = rows.iter().filter_map(|r| Title::new(&r.title)).collect();
        let cleared = names_one_of(&name, &current.iter().collect::<Vec<_>>());
        if cleared {
            odd.remove(file_id);
        }
        !cleared && Title::new(&name).is_some()
    });
    let names: HashMap<Uuid, Title> = names
        .into_iter()
        .filter_map(|(id, name)| Some((id, Title::new(&name)?)))
        .collect();

    let mut all: HashMap<Uuid, Series> = HashMap::new();
    let mut places: HashMap<Uuid, (Uuid, usize)> = HashMap::new();
    for row in local {
        let known = all.entry(row.series).or_default();
        places.insert(row.episode, (row.series, known.episodes.len()));
        known.episodes.push(Named {
            titles: Title::new(&row.title).into_iter().collect(),
            available: row.available,
            target: Target {
                id: Some(row.episode),
                record: row.record,
                season: row.season,
                number: row.number,
                title: row.title,
            },
        });
    }
    // Lists only matter where the library's own titles do not know the name.
    let unknown = distinct(titled.values().filter_map(|rows| {
        let id = rows[0].series;
        let name = episode_name(tags.get(&rows[0].file_id)?);
        video_target(all.get(&id)?, names.get(&id), &name)
            .is_none()
            .then_some(id)
    }));
    for (id, lists) in lists(pool, &unknown).await? {
        if let Some(series) = all.get_mut(&id) {
            series.add_lists(&lists);
        }
    }

    let current = |series: &'_ Series, rows: &[Linked]| -> Vec<usize> {
        let _ = series;
        rows.iter()
            .filter_map(|row| Some(places.get(&row.episode)?.1))
            .collect()
    };
    // The episode that holds one of the IDs of a file in `odd`.
    let held = |file: &Uuid, show: Uuid| -> Option<&Named> {
        let series = all.get(&show)?;
        infos
            .get(file)?
            .ids
            .iter()
            .filter(|(source, value)| *source != "imdb" || !vague.contains(&(show, value.clone())))
            .find_map(|(source, value)| {
                holders
                    .get(&(show, *source, value.clone()))?
                    .iter()
                    .map(|id| &series.episodes[places[id].1])
                    .min_by_key(|n| (!n.available, n.target.season, n.target.number))
            })
    };
    let mut add = |rows: &[Linked], mismatch: Mismatch| {
        comparison
            .seasons
            .entry(rows[0].season_id)
            .or_default()
            .push(mismatch);
    };
    for (file_id, rows) in &titled {
        let (Some(series), Some(tag)) = (all.get(&rows[0].series), tags.remove(file_id)) else {
            continue;
        };
        let on: Vec<&Named> = current(series, rows)
            .into_iter()
            .map(|at| &series.episodes[at])
            .collect();
        let name = episode_name(&tag);
        // A listed title of a current episode clears the file as well.
        let own: Vec<&Title> = on.iter().flat_map(|named| &named.titles).collect();
        if names_one_of(&name, &own) {
            odd.remove(file_id);
            continue;
        }
        let Some(proposed) = video_target(series, names.get(&rows[0].series), &name) else {
            continue;
        };
        let Some(season) = on.first().map(|named| named.target.season) else {
            continue;
        };
        // Another record of the same number is the same episode.
        if !proposed.is_empty() && proposed.iter().all(|target| sits_on(&on, target)) {
            odd.remove(file_id);
            continue;
        }
        let show = rows[0].series;
        let info = infos.get(file_id);
        let tells = info.is_some_and(|info| {
            info.ids
                .iter()
                .any(|(source, value)| *source != "imdb" || !vague.contains(&(show, value.clone())))
        });
        // The TVDB ID speaks for the file. An IMDb ID is often a neighbor's,
        // so it only counts without one.
        let odd_one = odd.remove(file_id).is_some();
        let tvdb = info
            .and_then(|info| info.ids.iter().find(|(source, _)| *source == "tvdb"))
            .map(|(_, value)| value.clone());
        let holder = match &tvdb {
            Some(tvdb) => holders.get(&(show, "tvdb", tvdb.clone())).and_then(|ids| {
                ids.iter()
                    .map(|id| &series.episodes[places[id].1])
                    .min_by_key(|n| {
                        (
                            !sits_on(&on, &n.target),
                            !n.available,
                            n.target.season,
                            n.target.number,
                        )
                    })
            }),
            None => odd_one.then(|| held(file_id, show)).flatten(),
        };
        let mut proposed = proposed;
        let confirmed = holder.is_some_and(|holder| {
            let named = holder
                .titles
                .iter()
                .any(|title| names_one_of(&name, &[title]));
            // The ID picks among several episodes of one title.
            if proposed.is_empty() && named && rows.len() == 1 && !sits_on(&on, &holder.target) {
                proposed = vec![holder.target.clone()];
            }
            proposed.iter().any(|target| {
                named
                    || (target.season, target.number)
                        == (holder.target.season, holder.target.number)
            })
        });
        let id = match holder {
            _ if !tells => IdSays::Nothing,
            Some(holder) if sits_on(&on, &holder.target) => IdSays::Current,
            Some(_) => IdSays::Other,
            None if tvdb.is_some() || odd_one => IdSays::Unread,
            None => IdSays::Current,
        };
        // An ID on a stored episode needs no list.
        let tvdb = tvdb.filter(|_| holder.is_none());
        add(
            rows,
            Mismatch {
                file_id: *file_id,
                season,
                numbers: rows.iter().map(|row| row.number).collect(),
                evidence: if confirmed {
                    Evidence::Both
                } else {
                    Evidence::VideoTitle
                },
                says: Some(name),
                proposed,
                id,
                series: show,
                tvdb,
            },
        );
    }
    let mut open = Vec::new();
    for (file_id, rows) in &odd {
        let Some(series) = all.get(&rows[0].series) else {
            continue;
        };
        let on: Vec<&Named> = current(series, rows)
            .into_iter()
            .map(|at| &series.episodes[at])
            .collect();
        let Some(season) = on.first().map(|named| named.target.season) else {
            continue;
        };
        let Some(holder) = held(file_id, rows[0].series) else {
            let tvdb = infos
                .get(file_id)
                .and_then(|info| info.ids.iter().find(|(source, _)| *source == "tvdb"));
            if let Some((_, tvdb)) = tvdb {
                open.push(Open {
                    file_id: *file_id,
                    season_id: rows[0].season_id,
                    series: rows[0].series,
                    season,
                    numbers: rows.iter().map(|row| row.number).collect(),
                    episodes: rows.iter().map(|row| row.episode).collect(),
                    tvdb: tvdb.clone(),
                });
            }
            continue;
        };
        // One title under two IDs, or two records of one number, is one episode.
        if sits_on(&on, &holder.target)
            || holder
                .titles
                .iter()
                .any(|title| on.iter().any(|named| named.titles.contains(title)))
        {
            continue;
        }
        add(
            rows,
            Mismatch {
                file_id: *file_id,
                season,
                numbers: rows.iter().map(|row| row.number).collect(),
                evidence: Evidence::Id,
                says: None,
                proposed: vec![holder.target.clone()],
                id: IdSays::Other,
                series: rows[0].series,
                tvdb: None,
            },
        );
    }
    stored(&comparison.seasons);
    {
        // Only seasons that stored data already doubts, so that a large library
        // does not ask for every series.
        open.retain(|file| comparison.seasons.contains_key(&file.season_id));
        let unread = comparison
            .seasons
            .values()
            .flatten()
            .filter(|row| row.tvdb.is_some())
            .map(|row| row.series);
        let shows = distinct(unread.chain(open.iter().map(|file| file.series)));
        let (links, complete) = provider_links(pool, &shows, until).await?;
        comparison.complete = complete;
        let more = distinct(open.iter().map(|file| file.series))
            .into_iter()
            .filter(|series| !unknown.contains(series))
            .collect::<Vec<_>>();
        for (id, lists) in lists(pool, &more).await? {
            if let Some(series) = all.get_mut(&id) {
                series.add_lists(&lists);
            }
        }
        for row in comparison.seasons.values_mut().flatten() {
            let Some(link) = row
                .tvdb
                .as_deref()
                .and_then(|tvdb| linked_to(links.get(&row.series)?, tvdb))
            else {
                continue;
            };
            let Some(title) = Title::new(&link.title) else {
                continue;
            };
            if row
                .says
                .as_deref()
                .is_some_and(|says| names_one_of(says, &[&title]))
            {
                // The ID picks among several episodes of one title.
                if row.proposed.is_empty()
                    && row.numbers.len() == 1
                    && let Some(named) = all
                        .get(&row.series)
                        .and_then(|series| same_episode(series, link, row.season))
                    && (named.target.season != row.season
                        || !row.numbers.contains(&named.target.number))
                {
                    row.proposed = vec![named.target.clone()];
                }
                if !row.proposed.is_empty() {
                    row.evidence = Evidence::Both;
                    continue;
                }
            }
            let current = all.get(&row.series).is_some_and(|series| {
                series.episodes.iter().any(|named| {
                    named.target.season == row.season
                        && row.numbers.contains(&named.target.number)
                        && named.titles.iter().any(|own| own.fits(&title))
                })
            });
            row.id = if current {
                IdSays::Current
            } else {
                IdSays::Other
            };
        }
        for file in open {
            let (Some(series), Some(link)) = (
                all.get(&file.series),
                links
                    .get(&file.series)
                    .and_then(|links| linked_to(links, &file.tvdb)),
            ) else {
                continue;
            };
            let on: Vec<&Named> = file
                .episodes
                .iter()
                .filter_map(|id| Some(&series.episodes[places.get(id)?.1]))
                .collect();
            let Some(named) = same_episode(series, link, file.season) else {
                continue;
            };
            let title = Title::new(&link.title);
            let here = sits_on(&on, &named.target)
                || title.is_some_and(|title| {
                    on.iter()
                        .any(|own| own.titles.iter().any(|t| t.fits(&title)))
                });
            if here {
                continue;
            }
            comparison
                .seasons
                .entry(file.season_id)
                .or_default()
                .push(Mismatch {
                    file_id: file.file_id,
                    season: file.season,
                    numbers: file.numbers,
                    evidence: Evidence::Id,
                    says: None,
                    proposed: vec![named.target.clone()],
                    id: IdSays::Other,
                    series: file.series,
                    tvdb: None,
                });
        }
    }
    for rows in comparison.seasons.values_mut() {
        rows.sort_by_key(|row| (row.evidence as u8, row.numbers.clone(), row.file_id));
    }
    Ok(comparison)
}
