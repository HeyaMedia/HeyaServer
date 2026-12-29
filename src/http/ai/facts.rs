//! What Heya knows about two songs that a host could tell. Each fact stands on
//! its own, so that the model needs to add nothing.
use std::collections::HashSet;

use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, Timelike};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    http::{
        ApiError,
        client::{LineUp, hidden, line_up},
        tools::{self, Caller},
    },
    metadata::{document, everyone},
};

/// The beginning of a description, in characters.
const DESCRIPTION: usize = 700;
/// The model gets a few, so that it does not read out a list.
const MOST_FACTS: usize = 6;
/// Releases from so many days ago are still news.
const NEWS: i64 = 45;
const MOST_NAMES: usize = 6;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Fact {
    /// The same fact is not the first choice twice in a session.
    pub(super) key: String,
    pub(super) text: String,
    /// How good a story it is.
    pub(super) weight: u32,
}

pub(super) fn fact(key: impl Into<String>, weight: u32, text: impl Into<String>) -> Fact {
    Fact {
        key: key.into(),
        text: text.into(),
        weight,
    }
}

#[derive(Default)]
pub(super) struct Song {
    pub(super) id: Uuid,
    pub(super) title: String,
    pub(super) artist: Option<String>,
    pub(super) album: Option<String>,
    pub(super) year: Option<i64>,
    pub(super) duration_ms: Option<i64>,
    album_id: Option<Uuid>,
    released: Option<NaiveDate>,
    /// The artist that facts are told about: one of the performers.
    main: Option<(Uuid, String)>,
    document: Option<String>,
    about: Option<String>,
}

type Row = (
    Option<i64>,
    Uuid,
    Option<NaiveDate>,
    Option<Uuid>,
    Option<String>,
    Option<String>,
    Option<String>,
);

impl Song {
    /// With the rights of the account, as the tools show it.
    pub(super) async fn read<T: tools::Tools>(
        pool: &PgPool,
        caller: &Caller,
        id: Uuid,
    ) -> Result<Self, ApiError> {
        let row = T::call(pool, caller, "get_title", json!({ "id": id }))
            .await
            .map_err(|_| hidden())?
            .value;
        if row["kind"] != "song" {
            return Err(hidden());
        }
        let text = |name: &str| row[name].as_str().map(line);
        let more: Option<Row> = sqlx::query_as(
            "SELECT t.duration_ms,b.id,b.release_date,a.id,a.display_title,m.document_key,
                 (SELECT left(d.value,4000) FROM entity_fields d
                  WHERE d.field_type='detail' AND d.entity_id=a.id AND d.key='overview' ORDER BY d.ordinal LIMIT 1)
             FROM entities t JOIN entities b ON b.id=t.parent_id
             LEFT JOIN LATERAL (
                 SELECT p.id,p.display_title FROM item_credits c
                 JOIN entities p ON c.credit_type='artist' AND p.id=c.artist_id AND p.library_id=t.library_id AND p.available
                 WHERE c.entity_id=t.id AND c.role='performer'
                 UNION
                 SELECT p.id,p.display_title FROM entities p
                 WHERE p.id=b.parent_id AND p.kind='artist' AND NOT EXISTS (
                     SELECT FROM item_credits c WHERE c.credit_type='artist' AND c.entity_id=t.id AND c.role='performer')
                 ORDER BY 1 LIMIT 1) a ON true
             LEFT JOIN entity_metadata m ON m.entity_id=a.id AND m.match_state='ready'
             WHERE t.id=$1",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?;
        let mut song = Self {
            id,
            title: text("title").unwrap_or_default(),
            // "Various Artists" is nobody whom a host could name.
            artist: text("artist").filter(|name| !everyone(name)),
            album: text("album"),
            year: row["year"].as_i64(),
            ..Self::default()
        };
        if let Some((duration, album, released, artist, name, document, about)) = more {
            song.duration_ms = duration;
            song.album_id = Some(album);
            song.released = released;
            song.main = artist
                .zip(name.as_deref().map(line))
                .filter(|(_, name)| !everyone(name));
            if song.main.is_some() {
                song.document = document;
                song.about = about.as_deref().map(plain).filter(|text| !text.is_empty());
            }
        }
        Ok(song)
    }

    pub(super) fn named(&self) -> Value {
        json!({"title": self.title, "artist": self.artist, "album": self.album, "year": self.year})
    }
}

pub(super) fn line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A description without addresses and markup, and not longer than needed.
fn plain(text: &str) -> String {
    // MusicBrainz writes [address|name], '''bold''' and [[page]].
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('[') {
        out.push_str(&rest[..at]);
        let inside = &rest[at + 1..];
        let end = inside.find(']').unwrap_or(inside.len());
        let shown = inside[..end].rsplit('|').next().unwrap_or_default();
        out.push_str(shown.trim_start_matches('['));
        rest = inside.get(end + 1..).unwrap_or_default();
    }
    out.push_str(rest);
    let mut short = String::new();
    let mut tag = false;
    for word in out.replace("'''", "").replace("''", "").split_whitespace() {
        let link = word.contains("://") || word.contains("www.") || word.contains('@');
        let markup = tag || word.contains('<');
        if markup {
            tag = !word.contains('>');
        }
        if link || markup {
            continue;
        }
        if short.chars().count() + word.chars().count() >= DESCRIPTION {
            break;
        }
        if !short.is_empty() {
            short.push(' ');
        }
        short.push_str(word);
    }
    short
}

/// "Saturday evening, 27 December".
pub(super) fn moment(now: DateTime<FixedOffset>) -> String {
    let part = match now.hour() {
        5..=11 => "morning",
        12..=16 => "afternoon",
        17..=21 => "evening",
        _ => "night",
    };
    format!("{} {part}, {}", now.format("%A"), now.format("%-d %B"))
}

fn day(date: NaiveDate) -> String {
    date.format("%-d %B %Y").to_string()
}

fn same_day(date: NaiveDate, today: NaiveDate) -> bool {
    (date.month(), date.day()) == (today.month(), today.day())
}

fn list(names: &[String]) -> String {
    names.join(", ")
}

/// Everything about both songs, for an account that can open them.
pub(super) async fn known(
    pool: &PgPool,
    account: Uuid,
    history: bool,
    last: Option<&Song>,
    next: &Song,
    now: DateTime<FixedOffset>,
) -> sqlx::Result<Vec<Fact>> {
    let today = now.date_naive();
    let mut facts = Vec::new();
    let same_artist = last.is_some_and(|last| last.main.is_some() && last.main == next.main);
    if same_artist {
        facts.push(fact("same", 2, "Both songs are by the same artist."));
    }
    let other = last.filter(|_| !same_artist);
    let (next_facts, last_facts) =
        tokio::try_join!(of_artist(pool, account, next, today), async {
            match other {
                Some(last) => of_artist(pool, account, last, today).await,
                None => Ok(Vec::new()),
            }
        })?;
    facts.extend(next_facts);
    facts.extend(last_facts);
    facts.extend(of_album(next, today));
    if let Some(last) = last {
        facts.extend(shared(pool, last, next).await?);
    }
    facts.extend(writers(pool, next).await?);
    if history {
        facts.extend(heard(pool, account, next, today).await?);
    }
    Ok(facts)
}

fn of_album(song: &Song, today: NaiveDate) -> Option<Fact> {
    let (album, date) = (song.album.as_ref()?, song.released?);
    let years = today.year() - date.year();
    // Many dates in tags are the first of January, for "some time in that year".
    let exact = date.ordinal() != 1;
    if years >= 1 && exact && same_day(date, today) {
        let text = format!("The album {album} came out {years} years ago today.");
        return Some(fact(format!("album:{album}"), 20, text));
    }
    (years >= 10 && years % 5 == 0).then(|| {
        let text = format!("The album {album} turns {years} this year.");
        fact(format!("album:{album}"), 5, text)
    })
}

async fn of_artist(
    pool: &PgPool,
    account: Uuid,
    song: &Song,
    today: NaiveDate,
) -> sqlx::Result<Vec<Fact>> {
    let Some((id, name)) = &song.main else {
        return Ok(Vec::new());
    };
    let id = *id;
    let record = async {
        match &song.document {
            Some(key) => document(key).await.ok(),
            None => None,
        }
    };
    let releases = releases(pool, id, name, today);
    let (record, releases, band) = tokio::join!(record, releases, line_up(pool, account, id));
    let mut facts = releases?;
    if let Some(record) = record {
        facts.extend(life(name, &record["record"], today));
    }
    facts.extend(members(name, band));
    if let Some(about) = &song.about {
        let text = format!("From a description of {name}: {about}");
        facts.push(fact(format!("about:{name}"), 9, text));
    }
    Ok(facts)
}

async fn releases(
    pool: &PgPool,
    artist: Uuid,
    name: &str,
    today: NaiveDate,
) -> sqlx::Result<Vec<Fact>> {
    let rows: Vec<(Uuid, String, String, NaiveDate)> = sqlx::query_as(
        "SELECT release_id,kind,title,released_on FROM artist_releases
         WHERE artist_id=$1 AND released_on>=$2::date-$3::integer
         ORDER BY abs(released_on-$2::date),release_id LIMIT 2",
    )
    .bind(artist)
    .bind(today)
    .bind(NEWS as i32)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, kind, title, date)| {
            let what = match kind.as_str() {
                "Album" => "album",
                "EP" => "EP",
                _ => "single",
            };
            let title = line(&title);
            let text = match (date - today).num_days() {
                0 => format!("{name} releases the {what} {title} today."),
                1.. => format!("{name} has a new {what} coming on {}: {title}.", day(date)),
                ago => format!("{name} released the {what} {title} {} days ago.", -ago),
            };
            fact(format!("release:{id}"), 14, text)
        })
        .collect())
}

/// Where somebody is from, and since when. Nothing about an end: that is a
/// break-up or a death.
fn life(name: &str, record: &Value, today: NaiveDate) -> Vec<Fact> {
    let about = &record["detail"]["data"];
    let mut facts = Vec::new();
    if let Some(area) = about["area"].as_str().filter(|area| !area.is_empty()) {
        let text = format!("{name} is from {}.", line(area));
        facts.push(fact(format!("from:{name}"), 3, text));
    }
    if about["ended"] == true || !about["end_date"].is_null() {
        return facts;
    }
    let began = match &record["date"] {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let date: Option<NaiveDate> = began.parse().ok();
    let person = about["category"] == "Person";
    let years = |year: i32| today.year() - year;
    if let Some(date) = date.filter(|date| same_day(*date, today) && years(date.year()) >= 1) {
        let years = years(date.year());
        let text = if person {
            format!("{name} turns {years} today.")
        } else {
            format!("{name} began {years} years ago today.")
        };
        facts.push(fact(format!("day:{name}"), 40, text));
    } else if !person
        && let Some(year) = began.get(..4).and_then(|year| year.parse().ok())
        && (5..150).contains(&years(year))
    {
        let text = format!("{name} began in {year}, {} years ago.", years(year));
        facts.push(fact(format!("began:{name}"), 2, text));
    }
    facts
}

fn members(name: &str, band: Option<LineUp>) -> Option<Fact> {
    let band = band?;
    let key = format!("members:{name}");
    if !band.members.is_empty() {
        let who: Vec<String> = band
            .members
            .iter()
            .take(MOST_NAMES)
            .map(|(member, plays)| match plays.is_empty() {
                true => line(member),
                false => format!("{} ({})", line(member), list(&plays[..plays.len().min(3)])),
            })
            .collect();
        let count = band.members.len();
        let text = format!("{name} has {count} members. Among them: {}.", list(&who));
        return (count > 1).then(|| fact(key, 6, text));
    }
    let groups: Vec<String> = band.groups.iter().take(3).map(|g| line(g)).collect();
    (!groups.is_empty()).then(|| {
        let text = format!("{name} is or was a member of: {}.", list(&groups));
        fact(key, 7, text)
    })
}

/// Who and what the two songs have in common.
async fn shared(pool: &PgPool, last: &Song, next: &Song) -> sqlx::Result<Vec<Fact>> {
    let people: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT n.role,n.name FROM music_contributors n
         JOIN music_contributors l ON l.entity_id=$2 AND l.role=n.role
             AND lower(btrim(l.name))=lower(btrim(n.name))
         WHERE n.entity_id=$1 AND n.role IN ('producer','composer','lyricist','remixer')
         ORDER BY 1 DESC,2 LIMIT 2",
    )
    .bind(next.id)
    .bind(last.id)
    .fetch_all(pool)
    .await?;
    let artists = [&last.artist, &next.artist];
    let mut facts: Vec<Fact> = people
        .into_iter()
        .map(|(role, name)| (role, line(&name)))
        // That a band wrote its own songs is no news.
        .filter(|(_, name)| !artists.iter().any(|artist| artist.as_ref() == Some(name)))
        .map(|(role, name)| {
            let did = match role.as_str() {
                "producer" => "produced",
                "remixer" => "remixed",
                "lyricist" => "wrote the words of",
                _ => "wrote the music of",
            };
            fact(
                format!("both:{name}"),
                12,
                format!("{name} {did} both songs."),
            )
        })
        .collect();
    if let (Some(a), Some(b)) = (last.album_id, next.album_id)
        && a != b
        && last.artist != next.artist
    {
        let label: Option<String> = sqlx::query_scalar(
            "SELECT n.name FROM entity_facets n JOIN entity_facets l ON l.facet='label' AND l.entity_id=$2 AND l.label=n.label
             WHERE n.facet='label' AND n.entity_id=$1 ORDER BY n.main DESC,n.name LIMIT 1",
        )
        .bind(b)
        .bind(a)
        .fetch_optional(pool)
        .await?;
        if let Some(label) = label.map(|label| line(&label)) {
            let text = format!("Both albums came out on the label {label}.");
            facts.push(fact(format!("label:{label}"), 5, text));
        }
    }
    Ok(facts)
}

/// Somebody else who wrote or produced the next song.
async fn writers(pool: &PgPool, next: &Song) -> sqlx::Result<Option<Fact>> {
    let people: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT role,name FROM music_contributors
         WHERE entity_id=$1 AND role IN ('producer','composer') ORDER BY 1,2 LIMIT 8",
    )
    .bind(next.id)
    .fetch_all(pool)
    .await?;
    let of = |role: &str| -> Vec<String> {
        people
            .iter()
            .filter(|(of, name)| of == role && Some(&line(name)) != next.artist.as_ref())
            .map(|(_, name)| line(name))
            .collect()
    };
    let (wrote, produced) = (of("composer"), of("producer"));
    let sentence = |names: &[String], did: &str| {
        (1..=3)
            .contains(&names.len())
            .then(|| format!("The next song was {did} by {}.", list(names)))
    };
    let text = [sentence(&wrote, "written"), sentence(&produced, "produced")];
    let text: Vec<String> = text.into_iter().flatten().collect();
    Ok((!text.is_empty()).then(|| fact(format!("made:{}", next.id), 3, text.join(" "))))
}

/// How the account knows the next song. Only with its leave.
async fn heard(
    pool: &PgPool,
    account: Uuid,
    next: &Song,
    today: NaiveDate,
) -> sqlx::Result<Option<Fact>> {
    let (plays, last): (i32, Option<NaiveDate>) = sqlx::query_as(
        "SELECT play_count,last_played_at::date FROM account_items
         WHERE position_unit IS NOT NULL AND account_id=$1 AND entity_id=$2",
    )
    .bind(account)
    .bind(next.id)
    .fetch_optional(pool)
    .await?
    .unwrap_or_default();
    // Each kind is one fact, whatever the song: a second "not played before" is
    // the same story again.
    let is =
        |kind: &str, weight, text: String| Ok(Some(fact(format!("heard:{kind}"), weight, text)));
    if plays == 0 {
        return is(
            "new",
            5,
            "The listener has not played the next song in Heya before.".into(),
        );
    }
    let first: Option<NaiveDate> = sqlx::query_scalar(
        "SELECT min(started_at)::date FROM play_events WHERE account_id=$1 AND entity_id=$2",
    )
    .bind(account)
    .bind(next.id)
    .fetch_one(pool)
    .await?;
    if let Some(first) =
        first.filter(|first| first.year() < today.year() && same_day(*first, today))
    {
        let years = today.year() - first.year();
        let text = format!("The listener first played the next song {years} years ago today.");
        return is("day", 25, text);
    }
    // Of this year it says nothing worth hearing.
    if let Some(year) = last.map(|at| at.year()).filter(|year| *year < today.year()) {
        let text = format!("The listener has not played the next song since {year}.");
        return is("since", 10, text);
    }
    let most: Option<(Uuid, i64)> = sqlx::query_as(
        "SELECT entity_id,count(*) FROM play_events
         WHERE account_id=$1 AND kind='track' AND started_at>=date_trunc('month',$2::date)
         GROUP BY entity_id ORDER BY 2 DESC,1 LIMIT 1",
    )
    .bind(account)
    .bind(today)
    .fetch_optional(pool)
    .await?;
    if let Some((_, times)) = most.filter(|(song, times)| *song == next.id && *times >= 5) {
        let text =
            format!("The next song is the one the listener played most this month: {times} times.");
        return is("most", 10, text);
    }
    is(
        "times",
        3,
        format!("The listener has played the next song {plays} times."),
    )
}

/// A few of them in an order: first the one to try first. A better story has a
/// better chance, and what was told before is not told again.
pub(super) fn choose(
    mut facts: Vec<Fact>,
    told: &HashSet<String>,
    mut chance: impl FnMut() -> u32,
) -> Vec<Fact> {
    facts.retain(|fact| !told.contains(&fact.key));
    let mut chosen = Vec::new();
    while !facts.is_empty() && chosen.len() < MOST_FACTS {
        let all: u32 = facts.iter().map(|fact| fact.weight).sum();
        let mut left = chance() % all.max(1);
        let at = facts.iter().position(|fact| {
            let here = left < fact.weight;
            left = left.saturating_sub(fact.weight);
            here
        });
        chosen.push(facts.swap_remove(at.unwrap_or_default()));
    }
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    #[test]
    fn a_description_brings_no_address_and_no_markup() {
        let text = "Formed in Oxford. First called '''[http://example.org/a|On a Friday]''' until 1991.\n\
            See https://example.org or <a href=\"x\">this page</a> or mail me@example.org.";
        assert_eq!(
            plain(text),
            "Formed in Oxford. First called On a Friday until 1991. See or or mail"
        );
        assert!(plain(&"long ".repeat(1_000)).len() < DESCRIPTION);
        assert_eq!(plain("open [http://example.org"), "open");
    }

    #[test]
    fn a_day_is_told_as_people_say_it() {
        let now = "2026-12-27T20:15:00+01:00".parse().unwrap();
        assert_eq!(moment(now), "Sunday evening, 27 December");
    }

    #[test]
    fn a_birthday_counts_and_a_death_is_not_told() {
        let mut record = json!({"date": "1986-12-27",
            "detail": {"data": {"category": "Person", "area": "Hobart", "ended": false}}});
        let told = |record: &Value| -> Vec<String> {
            let facts = life("Nell", record, date("2026-12-27"));
            facts.into_iter().map(|fact| fact.text).collect()
        };
        assert_eq!(
            told(&record),
            ["Nell is from Hobart.", "Nell turns 40 today."]
        );
        record["detail"]["data"]["ended"] = true.into();
        assert_eq!(told(&record), ["Nell is from Hobart."]);
        let band = json!({"date": 1991, "detail": {"data": {"category": "Group"}}});
        assert_eq!(told(&band), ["Nell began in 1991, 35 years ago."]);
        assert!(told(&json!({})).is_empty());
    }

    #[test]
    fn an_album_has_its_day() {
        let mut song = Song {
            album: Some("Tides".into()),
            released: Some(date("2001-12-27")),
            ..Song::default()
        };
        let told = |song: &Song| of_album(song, date("2026-12-27")).map(|fact| fact.text);
        let text = told(&song).unwrap();
        assert_eq!(text, "The album Tides came out 25 years ago today.");
        song.released = Some(date("2006-03-01"));
        assert_eq!(told(&song).unwrap(), "The album Tides turns 20 this year.");
        song.released = Some(date("2007-03-01"));
        assert_eq!(told(&song), None);
    }

    #[test]
    fn what_led_before_does_not_lead_again() {
        let facts: Vec<Fact> = (0..9).map(|n| fact(n.to_string(), 1 + n, "")).collect();
        let told = HashSet::from(["8".to_owned()]);
        let mut n = 0;
        let mut chance = || {
            n += 7;
            n
        };
        let chosen = choose(facts, &told, &mut chance);
        assert_eq!(chosen.len(), MOST_FACTS);
        assert!(chosen.iter().all(|fact| fact.key != "8"));
        let keys: HashSet<&String> = chosen.iter().map(|fact| &fact.key).collect();
        assert_eq!(keys.len(), MOST_FACTS);
        assert!(choose(Vec::new(), &told, chance).is_empty());
    }
}
