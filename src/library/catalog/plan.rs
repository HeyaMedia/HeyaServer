use super::spellings::Spellings;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use heya_metadata_client::api::{Discovery, Hints};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::keys::{Key, Scope};

use super::super::{
    Kind,
    books::Evidence,
    parse::{Entry, Local},
    sidecar::Ids,
};
use super::albums::Shared;
use super::joint::Splits;
use super::namesakes::Namesake;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Layout {
    Movie,
    MusicVideo,
    Series { anime: bool },
    Season { number: i32 },
    Episode { number: i32 },
    Artist,
    Album,
    Track { disc: i32, number: Option<i32> },
    Book,
    Audiobook,
}

impl Layout {
    pub(super) fn kind(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::MusicVideo => "music_video",
            Self::Series { .. } => "series",
            Self::Season { .. } => "season",
            Self::Episode { .. } => "episode",
            Self::Artist => "artist",
            Self::Album => "album",
            Self::Track { .. } => "track",
            Self::Book => "book",
            Self::Audiobook => "audiobook",
        }
    }

    pub(super) fn depth(self) -> usize {
        match self {
            Self::Season { .. } | Self::Album => 1,
            Self::Episode { .. } | Self::Track { .. } => 2,
            _ => 0,
        }
    }

    pub(super) fn hierarchy_number(self) -> Option<i32> {
        match self {
            Self::Season { number } | Self::Episode { number } => Some(number),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub(super) struct Link {
    pub file_id: Uuid,
    pub part: i32,
    pub edition: Option<String>,
}

pub(super) struct Item {
    pub layout: Layout,
    pub parent: Option<String>,
    pub title: String,
    pub year: Option<i32>,
    pub context: String,
    pub authors: Vec<String>,
    pub narrators: Vec<String>,
    pub details: BTreeMap<String, String>,
    /// NFO text to show while nothing is downloaded. `None` means that this
    /// batch read none.
    pub local: Option<Local>,
    pub absolute: Option<i32>,
    pub sources: BTreeSet<Uuid>,
    pub links: Vec<Link>,
    pub performers: Vec<String>,
    /// The folded album artist and track artist of a song or album, which can
    /// be recorded splits.
    pub album_credit: Option<String>,
    pub track_credit: Option<String>,
    /// An artist that only a split credit names. An existing one keeps its
    /// lookup, because the files hold no name or ID of its own.
    pub derived: bool,
    /// An artist that an assignment names by its key.
    pub chosen: bool,
    artist_hint: Option<String>,
    book_evidence: Option<Box<Discovery>>,
}

#[derive(Default)]
pub(super) struct Plan(
    pub BTreeMap<String, Item>,
    pub Splits,
    pub HashMap<Uuid, Shared>,
    pub HashMap<Uuid, Namesake>,
    /// The ID of each planned artist that shares its name with another.
    pub BTreeMap<String, Option<Uuid>>,
    pub Spellings,
);

/// What to look up for an artist that a record credits, as the scan asks for one
/// that a tag names.
pub(super) fn artist(performer: &super::Performer) -> Option<Discovery> {
    let mut item = Item::new(Layout::Artist, None, bounded(&performer.name));
    if let Some(mbid) = performer.mbid {
        item.details.insert("musicbrainz".into(), mbid.to_string());
    }
    item.discovery()
}

pub(super) fn sort_title(title: &str) -> String {
    let mut lower = title.to_lowercase();
    lower.truncate(lower.floor_char_boundary(2_500));
    lower
}

/// A title no longer than the indexes on it can hold. One of their entries
/// takes about 2,700 bytes, so a longer name, from a broken tag, would fail
/// every insert of its scan.
pub(super) fn bounded(title: &str) -> &str {
    let title = title.trim();
    title[..title.floor_char_boundary(2_000)].trim_end()
}

fn key(kind: Layout, parent: Option<&str>, fields: &[&str]) -> String {
    let mut digest = Sha256::new();
    for value in [kind.kind(), parent.unwrap_or_default()]
        .into_iter()
        .chain(fields.iter().copied())
    {
        digest.update((value.len() as u64).to_be_bytes());
        digest.update(value.as_bytes());
    }
    hex::encode(digest.finalize())
}

pub fn artist_key(name: &str) -> String {
    key(Layout::Artist, None, &[&name.trim().to_lowercase()])
}

/// Whether `credit` is `name` followed by its own short form in brackets, as
/// in "Dream Dance Alliance (D.D. Alliance)". The short form must spell every
/// word, with at least one written as dotted initials. Both are lowercase.
fn abbreviated(credit: &str, name: &str) -> bool {
    let Some(short) = credit
        .strip_prefix(name)
        .and_then(|rest| rest.strip_prefix(" (")?.strip_suffix(')'))
    else {
        return false;
    };
    let mut words = name.split_whitespace();
    let mut initials = false;
    short.split_whitespace().all(|token| {
        if !token.ends_with('.') {
            return words.next() == Some(token);
        }
        initials = true;
        token.split_terminator('.').all(|letter| {
            letter.chars().count() == 1 && words.next().is_some_and(|word| word.starts_with(letter))
        })
    }) && initials
        && words.next().is_none()
}

/// The key of an artist that shares its name, told apart by its ID.
pub(super) fn mbid_key(name: &str, id: Uuid) -> String {
    let name = name.trim().to_lowercase();
    key(
        Layout::Artist,
        None,
        &[&name, "musicbrainz", &id.to_string()],
    )
}

/// The key of an artist that shares its name, told apart by its artist record.
pub fn namesake_key(name: &str, record: Uuid) -> String {
    let name = name.trim().to_lowercase();
    key(
        Layout::Artist,
        None,
        &[&name, "record", &record.to_string()],
    )
}

pub(super) fn season_key(series: &str, season: Option<i32>) -> String {
    key(
        Layout::Season {
            number: season.unwrap_or(0),
        },
        Some(series),
        &[&season.map(|n| n.to_string()).unwrap_or_default()],
    )
}

pub(super) fn episode_key(season: &str, number: i32) -> String {
    key(
        Layout::Episode { number },
        Some(season),
        &[&number.to_string()],
    )
}

/// What an entry keeps of these tags: the values that can be IDs.
fn details(ids: &Ids, mapping: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut details = written(ids, mapping);
    details.retain(|key, value| crate::metadata::usable_claim(key, value));
    details
}

/// The values as the tags wrote them. A store number keys an album, though it
/// is no ID.
fn written(ids: &Ids, mapping: &[(&str, &str)]) -> BTreeMap<String, String> {
    mapping
        .iter()
        .filter_map(|&(from, to)| {
            let value = ids.get(from)?;
            Key::lookup(Scope::Entity, to).ok()?.parse(value).ok()?;
            Some((to.to_owned(), value.clone()))
        })
        .collect()
}

fn video_details(entry: &Entry) -> BTreeMap<String, String> {
    details(
        &entry.ids,
        &[
            ("tmdb", "tmdb"),
            ("imdb", "imdb"),
            ("tvdb", "tvdb"),
            ("tvmaze", "tvmaze"),
            ("anidb", "anidb"),
        ],
    )
}

fn book_details(item: &mut Item, entry: &Entry, probe: Option<&Value>) -> BTreeMap<String, String> {
    let id_mapping = [
        ("isbn", "isbn"),
        ("openlibrary", "openlibrary"),
        ("asin", "asin"),
    ];
    let Some(probe) = probe else {
        return details(&entry.ids, &id_mapping);
    };
    let audio_data;
    let data = if item.layout == Layout::Audiobook {
        let mut audio_probe = probe["book"].as_object().cloned().unwrap_or_default();
        for name in ["album", "albumartist", "date"] {
            if let Some(value) = probe["music"]["tags"][name].get(0) {
                audio_probe.insert(name.to_owned(), value.clone());
            }
        }
        audio_data = Value::Object(audio_probe);
        &audio_data
    } else {
        probe
    };
    let mut evidence = Evidence::new(item.layout.kind());
    evidence.observe(
        &item.title,
        entry.creator.as_deref(),
        entry.year,
        &entry.ids,
        data,
    );
    item.book_evidence = evidence.discovery().map(Box::new);
    let mut result = item
        .book_evidence
        .as_ref()
        .map(|discovery| details(&discovery.ids, &id_mapping))
        .unwrap_or_else(|| details(&entry.ids, &id_mapping));
    // Persist the same edition evidence the scanner used. The worker
    // reconstructs the request after the file inspection transaction ends.
    if let Some(hints) = item.book_evidence.as_ref().and_then(|d| d.hints.as_ref()) {
        if hints.book_conflict {
            result.insert("book_conflict".into(), "true".into());
        }
        if let Some(book) = &hints.book {
            for (key, value) in [
                ("book_edition", &book.edition),
                ("book_published", &book.published),
                ("openlibrary_work", &book.openlibrary_work),
            ] {
                if let Some(value) = value {
                    result.insert(key.into(), value.clone());
                }
            }
        }
    }
    if let Some(text) = data["description"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 16_384 && !s.contains('\0'))
    {
        result.insert("overview".into(), text.to_owned());
    }
    for key in ["language", "publisher", "pages"] {
        let value = match &data[key] {
            Value::String(value) => value.clone(),
            Value::Number(value) if key == "pages" => value.to_string(),
            _ => continue,
        };
        if Key::lookup(Scope::Entity, key)
            .and_then(|key| key.parse(&value))
            .is_ok()
        {
            result.insert(key.to_owned(), value);
        }
    }
    if item.authors.is_empty() {
        for name in data["authors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .take(16)
        {
            let name = name.trim();
            if !name.is_empty()
                && !name.contains('\0')
                && !item.authors.iter().any(|author| author == name)
            {
                item.authors.push(name.to_owned());
            }
        }
        if item.authors.is_empty()
            && let Some(name) = data["author"]
                .as_str()
                .or_else(|| data["albumartist"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.contains('\0'))
        {
            item.authors.push(name.to_owned());
        }
        item.context = item.authors.join(" ");
    }
    if item.layout == Layout::Audiobook
        && let Some(name) = data["narrator"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains('\0'))
    {
        item.narrators.push(name.to_owned());
    }
    result
}

fn identity(
    layout: Layout,
    parent: Option<&str>,
    ids: &BTreeMap<String, String>,
    names: &[&str],
    fallback: &[&str],
) -> String {
    for name in names {
        if let Some(value) = ids.get(*name) {
            return key(layout, parent, &["provider", name, value]);
        }
    }
    key(layout, parent, fallback)
}

/// The catalog key of the series that a parsed episode belongs to.
pub(super) fn series_key(anime: bool, entry: &Entry) -> String {
    let title = entry.title.trim().to_lowercase();
    let year = entry.year.map(|year| year.to_string()).unwrap_or_default();
    identity(
        Layout::Series { anime },
        None,
        &video_details(entry),
        &["tmdb", "tvdb", "imdb", "tvmaze", "anidb"],
        &[&title, &year],
    )
}

/// The `{edition-…}` tag of a file or its folder.
fn edition_tag(path: &str) -> Option<String> {
    let file_name = path.rsplit('/').next()?;
    let (_, tag) = file_name
        .rsplit_once("{edition-")
        .or_else(|| path.rsplit_once("{edition-"))?;
    let (label, _) = tag.split_once('}')?;
    let label = label.trim();
    (!label.is_empty() && label.len() <= 512).then(|| label.to_owned())
}

impl Item {
    fn new(layout: Layout, parent: Option<String>, title: &str) -> Self {
        Self {
            layout,
            parent,
            title: bounded(title).to_owned(),
            year: None,
            context: String::new(),
            authors: Vec::new(),
            narrators: Vec::new(),
            details: BTreeMap::new(),
            local: None,
            absolute: None,
            sources: BTreeSet::new(),
            links: Vec::new(),
            performers: Vec::new(),
            album_credit: None,
            track_credit: None,
            derived: false,
            chosen: false,
            artist_hint: None,
            book_evidence: None,
        }
    }

    pub(super) fn discovery(&self) -> Option<Discovery> {
        let kind = match self.layout {
            Layout::Book | Layout::Audiobook => return self.book_evidence.as_deref().cloned(),
            Layout::MusicVideo | Layout::Season { .. } | Layout::Episode { .. } => return None,
            Layout::Series { anime: true } => "anime",
            Layout::Series { anime: false } => "tv",
            Layout::Track { .. } => "recording",
            Layout::Album
                if !self.details.contains_key("musicbrainz")
                    && (self.details.contains_key("musicbrainz_release")
                        || self.details.contains_key("apple")) =>
            {
                "release"
            }
            Layout::Album => "release_group",
            _ => self.layout.kind(),
        };
        let mut ids = self.details.clone();
        if let Some(release) = ids.remove("musicbrainz_release")
            && kind == "release"
        {
            ids.insert("musicbrainz".into(), release);
        }
        crate::metadata::scope_series_ids(kind, &mut ids);
        ids.retain(|_, value| value.len() <= 128);
        // A song waits for its album. An album without an ID needs its artist,
        // because the title alone does not identify it.
        if ids.is_empty()
            && match self.layout {
                Layout::Track { .. } => true,
                Layout::Album => self.artist_hint.is_none(),
                _ => false,
            }
        {
            return None;
        }
        let query = (ids.is_empty() && self.title.len() <= 256).then(|| self.title.clone());
        if ids.is_empty() && query.is_none() {
            return None;
        }
        let hints = self
            .artist_hint
            .as_ref()
            .filter(|artist| artist.len() <= 256)
            .map(|artist| Hints {
                artist: Some(artist.clone()),
                ..Default::default()
            });
        Some(Discovery {
            kind: kind.to_owned(),
            ids,
            query,
            year: self.year,
            language: Some("en-US".to_owned()),
            hints,
            ..Default::default()
        })
    }
}

impl Plan {
    /// Add the artists of a recorded split and return their keys.
    fn add_parts(&mut self, credit: &str, file: Uuid) -> Vec<String> {
        let parts = self.1.get(credit).cloned().unwrap_or_default();
        parts
            .into_iter()
            .map(|part| {
                let mut artist = Item::new(Layout::Artist, None, &part.title);
                artist.derived = true;
                // An ID that the artist already has stays.
                if let Some(mbid) = part.credited.mbid.filter(|_| !part.identified) {
                    artist
                        .details
                        .insert("musicbrainz".into(), mbid.to_string());
                }
                self.add(part.key.clone(), artist, file);
                part.key
            })
            .collect()
    }

    fn add(&mut self, key: String, candidate: Item, file: Uuid) {
        let item = self.0.entry(key).or_insert_with(|| {
            let mut item = Item::new(candidate.layout, candidate.parent.clone(), &candidate.title);
            item.context.clone_from(&candidate.context);
            item.derived = candidate.derived;
            item
        });
        // The tags of the artist itself win over its name in a split credit.
        let own = item.derived && !candidate.derived;
        if own {
            item.derived = false;
            item.title.clone_from(&candidate.title);
        }
        item.sources.insert(file);
        item.year = item
            .year
            .or(candidate.year.filter(|n| (1..=9999).contains(n)));
        if item.authors.is_empty() {
            item.authors = candidate.authors;
        }
        if item.narrators.is_empty() {
            item.narrators = candidate.narrators;
        }
        for performer in candidate.performers {
            if !item.performers.contains(&performer) {
                item.performers.push(performer);
            }
        }
        item.album_credit = item.album_credit.take().or(candidate.album_credit);
        item.track_credit = item.track_credit.take().or(candidate.track_credit);
        item.artist_hint = item.artist_hint.take().or(candidate.artist_hint);
        if let Some(evidence) = candidate.book_evidence {
            if let Some(saved) = &mut item.book_evidence {
                let conflict = evidence.hints.as_ref().is_some_and(|h| h.book_conflict)
                    || evidence.ids.iter().any(|(key, value)| {
                        saved.ids.get(key).is_some_and(|previous| previous != value)
                    })
                    || [
                        "book_edition",
                        "book_published",
                        "openlibrary_work",
                        "language",
                        "publisher",
                    ]
                    .iter()
                    .any(|key| {
                        item.details
                            .get(*key)
                            .zip(candidate.details.get(*key))
                            .is_some_and(|(a, b)| !a.eq_ignore_ascii_case(b))
                    });
                if conflict {
                    item.details.insert("book_conflict".into(), "true".into());
                    if let Some(hints) = &mut saved.hints {
                        hints.book_conflict = true;
                    }
                }
                for (key, value) in evidence.ids {
                    saved.ids.entry(key).or_insert(value);
                }
            } else {
                item.book_evidence = Some(evidence);
            }
        }
        if let Some(number) = candidate.absolute {
            item.absolute = Some(
                item.absolute
                    .map_or(number, |old| if old == number { old } else { 0 }),
            );
        }
        item.local = item.local.take().or(candidate.local);
        for (key, value) in candidate.details {
            if own {
                item.details.insert(key, value);
            } else {
                item.details.entry(key).or_insert(value);
            }
        }
        item.links.extend(candidate.links);
    }

    /// Put a planned album and its songs under another artist of the same
    /// name, told apart by its MusicBrainz ID. Returns the songs and the key
    /// of the artist they were planned under.
    pub(super) fn move_album(
        &mut self,
        album: &str,
        key: &str,
        title: &str,
        mbid: Uuid,
    ) -> Option<(Vec<String>, String)> {
        let item = self.0.get_mut(album)?;
        let old = item.parent.clone().filter(|old| old != key)?;
        item.parent = Some(key.to_owned());
        let sources = item.sources.clone();
        let artist = self.0.entry(key.to_owned()).or_insert_with(|| {
            let mut artist = Item::new(Layout::Artist, None, title);
            artist.derived = true;
            artist.chosen = true;
            artist
        });
        artist.sources.extend(sources);
        artist
            .details
            .insert("musicbrainz".into(), mbid.to_string());
        let mut songs = Vec::new();
        for (song, item) in &mut self.0 {
            if item.parent.as_deref() != Some(album) {
                continue;
            }
            for performer in &mut item.performers {
                if *performer == old {
                    key.clone_into(performer);
                }
            }
            songs.push(song.clone());
        }
        // Its own albums and songs keep the artist that the name leads to.
        if !self.0.values().any(|item| {
            item.parent.as_deref() == Some(old.as_str()) || item.performers.contains(&old)
        }) {
            self.0.remove(&old);
        }
        Some((songs, old))
    }

    fn spelled(&self, name: &str) -> Option<&(String, String)> {
        self.5.get(&name.to_lowercase())
    }

    pub(super) fn observe(
        &mut self,
        kind: Kind,
        file: Uuid,
        path: &str,
        entry: &Entry,
        probe: Option<&Value>,
    ) {
        let part = entry.part.filter(|n| *n > 0);
        let movie = kind == Kind::Movies;
        let tag = movie.then(|| edition_tag(path)).flatten();
        // Words in the name label the file. Only a tag says that two files of
        // one title are one item.
        let edition = tag.clone().or_else(|| {
            movie
                .then(|| crate::library::parse::edition(std::path::Path::new(path)))
                .flatten()
        });
        let link = Link {
            file_id: file,
            part: part.unwrap_or(1),
            edition,
        };
        let title = entry.title.trim();
        if title.is_empty() {
            return;
        }
        let title_key = title.to_lowercase();
        let year = entry.year.map(|year| year.to_string()).unwrap_or_default();
        let creator = entry
            .creator
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match kind {
            Kind::MusicVideos => {
                // Keep different performances and edits of the same song independent.
                let layout = Layout::MusicVideo;
                let display =
                    creator.map_or_else(|| title.to_owned(), |a| format!("{a} – {title}"));
                let mut item = Item::new(layout, None, bounded(&display));
                item.year = entry.year;
                item.context = creator.unwrap_or_default().to_owned();
                if let Some(artist) = creator {
                    item.details
                        .insert("music_video_artist".into(), artist.into());
                }
                let (_, _, upload) = heya_media::files::music_video(std::path::Path::new(path));
                if let Some(id) = upload {
                    item.details.insert("youtube".into(), id.into());
                }
                item.links.push(link);
                self.add(key(layout, None, &[&file.to_string()]), item, file);
            }
            Kind::Movies | Kind::Books | Kind::Audiobooks => {
                let layout = match kind {
                    Kind::Movies => Layout::Movie,
                    Kind::Books => Layout::Book,
                    _ => Layout::Audiobook,
                };
                let mut item = Item::new(layout, None, title);
                item.year = entry.year;
                let namespace = match layout {
                    Layout::Movie if part.is_none() && tag.is_none() => file.to_string(),
                    _ => creator.unwrap_or_default().to_lowercase(),
                };
                item.details = if layout == Layout::Movie {
                    video_details(entry)
                } else {
                    item.authors.extend(creator.map(str::to_owned));
                    item.context = creator.unwrap_or_default().to_owned();
                    book_details(&mut item, entry, probe)
                };
                let item_key = entry.anchor.top.clone().unwrap_or_else(|| {
                    identity(
                        layout,
                        None,
                        &item.details,
                        &["tmdb", "imdb"],
                        &[&title_key, &year, &namespace],
                    )
                });
                // An existing item keeps its lookup.
                item.derived = entry.anchor.top.is_some();
                if layout == Layout::Movie {
                    item.local.clone_from(&entry.local);
                }
                item.links.push(link);
                self.add(item_key, item, file);
            }
            Kind::Music => {
                let Some(creator) = creator else { return };
                // The album and song keys keep the printed credit, so a split
                // never changes or merges them.
                let album_credit = creator.to_lowercase();
                let namesake = match entry.anchor.artist {
                    Some(_) => None,
                    None => self.3.get(&file).copied(),
                };
                let held = self.2.get(&file).cloned();
                let shared = held.as_ref();
                // Songs of one folder that write a name in two ways have one key.
                let key_artist = shared
                    .and_then(|shared| shared.artist.as_deref())
                    .unwrap_or(creator);
                let artist_key = entry
                    .anchor
                    .artist
                    .clone()
                    .unwrap_or_else(|| match namesake {
                        Some(Namesake {
                            id: Some(id),
                            split: true,
                        }) => mbid_key(creator, id),
                        _ => self
                            .spelled(key_artist)
                            .map_or_else(|| artist_key(key_artist), |(key, _)| key.clone()),
                    });
                let album_artists = if entry.anchor.artist.is_some() {
                    Vec::new()
                } else {
                    self.add_parts(&album_credit, file)
                };
                if album_artists.is_empty() {
                    // The artist of another spelling keeps its own name.
                    let named = self.spelled(creator).map_or(creator, |(_, name)| name);
                    let mut artist = Item::new(Layout::Artist, None, named);
                    artist.derived = entry.anchor.artist.is_some();
                    artist.chosen = artist.derived;
                    artist.local.clone_from(&entry.local);
                    artist.details = details(
                        &entry.ids,
                        &[
                            ("musicbrainz_artist", "musicbrainz"),
                            ("itunes_artist", "apple"),
                        ],
                    );
                    self.add(artist_key.clone(), artist, file);
                    // The albums decide the ID of a shared name, not the
                    // order of the files.
                    if let Some(namesake) = namesake
                        && let Some(item) = self.0.get_mut(&artist_key)
                    {
                        item.details.remove("musicbrainz");
                        if let Some(id) = namesake.id {
                            item.details.insert("musicbrainz".into(), id.to_string());
                        }
                        self.4.insert(artist_key.clone(), namesake.id);
                    }
                }
                let parent_key = album_artists.first().unwrap_or(&artist_key).clone();

                let album_title = entry
                    .album
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(title);
                let mut album = Item::new(Layout::Album, Some(parent_key), album_title);
                album.album_credit = Some(album_credit.clone());
                // A folder album that was split by date has one year.
                let album_year = shared.map_or(entry.year, |shared| shared.year);
                let album_ids = shared.map_or(&entry.ids, |shared| &shared.ids);
                album.year = album_year;
                album.context = creator.to_owned();
                album.artist_hint = Some(creator.to_owned());
                let mapping = [
                    ("musicbrainz_release_group", "musicbrainz"),
                    ("musicbrainz_album", "musicbrainz_release"),
                    ("itunes_album", "apple"),
                ];
                album.details = details(album_ids, &mapping);
                // A new file goes to the album that its folder already has.
                let kept = entry
                    .anchor
                    .top
                    .clone()
                    .or_else(|| shared.and_then(|shared| shared.top.clone()));
                album.derived = kept.is_some();
                album.local.clone_from(&entry.season_local);
                let album_key = kept.unwrap_or_else(|| {
                    // A store number keys an album, and is evidence of nothing.
                    let mut ids = written(album_ids, &mapping);
                    if let Some(number) = album_ids.get("deezer_album") {
                        ids.insert("deezer".into(), number.clone());
                    }
                    identity(
                        Layout::Album,
                        Some(&artist_key),
                        &ids,
                        &["musicbrainz", "apple", "deezer"],
                        &[
                            &shared
                                .and_then(|shared| shared.album.as_deref())
                                .unwrap_or(album_title)
                                .to_lowercase(),
                            &album_year.map(|year| year.to_string()).unwrap_or_default(),
                        ],
                    )
                });
                self.add(album_key.clone(), album, file);

                let track_artist = entry
                    .artist
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(creator);
                let disc = entry.disc.filter(|n| *n > 0).unwrap_or(1);
                let number = entry.track.filter(|n| *n > 0);
                let layout = Layout::Track { disc, number };
                let track_key = entry.anchor.leaf.clone().unwrap_or_else(|| {
                    key(
                        layout,
                        Some(&album_key),
                        &[
                            &disc.to_string(),
                            &number.map(|n| n.to_string()).unwrap_or_default(),
                            &title_key,
                            &track_artist.to_lowercase(),
                        ],
                    )
                });
                let mut track = Item::new(layout, Some(album_key), title);
                track.derived = entry.anchor.leaf.is_some();
                track.year = entry.year;
                track.context = format!("{track_artist} {album_title} {creator}");
                track.artist_hint = Some(track_artist.to_owned());
                let track_credit = track_artist.to_lowercase();
                track.performers = self.add_parts(&track_credit, file);
                if track.performers.is_empty()
                    && track_credit != album_credit
                    && !abbreviated(&track_credit, &album_credit)
                {
                    let (performer_key, named) = self.spelled(track_artist).map_or_else(
                        || (self::artist_key(track_artist), track_artist.to_owned()),
                        Clone::clone,
                    );
                    self.add(
                        performer_key.clone(),
                        Item::new(Layout::Artist, None, &named),
                        file,
                    );
                    track.performers.push(performer_key);
                }
                for performer in album_artists {
                    if !track.performers.contains(&performer) {
                        track.performers.push(performer);
                    }
                }
                track.album_credit = Some(album_credit);
                track.track_credit = Some(track_credit);
                track.details = details(&entry.ids, &[("musicbrainz_track", "musicbrainz")]);
                track.links.push(link);
                self.add(track_key, track, file);
            }
            Kind::Tv | Kind::Anime => {
                let numbers = if entry.episodes.is_empty() {
                    entry.absolute.as_slice()
                } else {
                    &entry.episodes
                };
                if numbers.is_empty() {
                    return;
                }
                let layout = Layout::Series {
                    anime: kind == Kind::Anime,
                };
                let mut series = Item::new(layout, None, title);
                series.year = entry.year;
                series.details = video_details(entry);
                series.local.clone_from(&entry.local);
                series.derived = entry.anchor.top.is_some();
                let series_key = entry
                    .anchor
                    .top
                    .clone()
                    .unwrap_or_else(|| series_key(kind == Kind::Anime, entry));
                self.add(series_key.clone(), series, file);

                // A file with only an absolute number goes to season 1 under
                // that number. Season 0 is for specials, and a published
                // order can still move the episode to its season.
                let number = entry.season.unwrap_or(1);
                let layout = Layout::Season { number };
                let label = match number {
                    0 => "Specials".to_owned(),
                    n => format!("Season {n}"),
                };
                let season_key = entry
                    .anchor
                    .season
                    .clone()
                    .unwrap_or_else(|| season_key(&series_key, Some(number)));
                let mut season = Item::new(layout, Some(series_key), &label);
                season.derived = entry.anchor.season.is_some();
                season.context = title.to_owned();
                season.local.clone_from(&entry.season_local);
                self.add(season_key.clone(), season, file);

                for &number in numbers.iter().filter(|n| **n >= 0) {
                    let layout = Layout::Episode { number };
                    let anchored = entry.anchor.leaf.clone().filter(|_| numbers.len() == 1);
                    let existing = anchored.is_some();
                    let episode_key = anchored.unwrap_or_else(|| episode_key(&season_key, number));
                    let fallback = format!("Episode {number}");
                    let label = entry
                        .episode_title
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| numbers.len() == 1 && !s.is_empty())
                        .unwrap_or(&fallback);
                    let mut episode = Item::new(layout, Some(season_key.clone()), label);
                    episode.derived = existing;
                    episode.context = format!("{title} {} {number}", entry.season.unwrap_or(1));
                    episode.absolute = entry.absolute.filter(|n| numbers.len() == 1 && *n > 0);
                    episode.local.clone_from(&entry.episode_local);
                    episode.links.push(link.clone());
                    self.add(episode_key, episode, file);
                }
            }
        }
    }
}
