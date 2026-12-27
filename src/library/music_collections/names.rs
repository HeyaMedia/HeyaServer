//! Which albums of one artist are a series, by their titles alone. A wrong
//! series is worse than none.
use std::{
    collections::{BTreeMap, HashSet},
    sync::LazyLock,
};

use regex::{Captures, Regex};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

/// A series has this many different volumes with more than one song.
const VOLUMES: usize = 3;
/// Numbers without a word such as "Vol." can also be names, as in "Psalm 15".
/// So many of them, or two in a row, are a count.
const PLAIN_VOLUMES: usize = 5;

pub(super) struct Album {
    pub id: Uuid,
    pub title: String,
    pub songs: i64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Place {
    pub special: bool,
    pub position: Option<i32>,
    pub label: Option<String>,
    /// What a source calls it, and its record there. None for a place that only
    /// the names of the albums tell of.
    pub title: Option<String>,
    pub year: Option<i32>,
    pub record: Option<Uuid>,
    pub albums: Vec<Uuid>,
}

#[derive(Debug, PartialEq)]
pub(super) struct Series {
    pub key: String,
    pub title: String,
    /// In order: the volumes by number, then the special editions.
    pub places: Vec<Place>,
}

/// Parts of a title: the series, the word before the number and the number.
struct Volume<'a> {
    stem: &'a str,
    word: Option<&'static str>,
    number: i32,
}

static MARKED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)^(?P<stem>.*?[^\s.,:;\#_\-–—(\[/|])[\s.,:;_\-–—(\[/|]*
          (?:\b(?P<word>volumes?|vols?|parts?|pts?|chapter|n[°º]|no|nr|number|episode|ep|edition|teil|folge|act)
             \.?\s*\#?\s*|(?P<sign>\#|№)\s*)
          (?P<number>\d{1,4}|[ivxl]{1,6})(?P<rest>$|[^\p{L}\p{N}_].*$)",
    )
    .expect("valid volume pattern")
});
/// Words that are a part of many names, such as "Summer Season 3". After a
/// comma, a dash or a bracket they count the volumes.
static SET_OFF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)^(?P<stem>.*?[^\s.,:;\#_\-–—(\[/|])\s*[,:;(\[\-–—/|]+\s*
          (?P<word>season|day|level|session|round|opus|phase|book)\s*\#?\s*
          (?P<number>\d{1,4})(?P<rest>$|[^\p{L}\p{N}_].*$)",
    )
    .expect("valid word pattern")
});
/// A number at the end, or before a subtitle.
static PLAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x)^(?P<stem>.*?[^\s.,:;\#_\-–—(\[/|\d])[\s.,:;_\-–—(\[/|]+
          (?P<number>\d{1,4})(?P<rest>$|\s*[:;,(\[\-–—)\]].*$)",
    )
    .expect("valid number pattern")
});
static DECIMAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\.\d").expect("valid decimal pattern"));

/// Letters and digits only, so that two spellings of one title are the same.
pub(super) fn fold(text: &str) -> String {
    let text: String = text.nfkc().collect();
    text.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn words(text: &str) -> Vec<String> {
    let text: String = text.nfkc().collect();
    text.split(|c: char| c.is_whitespace() || "-–—:/_|".contains(c))
        .map(fold)
        .filter(|word| !word.is_empty())
        .collect()
}

fn roman(text: &str) -> i32 {
    let digits: Vec<i32> = text
        .chars()
        .map(|c| match c.to_ascii_lowercase() {
            'i' => 1,
            'v' => 5,
            'x' => 10,
            _ => 50,
        })
        .collect();
    digits
        .iter()
        .enumerate()
        .map(|(i, digit)| match digits.get(i + 1) {
            Some(next) if next > digit => -digit,
            _ => *digit,
        })
        .sum()
}

fn label_word(word: &str) -> &'static str {
    match word.to_lowercase().as_str() {
        "part" | "parts" | "pt" | "pts" => "Part",
        "chapter" => "Chapter",
        "episode" => "Episode",
        "ep" => "EP",
        "act" => "Act",
        "season" => "Season",
        "day" => "Day",
        "level" => "Level",
        "session" => "Session",
        "round" => "Round",
        "opus" => "Opus",
        "phase" => "Phase",
        "book" => "Book",
        "teil" => "Teil",
        "folge" => "Folge",
        "no" | "n°" | "nº" | "nr" | "number" | "edition" => "No.",
        _ => "Vol.",
    }
}

fn volume(title: &str) -> Option<Volume<'_>> {
    let stem = |found: &Captures<'_>| found.name("stem").map(|part| &title[part.range()]);
    if let Some(found) = SET_OFF.captures(title).or_else(|| MARKED.captures(title)) {
        if DECIMAL.is_match(&found["rest"]) {
            return None;
        }
        let number = &found["number"];
        return Some(Volume {
            stem: stem(&found)?,
            word: Some(found.name("word").map_or("No.", |w| label_word(w.as_str()))),
            number: number.parse().unwrap_or_else(|_| roman(number)),
        });
    }
    let found = PLAIN.captures(title)?;
    let number: i32 = found["number"].parse().ok()?;
    // A year says when, not which one.
    if (1900..=2100).contains(&number) {
        return None;
    }
    Some(Volume {
        stem: stem(&found)?,
        word: None,
        number,
    })
}

/// "Vol" in "Vol. 1", which names no series.
fn only_a_word(stem: &str) -> bool {
    matches!(
        fold(stem).as_str(),
        "vol"
            | "volume"
            | "part"
            | "pt"
            | "chapter"
            | "no"
            | "nr"
            | "number"
            | "episode"
            | "ep"
            | "edition"
            | "teil"
            | "folge"
            | "act"
            | "disc"
            | "cd"
    )
}

/// The name without a bracket that the number has closed.
fn tidy(stem: &str) -> String {
    let mut text = stem.trim().to_owned();
    for (open, close) in [('(', ')'), ('[', ']')] {
        if text.matches(open).count() > text.matches(close).count()
            && let Some(at) = text.rfind(open)
        {
            text.remove(at);
        }
    }
    text
}

/// What most of them say; the first in the order of the alphabet among equals.
pub(super) fn most_common<T: Ord + Clone>(all: impl Iterator<Item = T>) -> Option<T> {
    let mut counts = BTreeMap::<T, usize>::new();
    for one in all {
        *counts.entry(one).or_default() += 1;
    }
    let most = counts.values().copied().max()?;
    counts.into_iter().find(|(_, n)| *n == most).map(|(t, _)| t)
}

/// Whether a title starts with the words of a series, or is a "Best of" it.
fn belongs(title: &[String], series: &[String]) -> bool {
    let rest = match title {
        [the, best, of, rest @ ..] if the == "the" && best == "best" && of == "of" => rest,
        [best, of, rest @ ..] if best == "best" && of == "of" => rest,
        _ => title,
    };
    series.len() > 1 && (title.starts_with(series) || rest.starts_with(series))
}

/// The word before the number, such as `Vol.`, and the number.
pub(super) fn numbering(title: &str) -> Option<(Option<&'static str>, i32)> {
    volume(title).map(|volume| (volume.word, volume.number))
}

/// Whether a title may be a volume, so that its songs are worth a count.
pub(super) fn numbered(title: &str) -> bool {
    volume(title).is_some()
}

/// The series among the albums of one artist. `artist` is its folded name.
pub(super) fn series(artist: &str, albums: &[Album]) -> Vec<Series> {
    let mut groups = BTreeMap::<String, Vec<(Volume, &Album)>>::new();
    for album in albums {
        if let Some(volume) = volume(&album.title) {
            let key = fold(volume.stem);
            if !key.is_empty() && !only_a_word(volume.stem) {
                groups.entry(key).or_default().push((volume, album));
            }
        }
    }
    groups
        .into_iter()
        .filter_map(|(key, volumes)| one(artist, key, &volumes, albums))
        .collect()
}

fn one(
    artist: &str,
    key: String,
    volumes: &[(Volume, &Album)],
    albums: &[Album],
) -> Option<Series> {
    let mut numbers: Vec<i32> = volumes
        .iter()
        .filter(|(_, album)| album.songs > 1)
        .map(|(volume, _)| volume.number)
        .collect();
    numbers.sort_unstable();
    numbers.dedup();
    if numbers.len() < VOLUMES {
        return None;
    }
    let word = most_common(volumes.iter().filter_map(|(volume, _)| volume.word));
    let counts = numbers.len() >= PLAIN_VOLUMES || numbers.windows(2).any(|w| w[0] + 1 == w[1]);
    if word.is_none() && (key == artist || !counts) {
        return None;
    }
    let mut places = BTreeMap::<i32, Vec<Uuid>>::new();
    let mut taken = HashSet::new();
    for (volume, album) in volumes {
        places.entry(volume.number).or_default().push(album.id);
        taken.insert(album.id);
    }
    let title = tidy(&most_common(volumes.iter().map(|(volume, _)| volume.stem))?);
    let name = words(&title);
    let (mut first, mut special) = (Vec::new(), Vec::new());
    for album in albums {
        if album.songs < 2 || taken.contains(&album.id) {
            continue;
        }
        // The first of a series often has no number yet.
        if fold(&album.title) == key && !places.contains_key(&1) {
            first.push(album.id);
        } else if belongs(&words(&album.title), &name) {
            special.push((fold(&album.title), album.id));
        }
    }
    let mut order = Vec::new();
    if !first.is_empty() {
        order.push((1, None, first));
    }
    order.extend(places.into_iter().map(|(number, albums)| {
        let label = match word {
            Some(word) => format!("{word} {number}"),
            None => number.to_string(),
        };
        (number, Some(label), albums)
    }));
    order.sort_by_key(|(number, ..)| *number);
    let mut places: Vec<Place> = order
        .into_iter()
        .map(|(number, label, albums)| Place {
            special: false,
            position: Some(number),
            label,
            albums,
            ..Place::default()
        })
        .collect();
    special.sort();
    for editions in special.chunk_by(|a, b| a.0 == b.0) {
        places.push(Place {
            special: true,
            albums: editions.iter().map(|(_, id)| *id).collect(),
            ..Place::default()
        });
    }
    for place in &mut places {
        place.albums.sort_unstable();
    }
    Some(Series { key, title, places })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(artist: &str, titles: &[&str]) -> Vec<(String, Vec<String>)> {
        let albums: Vec<Album> = titles
            .iter()
            .enumerate()
            .map(|(i, title)| Album {
                id: Uuid::from_u128(i as u128),
                title: (*title).into(),
                songs: 12,
            })
            .collect();
        series(&fold(artist), &albums)
            .into_iter()
            .map(|series| {
                let places = series.places.iter().map(|place| {
                    let what = place.label.as_deref().unwrap_or("-");
                    let special = if place.special { "*" } else { "" };
                    format!("{special}{what}×{}", place.albums.len())
                });
                (series.title.clone(), places.collect())
            })
            .collect()
    }

    #[test]
    fn spellings_and_editions_of_one_volume_take_one_place() {
        let titles = [
            "Night Trains, Vol. 2",
            "Night Trains 3",
            "Night Trains Vol.10 - The Annual",
            "Night Trains, Volume 2 (Deluxe)",
            "Best of Night Trains",
            "Night Trains: Best of 20 Years",
            "Night Trainspotting",
            "Other Trains",
        ];
        let places = ["Vol. 2×2", "Vol. 3×1", "Vol. 10×1", "*-×1", "*-×1"];
        assert_eq!(
            found("Various Artists", &titles),
            [("Night Trains".into(), places.map(String::from).to_vec())]
        );
    }

    #[test]
    fn roman_numbers_and_a_first_without_a_number_count() {
        let titles = [
            "Harbour Tales",
            "Harbour Tales Part II",
            "Harbour Tales Part IV",
            "Harbour Tales (Part III)",
        ];
        let places = ["-×1", "Part 2×1", "Part 3×1", "Part 4×1"];
        assert_eq!(
            found("Someone", &titles),
            [("Harbour Tales".into(), places.map(String::from).to_vec())]
        );
        assert_eq!(roman("xiv"), 14);
        assert_eq!(roman("IX"), 9);
    }

    #[test]
    fn a_word_that_is_set_off_is_no_part_of_the_name() {
        let titles = [
            "Iron Coast (Music from the Series, Season 1)",
            "Iron Coast: Music from the Series, Season 2",
            "Iron Coast – Music from the Series – Season 3",
        ];
        let places = ["Season 1×1", "Season 2×1", "Season 3×1"];
        let [(title, found_places)] = &found("Someone", &titles)[..] else {
            panic!("no series");
        };
        assert!(
            title.starts_with("Iron Coast") && title.ends_with("Series"),
            "{title}"
        );
        assert_eq!(*found_places, places);
        let summers = ["Summer Season 1", "Summer Season 2", "Summer Season 3"];
        assert_eq!(found("Someone", &summers)[0].0, "Summer Season");
    }

    #[test]
    fn numbers_that_are_names_make_no_series() {
        for (artist, titles) in [
            // Years, hymns, versions, and too few.
            ("A", &["Live 1999", "Live 2001", "Live 2002"][..]),
            ("A", &["Psalm 15", "Psalm 77", "Psalm 144"]),
            ("A", &["Loud 1.0", "Loud 2.0", "Loud 3.0"]),
            ("A", &["Best of, Vol. 1", "Best of, Vol. 2"]),
            // The albums of an artist, and titles that are only a number.
            ("Kestrel", &["Kestrel 2", "Kestrel 3", "Kestrel 4"]),
            ("A", &["Vol. 1", "Vol. 2", "Vol. 3"]),
            ("A", &["The 20 Hits", "The 21 Hits", "The 22 Hits"]),
        ] {
            assert_eq!(found(artist, titles), [], "{titles:?}");
        }
    }

    #[test]
    fn single_songs_found_no_series() {
        let albums: Vec<Album> = (1..5)
            .map(|n| Album {
                id: Uuid::from_u128(n),
                title: format!("Remixes, Pt. {n}"),
                songs: 1,
            })
            .collect();
        assert_eq!(series("someone", &albums), []);
    }
}
