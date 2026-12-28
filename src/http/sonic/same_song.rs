//! Which songs of the library are one song. A compilation has its own copy, and
//! singles have other mixes. A song is known by who performs it and by its
//! title without the name of the mix.

use std::collections::HashMap;

use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

/// Words that name another mix or release of a song, as a whole word.
const MIX: [&str; 37] = [
    "remix",
    "remixed",
    "remixes",
    "rmx",
    "mix",
    "mixed",
    "mixes",
    "version",
    "versions",
    "edit",
    "edits",
    "edited",
    "remaster",
    "remastered",
    "live",
    "mono",
    "stereo",
    "dub",
    "instrumental",
    "acoustic",
    "unplugged",
    "extended",
    "original",
    "radio",
    "cut",
    "rework",
    "reworked",
    "bootleg",
    "vocal",
    "anniversary",
    "deluxe",
    "bonus",
    "demo",
    "explicit",
    "clean",
    "a cappella",
    "acapella",
];
/// Words before the name of a guest.
const GUEST: [&str; 4] = ["feat", "ft", "featuring", "with"];
/// These tell two pieces apart, whatever stands beside them.
const PIECE: [&str; 9] = [
    "part", "parts", "pt", "phase", "vol", "volume", "chapter", "act", "movement",
];

/// Letters and digits without case and accents.
pub(super) fn plain(text: &str) -> String {
    text.nfkd()
        .filter(|c| !is_combining_mark(*c) && c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Whether one word names a mix together with its kind: "Clubmix", "Remixx",
/// "Extendedmix", "Akustikversion". An "inversion" or "conversion" is shorter
/// than any of the last.
fn joined_mix(word: &str) -> bool {
    word.ends_with("mix")
        || word.starts_with("remix")
        || word.starts_with("extended")
        || (word.ends_with("version") && word.chars().count() > 10)
}

/// Whether this part of a title says which mix it is, or who is a guest.
fn names_mix(part: &str) -> bool {
    let mut words = part
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .peekable();
    let first = words.peek().copied().unwrap_or_default();
    if GUEST.contains(&first) {
        return true;
    }
    let mut found = false;
    for word in words {
        if PIECE.contains(&word) {
            return false;
        }
        found |= MIX.contains(&word) || joined_mix(word);
    }
    found
}

/// Whether a text asks for remixes, versions or the like.
pub(in crate::http) fn asks_for_mixes(text: &str) -> bool {
    names_mix(&text.to_lowercase())
}

/// The title without the name of the mix and the guests. Mixes and releases of
/// one song compare equal.
pub(in crate::http) fn title_key(title: &str) -> String {
    let lower = title.to_lowercase();
    let mut kept = String::new();
    let mut held = String::new();
    let mut depth = 0usize;
    for c in lower.chars() {
        match c {
            '(' | '[' => {
                depth += 1;
                held.push(' ');
            }
            ')' | ']' if depth > 0 => {
                depth -= 1;
                held.push(' ');
                if depth == 0 {
                    if !names_mix(&held) {
                        kept.push_str(&held);
                    }
                    held.clear();
                }
            }
            c if depth > 0 => held.push(c),
            c => kept.push(c),
        }
    }
    // A bracket that nothing closes.
    if !names_mix(&held) {
        kept.push_str(&held);
    }
    // "Title - Radio Edit", also with more than one of these.
    while let Some((at, dash)) = [" - ", " – ", " — "]
        .iter()
        .filter_map(|dash| Some((kept.rfind(dash)?, dash)))
        .max()
        && names_mix(&kept[at + dash.len()..])
        && !plain(&kept[..at]).is_empty()
    {
        kept.truncate(at);
    }
    // "Title feat. Guest". The plain word "with" belongs to the title there.
    if let Some(at) = [" feat. ", " feat ", " ft. ", " ft ", " featuring "]
        .iter()
        .filter_map(|word| kept.find(word))
        .min()
        && !plain(&kept[..at]).is_empty()
    {
        kept.truncate(at);
    }
    let key = plain(&kept);
    if key.is_empty() { whole(title) } else { key }
}

/// The whole title. A title of signs only stays as it is.
fn whole(title: &str) -> String {
    let key = plain(title);
    if key.is_empty() {
        title.trim().to_lowercase()
    } else {
        key
    }
}

/// A song as two copies of it have it in common.
#[derive(Clone, Debug, Default, PartialEq)]
pub(in crate::http) struct Song {
    title: String,
    /// The title with the name of the mix.
    mix: String,
    /// Who performs it. Empty when nobody knows, as on some compilations.
    people: Vec<String>,
    /// Whose album it is on, unless that is a compilation. Credits sometimes
    /// name only the guest.
    owner: Option<String>,
}

/// A name, and the names that it joins: "One & Two feat. Three" is also the
/// work of each of them.
fn names(name: &str) -> impl Iterator<Item = String> {
    const JOINS: [&str; 11] = [
        "&", "and", "x", "vs", "vs.", "feat", "feat.", "ft", "ft.", "with", "pres.",
    ];
    let lower = name.to_lowercase().replace(',', " & ");
    let words: Vec<&str> = lower.split_whitespace().collect();
    let parts: Vec<String> = words
        .split(|word| JOINS.contains(word))
        .map(|part| plain(&part.concat()))
        .collect();
    std::iter::once(plain(name)).chain(parts)
}

impl Song {
    /// `people` perform it, the main one first. `owner` is the artist of its
    /// album, if that is no compilation of several.
    pub(in crate::http) fn new(title: &str, people: &[String], owner: Option<&str>) -> Self {
        let mut known: Vec<String> = Vec::new();
        for name in people.iter().flat_map(|name| names(name)) {
            if !name.is_empty() && !known.contains(&name) {
                known.push(name);
            }
        }
        let owner = owner.map(plain).filter(|name| !name.is_empty());
        if known.is_empty() {
            known.extend(owner.clone());
        }
        let people = known;
        Self {
            owner,
            title: title_key(title),
            mix: whole(title),
            people,
        }
    }

    /// The main performer.
    pub(in crate::http) fn artist(&self) -> Option<&str> {
        self.people.first().map(String::as_str)
    }

    /// Whether somebody performs both.
    pub(super) fn shares_people(&self, other: &Self) -> bool {
        self.people.iter().any(|name| other.people.contains(name))
    }

    /// Whether the other one is on an album of somebody who performs this one.
    fn performs_for(&self, other: &Self) -> bool {
        other
            .owner
            .as_ref()
            .is_some_and(|name| self.people.contains(name))
    }

    /// Whether both have one title, whoever performs them.
    pub(super) fn same_title(&self, other: &Self) -> bool {
        self.title == other.title
    }

    /// The same song, in this mix or another. When the performer of one is not
    /// known, the title decides: sound and length alone also match different
    /// songs of one style.
    pub(super) fn same(&self, other: &Self) -> bool {
        self.same_title(other)
            && (self.people.is_empty()
                || other.people.is_empty()
                || self.shares_people(other)
                || self.performs_for(other)
                || other.performs_for(self))
    }

    /// The same mix of the same song.
    pub(super) fn copy(&self, other: &Self) -> bool {
        self.mix == other.mix && self.same(other)
    }
}

/// Songs that a queue has.
#[derive(Default)]
pub(in crate::http) struct Songs(HashMap<String, Vec<Song>>);

impl Songs {
    pub(in crate::http) fn insert(&mut self, song: &Song) {
        self.0
            .entry(song.title.clone())
            .or_default()
            .push(song.clone());
    }

    /// Whether it has this song in any mix.
    pub(in crate::http) fn has(&self, song: &Song) -> bool {
        self.0
            .get(&song.title)
            .is_some_and(|songs| songs.iter().any(|other| other.same(song)))
    }

    /// Whether it has this mix of the song.
    pub(in crate::http) fn has_copy(&self, song: &Song) -> bool {
        self.0
            .get(&song.title)
            .is_some_and(|songs| songs.iter().any(|other| other.copy(song)))
    }
}

/// SQL: whether the artist `$row` stands for no one, with its MusicBrainz ID in
/// `$mbid`.
macro_rules! nobody {
    ($row:literal, $mbid:literal) => {
        concat!(
            "(lower(btrim(",
            $row,
            ".title)) IN ('various artists','various','[unknown]') OR coalesce(lower(",
            $mbid,
            ") IN ('89ad4ac3-39f7-470e-963a-56509c546377','125ec42a-7229-4250-afc5-e057484327fe'),false))"
        )
    };
}
pub(in crate::http) use nobody;

/// SQL: the names of who performs song `$song`, the first one first. NULL when
/// its credits name nobody. The record of a song names some whom its tags do
/// not; those are in `music_credits` only.
macro_rules! performers {
    ($song:literal) => {
        concat!(
            "coalesce((SELECT array_agg(c.folded ORDER BY c.n) FROM music_person_credits c
              WHERE c.entity_id=",
            $song,
            " AND c.role='performer'
                AND c.folded NOT IN ('various artists','various','[unknown]')),
             (SELECT array_agg(lower(btrim(p.title)) ORDER BY c.position,p.title)
              FROM music_credits c JOIN entities p ON p.id=c.artist_id WHERE c.entity_id=",
            $song,
            " AND c.role='performer'
                AND lower(btrim(p.title)) NOT IN ('various artists','various','[unknown]')))"
        )
    };
}
pub(in crate::http) use performers;

#[cfg(test)]
mod tests {
    use super::*;

    fn song(title: &str, people: &[&str]) -> Song {
        let people: Vec<String> = people.iter().map(|name| name.to_string()).collect();
        Song::new(title, &people, None)
    }

    #[test]
    fn mixes_of_one_song_share_a_title() {
        let key = title_key("Planet Love");
        for title in [
            "Planet Love (Video Mix)",
            "Planet Love [Remastered 2019]",
            "Planet Love - Radio Edit",
            "Planet Love – Live – 2004 Remaster",
            "PLANET LOVE (feat. Somebody) (Shane 54 (Club) Remix)",
            "Planet Love feat. Somebody",
            "Plánet Love (cut)",
            "Planet Love (Original Mix",
        ] {
            assert_eq!(title_key(title), key, "{title}");
        }
        assert_eq!(title_key("Café del Mar"), title_key("Cafe Del Mar (Remix)"));
    }

    #[test]
    fn other_pieces_keep_their_title() {
        for (one, other) in [
            ("Suite (Part 1)", "Suite (Part 2)"),
            (
                "Suite (Part 1, original mix)",
                "Suite (Part 2, original mix)",
            ),
            ("Miracle (Phase 2)", "Miracle"),
            ("Calm (Meditation)", "Calm (Evening)"),
            ("Stay - Tonight", "Stay"),
            ("Dancing with You", "Dancing"),
            ("(Remix)", "(Live)"),
            ("???", "!!!"),
        ] {
            assert_ne!(title_key(one), title_key(other), "{one}");
        }
    }

    #[test]
    fn a_song_is_known_by_who_performs_it() {
        let own = song("Planet Love (Video Mix)", &["DJ Quicksilver"]);
        let compiled = song("Planet Love (video mix)", &["dj quicksilver", "Guest"]);
        let remix = song("Planet Love (Untidy dub remix)", &["dj quicksilver"]);
        let cover = song("Planet Love", &["Somebody Else"]);
        let unknown = song("Planet Love", &[]);
        assert!(own.copy(&compiled) && own.same(&remix) && !own.copy(&remix));
        assert!(!own.same(&cover) && own.same_title(&cover));
        assert!(own.same(&unknown) && unknown.same(&cover));

        let joined = song("Planet Love", &["Somebody & DJ Quicksilver feat. Guest"]);
        assert!(joined.same(&own) && joined.shares_people(&own));
        // The credits name only the guest, and the album its artist.
        let guest = Song::new("Planet Love", &["Guest".into()], Some("DJ Quicksilver"));
        assert!(guest.same(&own) && own.same(&guest) && !guest.shares_people(&own));
        assert!(!guest.same(&song("Planet Love", &["Third"])));

        let mut queue = Songs::default();
        queue.insert(&own);
        assert!(queue.has(&remix) && !queue.has(&cover) && queue.has(&unknown));
        assert!(queue.has_copy(&compiled) && !queue.has_copy(&remix));
    }

    #[test]
    fn a_mix_may_be_one_word() {
        let plain = title_key("How Much Is the Fish?");
        for mix in ["Extendedfish", "Clubmix", "DJ Remixx", "Akustikversion"] {
            assert_eq!(title_key(&format!("How Much Is the Fish? ({mix})")), plain);
        }
        assert_ne!(title_key("Study (Inversion)"), title_key("Study"));
        assert_ne!(title_key("Study (Mixture)"), title_key("Study"));
    }

    #[test]
    fn a_wish_for_remixes_is_seen() {
        assert!(asks_for_mixes("trance Remix"));
        assert!(asks_for_mixes("live"));
        assert!(!asks_for_mixes("alive") && !asks_for_mixes("armin van buuren"));
    }
}
