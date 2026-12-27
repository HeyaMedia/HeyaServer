use std::collections::{BTreeMap, HashSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    ApiError, hidden, invalid,
    media::{Media, Reference, Role},
};
use crate::http::sonic::GuestDj;

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Section {
    Preferences,
    Saved,
    Loved,
    LovedAlbums,
    LovedArtists,
    /// Songs whose plays do not shape what Heya picks.
    Unlearned,
    Reactions,
    Playlists,
    Lists,
    BookBookmarks,
    AudioBookmarks,
    Subscriptions,
    Queue,
}

impl Section {
    pub(super) const ALL: [Self; 13] = [
        Self::Preferences,
        Self::Saved,
        Self::Loved,
        Self::LovedAlbums,
        Self::LovedArtists,
        Self::Unlearned,
        Self::Reactions,
        Self::Playlists,
        Self::Lists,
        Self::BookBookmarks,
        Self::AudioBookmarks,
        Self::Subscriptions,
        Self::Queue,
    ];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Preferences => "preferences",
            Self::Saved => "saved",
            Self::Loved => "loved",
            Self::LovedAlbums => "loved_albums",
            Self::LovedArtists => "loved_artists",
            Self::Unlearned => "unlearned",
            Self::Reactions => "reactions",
            Self::Playlists => "playlists",
            Self::Lists => "lists",
            Self::BookBookmarks => "book_bookmarks",
            Self::AudioBookmarks => "audio_bookmarks",
            Self::Subscriptions => "subscriptions",
            Self::Queue => "queue",
        }
    }

    /// What a section of single marks holds.
    pub(super) fn mark_role(self) -> Option<Role> {
        match self {
            Self::Loved | Self::Unlearned => Some(Role::Song),
            Self::LovedAlbums => Some(Role::Album),
            Self::LovedArtists => Some(Role::Artist),
            _ => None,
        }
    }

    pub(super) fn list_type(self) -> &'static str {
        match self {
            Self::LovedAlbums | Self::LovedArtists => "loved",
            _ => self.name(),
        }
    }

    pub(super) fn check_key(self, key: &str) -> Result<(), ApiError> {
        match self {
            Self::Preferences => preference(key).map(|_| ()).ok_or_else(invalid),
            Self::Playlists | Self::Lists => {
                if key.is_empty()
                    || key.len() > 128
                    || !key
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
                    || matches!(key, "__proto__" | "constructor" | "prototype")
                {
                    return Err(invalid());
                }
                Ok(())
            }
            Self::Queue => (key == "active").then_some(()).ok_or_else(invalid),
            Self::AudioBookmarks => {
                let (item, at) = key.split_once('@').ok_or_else(invalid)?;
                Reference::parse(item)?;
                at.parse::<u64>()
                    .ok()
                    .filter(|n| *n <= MAX_AUDIO_POSITION && n.to_string() == at)
                    .map(|_| ())
                    .ok_or_else(invalid)
            }
            _ => Reference::parse(key).map(|_| ()),
        }
    }

    pub(super) fn entry(self, key: &str, value: Value) -> Result<Entry, ApiError> {
        self.check_key(key)?;
        let entry = match self {
            Self::Preferences => {
                if !preference(key).is_some_and(|rule| rule.accepts(&value)) {
                    return Err(invalid());
                }
                Entry::Preference(value)
            }
            Self::Saved
            | Self::Loved
            | Self::LovedAlbums
            | Self::LovedArtists
            | Self::Unlearned
            | Self::Subscriptions => {
                if value.as_bool() != Some(true) {
                    return Err(invalid());
                }
                let role = match self {
                    Self::Saved => Role::Saved,
                    Self::Subscriptions => Role::Subscription,
                    _ => self.mark_role().ok_or_else(invalid)?,
                };
                Entry::Flag(Reference::parse(key)?, role)
            }
            Self::Reactions => {
                let rating = value
                    .as_i64()
                    .filter(|n| matches!(n, -1 | 1))
                    .ok_or_else(invalid)?;
                Entry::Reaction(Reference::parse(key)?, rating)
            }
            Self::Playlists => {
                let list: Playlist = decode(value)?;
                let mixed = list.rules.as_ref().is_some_and(|rules| {
                    !rules.valid() || rules.titles_only() || !list.tracks.is_empty()
                });
                if mixed || !valid_collection(&list.name) {
                    return Err(invalid());
                }
                Entry::Playlist(list)
            }
            Self::Lists => {
                let list: NamedList = decode(value)?;
                let mixed = list.rules.as_ref().is_some_and(|rules| {
                    !rules.valid() || !rules.titles_only() || !list.items.is_empty()
                });
                if mixed
                    || !valid_collection(&list.name)
                    || list.items.iter().any(|item| item.single().is_none())
                {
                    return Err(invalid());
                }
                Entry::List(list)
            }
            Self::BookBookmarks => {
                let marks: Vec<BookBookmark> = decode(value)?;
                if marks.len() > 100
                    || marks
                        .iter()
                        .any(|m| !(0. ..=1e12).contains(&m.at) || !text(&m.label, 256))
                {
                    return Err(invalid());
                }
                Entry::BookBookmarks(Reference::parse(key)?, marks)
            }
            Self::AudioBookmarks => {
                let mark: AudioBookmark = decode(value)?;
                if mark.at > MAX_AUDIO_POSITION
                    || key != format!("{}@{}", mark.item.as_str(), mark.at)
                    || !text(&mark.title, 300)
                {
                    return Err(invalid());
                }
                Entry::AudioBookmark(mark)
            }
            Self::Queue => {
                // The place that a read adds to the queue is not the writer's to set.
                let mut value = value;
                if let Some(queue) = value.as_object_mut() {
                    queue.remove("position_ms");
                }
                let queue: Queue = decode(value)?;
                if queue.index >= queue.items.len().max(1) {
                    return Err(invalid());
                }
                Entry::Queue(queue)
            }
        };
        Ok(entry)
    }

    pub(super) fn patch_entry(self, key: &str, value: Value) -> Result<Entry, ApiError> {
        let mut entry = self.entry(key, value)?;
        let count = match &mut entry {
            Entry::Playlist(list) => list.tracks.len(),
            Entry::List(list) => list.items.len(),
            Entry::Queue(queue) => {
                queue.visible_current = None;
                queue.shuffle = None;
                queue.music = None;
                queue.song_page = None;
                queue.removed.clear();
                queue.dj = None;
                queue.dj_songs.clear();
                queue.items.len()
            }
            _ => 0,
        };
        (count <= MAX_ITEMS).then_some(entry).ok_or_else(invalid)
    }
}

pub(super) const MAX_ITEMS: usize = 500;
const MAX_AUDIO_POSITION: u64 = 9_007_199_254_740_991;

pub(super) enum Entry {
    Preference(Value),
    Flag(Reference, Role),
    Reaction(Reference, i64),
    Playlist(Playlist),
    List(NamedList),
    BookBookmarks(Reference, Vec<BookBookmark>),
    AudioBookmark(AudioBookmark),
    Queue(Queue),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Playlist {
    pub(super) name: String,
    pub(super) tracks: Vec<Reference>,
    /// A smart playlist has rules in place of tracks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) rules: Option<crate::http::client::SmartRules>,
    /// The place among the pinned playlists, from 0. Only `pin` changes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pinned: Option<i32>,
    /// The address of the uploaded cover. Only the cover routes change it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cover: Option<String>,
    /// Only `describe` changes the description and the tags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) tags: Vec<String>,
    /// The plays of its songs do not shape what Heya picks. Only `learn`
    /// changes it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) unlearned: bool,
    /// Who else has it. Only the routes for its people change this.
    #[serde(skip)]
    pub(super) shared: Option<super::sharing::Shared>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NamedList {
    pub(super) name: String,
    pub(super) items: Vec<Reference>,
    /// A smart list has rules in place of items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) rules: Option<crate::http::client::SmartRules>,
    /// The place among the pinned lists, from 0. Only `pin` changes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pinned: Option<i32>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BookBookmark {
    pub(super) at: f64,
    pub(super) label: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AudioBookmark {
    pub(super) parent: Reference,
    pub(super) item: Reference,
    pub(super) title: String,
    pub(super) at: u64,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Queue {
    pub(super) items: Vec<Reference>,
    pub(super) index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) purpose: Option<QueuePurpose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) visible_current: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) shuffle: Option<QueueShuffle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) music: Option<MusicContinuation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) song_page: Option<crate::http::client::SongPage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) removed: Vec<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) dj: Option<GuestDj>,
    /// The members the guest DJs added, in queue order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) dj_songs: Vec<Uuid>,
    /// The file the listener chose, by track. Clients name it in an operation
    /// and never read it back.
    #[serde(skip)]
    pub(super) files: BTreeMap<Uuid, Uuid>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct MusicContinuation {
    pub(super) seed: Option<Uuid>,
    pub(super) remaining: usize,
    pub(super) approximate: bool,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct QueueShuffle {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) seed: Option<u32>,
    pub(super) original: Vec<Uuid>,
    pub(super) added: Vec<Uuid>,
}

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum QueuePurpose {
    AlbumPlayback,
}

pub(super) fn visible_members(items: &[Reference], role: Role, media: &Media) -> Vec<Uuid> {
    let mut seen = HashSet::new();
    items
        .iter()
        .filter_map(|item| media.canonical_stored(item, role))
        .filter(|id| seen.insert(*id))
        .collect()
}

impl Queue {
    pub(super) fn visible_members(&self, media: &Media) -> (Vec<Uuid>, usize) {
        let stored_current = self
            .items
            .get(self.index)
            .and_then(|item| media.canonical_stored(item, Role::Playable));
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        let mut before_current = 0;
        for (position, item) in self.items.iter().enumerate() {
            let Some(id) = media.canonical_stored(item, Role::Playable) else {
                continue;
            };
            // Legacy writers can queue the current item more than once. Keep its
            // selected occurrence so history stays before it.
            if position < self.index && Some(id) == stored_current {
                continue;
            }
            if seen.insert(id) {
                items.push(id);
                before_current += usize::from(position < self.index);
            }
        }
        let index = stored_current
            .or(self.visible_current)
            .and_then(|id| items.iter().position(|item| *item == id))
            .unwrap_or_else(|| before_current.min(items.len().saturating_sub(1)));
        (items, index)
    }
}

impl Entry {
    pub(super) fn references(&self) -> impl Iterator<Item = &Reference> {
        let (first, second, many): (_, _, &[_]) = match self {
            Self::Preference(_) => (None, None, &[]),
            Self::Flag(r, _) | Self::Reaction(r, _) | Self::BookBookmarks(r, _) => {
                (Some(r), None, &[])
            }
            Self::AudioBookmark(m) => (Some(&m.parent), Some(&m.item), &[]),
            Self::Playlist(p) => (None, None, &p.tracks),
            Self::List(list) => (None, None, &list.items),
            Self::Queue(q) => (None, None, &q.items),
        };
        first.into_iter().chain(second).chain(many)
    }

    pub(super) fn validate(&self, media: &Media) -> Result<Option<Uuid>, ApiError> {
        match self {
            Self::Preference(_) => Ok(None),
            Self::Flag(r, role) => media.resolve(r, *role).map(Some).ok_or_else(hidden),
            Self::Reaction(r, _) => media.rated(r).map(Some).ok_or_else(hidden),
            Self::BookBookmarks(r, _) => media.resolve(r, Role::Book).map(Some).ok_or_else(hidden),
            Self::AudioBookmark(m) => media
                .audio_bookmark(&m.parent, &m.item)
                .map(Some)
                .ok_or_else(hidden),
            Self::Playlist(p) => validate_items(&p.tracks, Role::Song, media),
            Self::List(list) => validate_items(&list.items, Role::Saved, media),
            Self::Queue(q) => validate_items(&q.items, Role::Playable, media),
        }
    }

    pub(super) fn visible(mut self, media: &Media) -> Option<Value> {
        match &mut self {
            Self::Playlist(p) => p.tracks.retain(|r| media.resolve(r, Role::Song).is_some()),
            Self::List(list) => list
                .items
                .retain(|item| media.resolve(item, Role::Saved).is_some()),
            Self::Queue(q) => {
                q.shuffle = None;
                q.music = None;
                q.song_page = None;
                q.removed.clear();
                q.dj = None;
                q.dj_songs.clear();
                let original_index = q.index;
                let fallback = q.visible_current.take().filter(|_| {
                    q.items
                        .get(original_index)
                        .is_some_and(|item| media.resolve(item, Role::Playable).is_none())
                });
                let mut index = 0;
                let mut visible_before_current = 0;
                q.items.retain(|r| {
                    let visible = media.resolve(r, Role::Playable).is_some();
                    if visible && index < original_index {
                        visible_before_current += 1;
                    }
                    index += 1;
                    visible
                });
                q.index = fallback
                    .and_then(|id| {
                        q.items
                            .iter()
                            .position(|item| media.canonical(item, Role::Playable) == Some(id))
                    })
                    .unwrap_or_else(|| visible_before_current.min(q.items.len().saturating_sub(1)));
            }
            _ => {
                self.validate(media).ok()?;
            }
        }
        Some(self.value())
    }

    pub(super) fn operations_view(self, media: &Media) -> Option<Value> {
        Some(match self {
            Self::List(list) => {
                let items = visible_members(&list.items, Role::Saved, media);
                let mut value = json!({"name": list.name, "count": items.len(), "items": items});
                if let Some(rules) = list.rules {
                    value["rules"] = json!(rules);
                }
                if let Some(pinned) = list.pinned {
                    value["pinned"] = json!(pinned);
                }
                value
            }
            Self::Playlist(list) => {
                let tracks = visible_members(&list.tracks, Role::Song, media);
                let hidden = list.tracks.len().saturating_sub(tracks.len());
                let mut value = json!({"name": list.name, "count": tracks.len(), "tracks": tracks});
                if let Some(shared) = list.shared {
                    value["shared"] = shared.view(&tracks, hidden);
                }
                if let Some(rules) = list.rules {
                    value["rules"] = json!(rules);
                }
                if let Some(pinned) = list.pinned {
                    value["pinned"] = json!(pinned);
                }
                if let Some(description) = list.description {
                    value["description"] = json!(description);
                }
                if !list.tags.is_empty() {
                    value["tags"] = json!(list.tags);
                }
                if let Some(cover) = list.cover {
                    value["cover"] = json!(cover);
                }
                if list.unlearned {
                    value["unlearned"] = json!(true);
                }
                value
            }
            Self::Queue(queue) => {
                let (items, index) = queue.visible_members(media);
                let mut value = json!({"count": items.len(), "items": items, "index": index});
                if let Some(dj) = queue.dj {
                    value["dj"] = json!(dj);
                }
                let dj_songs: Vec<_> = queue
                    .dj_songs
                    .iter()
                    .filter(|id| items.contains(id))
                    .collect();
                if !dj_songs.is_empty() {
                    value["dj_songs"] = json!(dj_songs);
                }
                if queue.shuffle.is_some() {
                    value["shuffled"] = json!(true);
                }
                if queue.purpose.is_none()
                    && queue.song_page.is_none()
                    && !items.is_empty()
                    && queue.items.len() < MAX_ITEMS
                    && queue.removed.len() < MAX_ITEMS
                    && queue.items.get(queue.index).and_then(Reference::single)
                        == items.get(index).copied()
                    && items.iter().all(|&id| {
                        media
                            .canonical(&Reference::canonical(id), Role::Song)
                            .is_some()
                    })
                {
                    value["can_extend_music"] = json!(true);
                }
                if queue.song_page.is_some()
                    && queue.items.len() < MAX_ITEMS
                    && queue.removed.len() < MAX_ITEMS
                {
                    value["has_more_songs"] = json!(true);
                }
                if let Some(music) = queue.music {
                    value["continuation"] = json!({
                        "source": if music.seed.is_some() { "similar" } else { "history" },
                        "approximate": music.approximate,
                        "available": music.remaining > 0 && queue.items.len() < MAX_ITEMS
                            && queue.removed.len() < MAX_ITEMS && music.seed.is_none_or(|id| items.contains(&id)),
                    });
                }
                if let Some(purpose) = queue.purpose {
                    value["purpose"] = json!(purpose);
                }
                value
            }
            entry => return entry.visible(media),
        })
    }

    pub(super) fn keep_hidden_members(&mut self, old: Option<Self>, media: &Media) {
        let (new_items, old_items, role) = match (self, old) {
            (Self::Playlist(new), Some(Self::Playlist(old))) => {
                // A client that knows no rules sends none.
                if new.tracks.is_empty() && new.rules.is_none() {
                    new.rules = old.rules;
                }
                (&mut new.tracks, old.tracks, Role::Song)
            }
            (Self::List(new), Some(Self::List(old))) => {
                if new.items.is_empty() && new.rules.is_none() {
                    new.rules = old.rules;
                }
                (&mut new.items, old.items, Role::Saved)
            }
            _ => return,
        };
        let mut visible = std::mem::take(new_items).into_iter();
        for old_item in old_items {
            if media.resolve(&old_item, role).is_none() {
                new_items.push(old_item);
            } else if let Some(item) = visible.next() {
                new_items.push(item);
            }
        }
        new_items.extend(visible);
    }

    pub(super) fn value(self) -> Value {
        match self {
            Self::Preference(value) => value,
            Self::Flag(_, _) => json!(true),
            Self::Reaction(_, rating) => json!(rating),
            Self::Playlist(list) => json!(list),
            Self::List(list) => json!(list),
            Self::BookBookmarks(_, marks) => json!(marks),
            Self::AudioBookmark(mark) => json!(mark),
            Self::Queue(queue) => json!(queue),
        }
    }
}

fn valid_collection(name: &str) -> bool {
    text(name, 120) && !name.trim().is_empty()
}

fn validate_items(refs: &[Reference], role: Role, media: &Media) -> Result<Option<Uuid>, ApiError> {
    if refs
        .iter()
        .any(|reference| media.resolve(reference, role).is_none())
    {
        return Err(hidden());
    }
    Ok(None)
}

fn decode<T: DeserializeOwned>(value: Value) -> Result<T, ApiError> {
    serde_json::from_value(value).map_err(|_| invalid())
}

fn text(value: &str, max: usize) -> bool {
    value.chars().count() <= max && !value.chars().any(char::is_control)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HomeRow {
    id: String,
    #[serde(rename = "shown")]
    _shown: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Equalizer {
    #[serde(rename = "on")]
    _on: bool,
    preset: String,
    gains: [f64; 10],
}

enum Preference {
    SubtitleOrder,
    Boolean,
    Text(usize),
    Number(f64, f64),
    Choice(&'static [&'static str]),
    Accent,
    HomeRows,
    Equalizer,
}

fn preference(key: &str) -> Option<Preference> {
    use Preference::*;
    Some(match key {
        "compactGrid"
        | "ambient"
        | "bannerTrailer"
        | "autoplay"
        | "radioStreams"
        | "normalize"
        | "crossfeed"
        | "djMixing"
        | "reduceTransparency"
        | "skipIntros"
        | "skipPreviews"
        | "lyricsRomaji"
        | "lyricsTranslation"
        | "subtitlesForeignOnly" => Boolean,
        "accent" => Accent,
        "homeBanner" => Choice(&["mixed", "new", "for-you", "tonight", "music", "off"]),
        "ambientStrength" => Choice(&["soft", "normal", "strong"]),
        "bannerHeight" => Choice(&["low", "normal", "tall"]),
        "surface" => Choice(&["dark", "midnight", "dim", "light"]),
        "corners" => Choice(&["rounded", "square"]),
        "motion" => Choice(&["system", "reduced"]),
        "audioLanguage" | "subtitles" => Text(40),
        "preferredEdition" => Text(120),
        "textScale" => Number(0., 3.),
        "crossfade" => Number(0., 12.),
        "bass" => Number(0., 1.),
        "loudnessMode" => Choice(&["track", "album", "auto"]),
        "loudnessTarget" => Number(-23., -11.),
        "textSize" => Number(14., 30.),
        "leading" => Number(1.4, 1.9),
        "subtitleFormat" => SubtitleOrder,
        "subtitleSize" => Choice(&["Small", "Medium", "Large"]),
        "subtitleStyle" => Choice(&["None", "Outline", "Box"]),
        "paperName" => Choice(&["dark", "light", "sepia"]),
        "typeface" => Choice(&["serif", "sans"]),
        "flow" => Choice(&["paged", "scroll"]),
        "fit" => Choice(&["height", "width"]),
        "spread" => Choice(&["single", "double"]),
        "homeRows" => HomeRows,
        "equalizer" => Equalizer,
        _ => return None,
    })
}

impl Preference {
    fn accepts(self, value: &Value) -> bool {
        match self {
            Self::Boolean => value.is_boolean(),
            Self::Text(max) => value.as_str().is_some_and(|s| text(s, max)),
            Self::Number(min, max) => value.as_f64().is_some_and(|n| (min..=max).contains(&n)),
            Self::Choice(choices) => value.as_str().is_some_and(|s| choices.contains(&s)),
            Self::SubtitleOrder => value.as_str().is_some_and(crate::keys::subtitle_order),
            Self::Accent => value.as_str().is_some_and(crate::keys::accent),
            Self::HomeRows => decode::<Vec<HomeRow>>(value.clone()).is_ok_and(|rows| {
                rows.len() <= 32
                    && rows.iter().all(|r| {
                        !r.id.is_empty()
                            && r.id.len() <= 40
                            && r.id
                                .bytes()
                                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                    })
                    && rows
                        .iter()
                        .map(|r| &r.id)
                        .collect::<std::collections::HashSet<_>>()
                        .len()
                        == rows.len()
            }),
            Self::Equalizer => decode::<Equalizer>(value.clone()).is_ok_and(|eq| {
                text(&eq.preset, 40) && eq.gains.iter().all(|n| (-12. ..=12.).contains(n))
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::{Key, Scope};

    #[test]
    fn every_stored_preference_can_be_set() {
        for (wire, stored) in crate::http::profile::preferences::SCALARS {
            assert!(preference(wire).is_some(), "{wire} is refused");
            assert!(Key::lookup(Scope::Account, stored).is_ok(), "{stored}");
        }
    }
}
