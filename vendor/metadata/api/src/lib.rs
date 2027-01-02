//! Serializable contracts for the HTTP service and its clients.
//! The optional server feature only adds database row decoding.
mod books;
mod family;
mod locales;
mod lookup;
mod orders;
mod script;
pub use books::*;
pub use family::*;
pub use locales::{LOCALES, locale};
pub mod model;
pub mod versions;
pub use lookup::*;
pub use model::*;
pub use orders::*;
use schemars::JsonSchema;
pub use script::{Script, script};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Catalog kinds accepted by discovery and durable lookups.
pub const KINDS: [&str; 16] = [
    "movie",
    "person",
    "tv",
    "anime",
    "season",
    "anime_season",
    "episode",
    "anime_episode",
    "collection",
    "artist",
    "release_group",
    "release",
    "recording",
    "work",
    "book",
    "audiobook",
];

fn kind_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type": "string", "enum": KINDS})
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Problem {
    /// Stable error code. The HTTP status and code together describe the failure.
    pub code: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(sqlx::FromRow))]
pub struct AnimeTitle {
    pub anidb: String,
    pub title: String,
    pub matched: String,
    pub language: String,
    /// Series with an explicit mapping for this entry. Titles alone never link records.
    pub series: Vec<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RecordingMatch {
    pub id: Uuid,
    pub title: String,
    pub provider: String,
    pub duration_ms: i64,
    /// Evidence strength from 0 to 100. Candidate recordings retain separate identities.
    pub confidence: u8,
    pub shared_isrc: bool,
}

#[derive(Default, Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Discovery {
    /// Catalog kind. An anime episode and a TV episode use distinct kinds.
    #[schemars(schema_with = "kind_schema")]
    pub kind: String,
    /// Up to 10 external identifiers, keyed by namespace. Values are strings.
    /// Use tmdb_order with series/season for seasons and series/season/episode for episodes.
    #[serde(default)]
    pub ids: Claims,
    /// Language or locale, e.g. en-US (default), da-DK, fr-CA or ja-JP. Case-insensitive.
    pub language: Option<String>,
    /// Title or alias, up to 256 UTF-8 bytes when supplied for title search.
    pub query: Option<String>,
    /// Release or first-air year for title search.
    pub year: Option<i32>,
    /// Retired and ignored. Older callers can still send it.
    #[doc(hidden)]
    #[serde(default)]
    #[schemars(skip)]
    pub upstream: bool,
    /// Optional local ranking evidence. These values never become identity claims.
    pub hints: Option<Hints>,
}

// A server can be newer than the service: a hint it does not know is ignored.
#[derive(Default, Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct Hints {
    /// Edition evidence, separate from the requested display locale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub book: Option<BookDetails>,
    /// Local sources disagree. Matching identifiers may suggest an edition but cannot bind it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub book_conflict: bool,
    pub artist: Option<String>,
    pub cast: Option<String>,
    pub duration_ms: Option<i64>,
    pub track_count: Option<i32>,
    /// The lengths of an album's songs. A store album whose songs are more
    /// than a tenth off is offered for review instead of bound.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub track_seconds: Vec<u32>,
    /// A store number found in the files. It is checked, never taken as identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clue: Option<StoreClue>,
    /// The ISRC that a song's files name. Its record is the answer when title
    /// and length agree too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// The barcode that an album's files name. A MusicBrainz release with it
    /// is the answer when its artist and its own title agree too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub barcode: Option<String>,
}

/// Where to look first when a store would be searched.
#[derive(Default, Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StoreClue {
    /// The Deezer album of an album, or the Deezer track of a song.
    pub deezer: u64,
}

/// The longest album whose song lengths are compared.
pub const ALBUM_TRACKS: usize = 200;

impl Hints {
    pub fn valid(&self) -> bool {
        self.book.as_ref().is_none_or(BookDetails::valid)
            && [&self.artist, &self.cast]
                .into_iter()
                .flatten()
                .all(|v| !v.trim().is_empty() && v.len() <= 256 && !v.contains('\0'))
            && self.duration_ms.is_none_or(|n| n > 0)
            && self.track_count.is_none_or(|n| n > 0)
            && self.track_seconds.len() <= ALBUM_TRACKS
            && self.clue.as_ref().is_none_or(|c| c.deezer > 0)
            && self.isrc.as_ref().is_none_or(|code| {
                code.len() == 12 && code.bytes().all(|b| b.is_ascii_alphanumeric())
            })
            && self.barcode.as_ref().is_none_or(|code| {
                (8..=14).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_digit())
            })
    }
}
#[derive(Debug, Default, Serialize, JsonSchema, Clone, Deserialize)]
pub struct Decision {
    /// resolved, pending, needs_selection or no_match.
    pub state: String,
    /// Durable Heya identifier for a resolved record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<Uuid>,
    /// Poll the private request when pending. Repeat discovery after it becomes ready.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<Hit>,
}

impl Decision {
    pub fn state(state: &str) -> Self {
        Self {
            state: state.into(),
            ..Default::default()
        }
    }
    pub fn matched(id: Uuid) -> Self {
        Self {
            entity_id: Some(id),
            ..Self::state("resolved")
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(sqlx::FromRow))]
pub struct Hit {
    /// Catalog address. An imported artist can use its MusicBrainz ID until first read.
    pub id: Option<Uuid>,
    /// MusicBrainz identifier. Use the returned record.id for change events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "server", sqlx(default))]
    pub musicbrainz: Option<Uuid>,
    pub kind: String,
    pub title: String,
    pub date: Option<String>,
    /// Candidate ID for a provider hit. Select within 15 minutes.
    pub candidate: Option<Uuid>,
    /// What AcoustID reported. A media server fills it in for the candidates
    /// that it found by sound. The service never sends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "server", schemars(skip), sqlx(skip))]
    pub recording: Option<FingerprintRecording>,
    /// What a store reported. Present only on candidates that exist in a store
    /// search. Such a candidate has no MusicBrainz ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "server", sqlx(skip))]
    pub store: Option<StoreRecording>,
    /// Artist credit of a music result, when the search reported one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "server", sqlx(default))]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "server", sqlx(default))]
    pub duration_ms: Option<i64>,
    /// The smallest number of songs of an official edition of a release
    /// group, or of any edition when none is official. Lookup candidates only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "server", sqlx(skip))]
    pub songs_min: Option<i32>,
    /// The largest number of songs of the same editions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "server", sqlx(skip))]
    pub songs_max: Option<i32>,
    /// The title or an alias equals the query.
    #[doc(hidden)]
    #[serde(skip)]
    #[cfg_attr(feature = "server", sqlx(default))]
    pub exact: bool,
}

/// Evidence for one store candidate. Selecting it uses the store's identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StoreRecording {
    /// deezer or apple.
    pub provider: String,
    /// The store's own track ID.
    pub id: String,
    pub title: String,
    /// Artist credits as the store lists them. A search may omit featured artists.
    #[serde(default)]
    pub artists: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
}

/// Evidence for one fingerprint candidate. It never confirms an identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FingerprintRecording {
    /// AcoustID match score from 0 to 1. Recordings of one AcoustID track share it.
    pub score: f64,
    /// Recording length. Omitted if AcoustID has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    pub title: String,
    /// Credited artist names in order. At most 8.
    #[serde(default)]
    pub artists: Vec<String>,
    /// MusicBrainz release groups that contain the recording. At most 20:
    /// albums first, then EPs and singles, then all others.
    #[serde(default)]
    pub release_groups: Vec<FingerprintReleaseGroup>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FingerprintReleaseGroup {
    /// MusicBrainz release group ID.
    pub id: Uuid,
    pub title: String,
    /// MusicBrainz primary type, such as Album or Single.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_type: Option<String>,
    /// MusicBrainz secondary types, such as Compilation or Live.
    #[serde(default)]
    pub secondary_types: Vec<String>,
}

#[derive(Default, Debug, Deserialize, JsonSchema, Clone, Serialize)]
pub struct Cursor {
    /// Use the stream ID from the previous page when after is positive.
    pub stream_id: Option<Uuid>,
    #[schemars(range(min = 0))]
    pub after: Option<i64>,
    /// Number of events. Defaults to 100.
    #[schemars(range(min = 1, max = 500))]
    pub limit: Option<i64>,
}
impl Cursor {
    /// Resolve an omitted page size before checking the allowed range.
    pub fn page_size(&self) -> i64 {
        self.limit.unwrap_or(100)
    }

    pub fn valid(&self) -> bool {
        let after = self.after.unwrap_or_default();
        (1..=500).contains(&self.page_size())
            && after >= 0
            && (after == 0 || self.stream_id.is_some())
    }
}
#[derive(Debug, Serialize, JsonSchema, Clone, Deserialize)]
#[cfg_attr(feature = "server", derive(sqlx::FromRow))]
pub struct Change {
    pub seq: i64,
    pub entity_id: Uuid,
    pub language: String,
    pub revision: i64,
    pub action: String,
    pub target: Option<Uuid>,
}
#[derive(Debug, Serialize, JsonSchema, Clone, Deserialize)]
pub struct ChangePage {
    pub stream_id: Uuid,
    pub head: i64,
    pub next: i64,
    pub changes: Vec<Change>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
pub struct Known {
    pub id: Uuid,
    /// Language of the previously read record, including und for unlocalized records.
    /// Omit to use the batch's requested language.
    pub language: Option<String>,
    /// Revision from the previously read record in that language, if any.
    #[schemars(range(min = 1))]
    pub revision: Option<i64>,
}
#[derive(Debug, Deserialize, JsonSchema, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Batch {
    /// Requested language for all current reads. Language or locale, e.g. en-US (default), da-DK, fr-CA or ja-JP. Case-insensitive.
    pub language: Option<String>,
    #[schemars(length(min = 1, max = 100))]
    pub items: Vec<Known>,
}
/// Many questions in one request. Answers come in the order of the questions,
/// each with the HTTP status it would have had by itself.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Exchange {
    /// Lookups to submit, as on /v1/lookups.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 64))]
    pub lookups: Vec<ExchangeLookup>,
    /// Lookups to recover by their request_id, as on /v1/lookups/{request_id}.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 64))]
    pub receipts: Vec<Uuid>,
    /// Searches of what is saved. Each needs `saved` or `exact`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 32))]
    pub searches: Vec<Search>,
    /// Records to find the documents of.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 64))]
    pub records: Vec<ExchangeRecord>,
    /// Albums to compare editions of, as on /v1/catalog/{id}/editions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 50))]
    pub editions: Vec<EditionsAsk>,
    /// Albums to have a store searched for, as on
    /// /v1/catalog/{id}/editions/search.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 50))]
    pub store_searches: Vec<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExchangeLookup {
    #[serde(flatten)]
    pub lookup: Lookup,
    /// As the header Heya-Queue: none. Answer only from what is known.
    #[serde(default)]
    pub known_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExchangeRecord {
    pub id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Answer 304 when this is still the current edition. Any tag asks for the
    /// newest version, also one that fits no edition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// Never start a lookup for a record that is not saved yet. Answer 404.
    #[serde(default)]
    pub saved: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ExchangePage {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lookups: Vec<LookupAnswer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub receipts: Vec<LookupAnswer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub searches: Vec<SearchAnswer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub records: Vec<RecordAnswer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub editions: Vec<EditionsAnswer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub store_searches: Vec<EditionsSearch>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditionsAsk {
    /// A release or release group.
    pub id: Uuid,
    /// How many songs the caller has.
    pub songs: u32,
    /// The hash of the answer the caller has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct EditionsAnswer {
    /// 200, or 413 when the answer was full: ask for this album again.
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// The editions are the ones of the hash that was sent, and are left out.
    #[serde(default)]
    pub unchanged: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub editions: Vec<ReleaseEdition>,
    #[serde(default)]
    pub more: bool,
}

/// Where a search for an album's editions at a store stands.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EditionsSearch {
    /// pending: ask again later. done: what was found is among the editions.
    /// unavailable: the store cannot be asked now.
    pub state: EditionsSearchState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EditionsSearchState {
    Pending,
    Done,
    Unavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct LookupAnswer {
    /// 200, or 202 while pending. 204 when a `known_only` lookup needs a provider.
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<LookupResult>,
    /// Where the record that was found can be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document: Option<DocumentAddress>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SearchAnswer {
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default)]
    pub hits: Vec<Hit>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct RecordAnswer {
    /// 200, or as on /v1/catalog/{id}.
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// With 202, the receipt to poll. With 308, the record that replaced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<Uuid>,
    /// With 200, the document that holds the record and all its links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document: Option<DocumentAddress>,
    /// With 200 to a `saved` question, a record that is only a name with links
    /// so far. It is in no document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<Box<CatalogBundle>>,
}

/// A document is at /v1/documents/{language}/{id}/{version}. That address never
/// holds anything else, so keep what you read from it for as long as you like.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct DocumentAddress {
    /// The artist, series, album or other record that the document is about.
    pub id: Uuid,
    pub language: String,
    pub version: String,
}

/// A record together with everything below it: an artist with all albums,
/// editions and songs, or a series with all seasons and episodes.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Document {
    pub id: Uuid,
    pub language: String,
    pub version: String,
    pub items: Vec<CatalogBundle>,
}

/// Read saved editions and their links in one round trip.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CatalogBulk {
    #[schemars(length(min = 1, max = 32))]
    pub ids: Vec<Uuid>,
    pub language: Option<String>,
    /// Follow season, episode, album, release and track links this many levels.
    #[serde(default)]
    #[schemars(range(max = 3))]
    pub depth: u8,
    /// Request missing roots with verified parent links. Never queues descendants.
    #[serde(default)]
    pub queue_missing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CatalogBundle {
    pub edition: Edition,
    pub etag: String,
    pub links: Vec<Link>,
}

impl CatalogBundle {
    /// Whether a bulk read goes down this relation. It never walks an artist's
    /// credits or a link back to a parent.
    pub fn follows(&self, relation: &str) -> bool {
        match &self.edition.record.detail {
            Detail::Tv(_) | Detail::Anime(_) => {
                relation == "season"
                    || (relation == "episode" && !self.edition.record.counts.contains_key("season"))
            }
            Detail::Season(_) | Detail::AnimeSeason(_) => relation == "episode",
            Detail::Artist(_) => matches!(relation, "release_group" | "release" | "store_release"),
            Detail::ReleaseGroup(_) => matches!(relation, "release" | "store_release"),
            Detail::Release(_) => matches!(relation, "track" | "store_track"),
            _ => false,
        }
    }
}

/// Items whose genres alone are asked for.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GenreIds {
    /// 1 to 500 canonical IDs.
    pub ids: Vec<Uuid>,
}

/// Albums whose series are asked for.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SeriesRequest {
    /// 1 to 500 MusicBrainz IDs of release groups and releases.
    pub albums: Vec<Uuid>,
}

/// A series of albums, such as the volumes of one compilation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AlbumSeries {
    /// The MusicBrainz ID of the series.
    pub id: Uuid,
    pub title: String,
    /// All albums of the series, in its order.
    pub albums: Vec<SeriesAlbum>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SeriesAlbum {
    /// The MusicBrainz ID of a release group, or of a release when `release` is
    /// true.
    pub id: Uuid,
    #[serde(default)]
    pub release: bool,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
    /// The place in the series as MusicBrainz writes it, such as `12`. Special
    /// editions mostly have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<String>,
}

/// Songs and albums whose other names are asked for.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct NameIds {
    /// 1 to 500 canonical IDs.
    pub ids: Vec<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ItemNames {
    pub id: Uuid,
    /// The best known first, at most 30. Empty when there are none.
    pub names: Vec<OtherName>,
}

/// A name of a song or album in another script than its title, as a source
/// gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OtherName {
    pub name: String,
    /// The language that the source states. Japanese in Latin letters is
    /// either romaji or an English name that a Japanese release uses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub source: NameSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NameSource {
    /// A release in MusicBrainz, also one that only translates or transcribes.
    Release,
    /// An alias or a translated title of the item, or of the work of a song.
    Alias,
    /// What a shop calls it.
    Store,
    /// What people type to find it. It can be misspelled, so do not show it.
    Hint,
    /// A source that this version does not know.
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AnimeRelations {
    /// One of the IDs that were sent.
    pub id: Uuid,
    /// Oldest first. Those without a day come last.
    pub related: Vec<RelatedAnime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RelatedAnime {
    pub id: Uuid,
    /// As the source names it, such as `Sequel`, `Prequel` or `Side Story`.
    pub relation: String,
    pub kind: String,
    /// Such as a series, a film or an OVA, if the record says so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    pub title: String,
    /// The first day.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poster: Option<String>,
    /// The film or the series that this anime is, if Anime Lists names exactly one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<AnimeRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AnimeRecord {
    pub id: Uuid,
    /// `movie` or `show`.
    pub kind: String,
    pub title: String,
    /// The season of the series.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season: Option<i32>,
    /// Of the season if it has one, else of the series or the film.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poster: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ItemGenres {
    pub id: Uuid,
    /// The same names in the same order as in the record of the item.
    pub genres: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CatalogBulkPage {
    pub items: Vec<CatalogBundle>,
    /// Requested root to private receipt ID. Poll before reading the edition again.
    #[serde(default)]
    pub pending: std::collections::BTreeMap<Uuid, Uuid>,
    /// No receipt was created. Back off before requesting these roots again.
    #[serde(default)]
    pub busy: Vec<Uuid>,
    /// Use the detail endpoint for missing records, aliases and retired IDs.
    pub unavailable: Vec<Uuid>,
    /// Request these IDs in smaller groups. Use detail and paged links for an oversized singleton.
    pub deferred: Vec<Uuid>,
}

impl Batch {
    pub fn valid(&self) -> bool {
        (1..=100).contains(&self.items.len())
            && self.items.iter().all(|i| {
                i.revision.is_none_or(|r| r > 0)
                    && i.language
                        .as_deref()
                        .is_none_or(|l| l == "und" || locale(Some(l)) == Some(l))
            })
    }
}
#[derive(Debug, Serialize, JsonSchema, Clone, Deserialize)]
#[cfg_attr(feature = "server", derive(sqlx::FromRow))]
pub struct BatchStatus {
    pub id: Uuid,
    /// unchanged, changed, unknown, redirect or deleted.
    pub state: String,
    pub language: Option<String>,
    pub revision: Option<i64>,
    pub target: Option<Uuid>,
}

#[derive(Serialize, JsonSchema, Debug, Clone, Deserialize)]
pub struct LinkPage {
    pub revision: i64,
    pub links: Vec<Link>,
    /// Offset for the next page, or null on the last page.
    pub next: Option<i64>,
}

/// One song of an edition, where it is on the record.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct EditionSong {
    pub title: String,
    pub disc: u32,
    pub position: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
}

/// One saved edition of an album.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct ReleaseEdition {
    /// The record ID. MusicBrainz releases keep their MusicBrainz ID.
    pub id: Uuid,
    /// The release group, for an edition that belongs to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<Uuid>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Release status, such as "Official".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub barcode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Medium of the first disc, such as "CD".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deezer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apple: Option<String>,
    pub songs: Vec<EditionSong>,
}

/// The saved editions of the album behind a release or release group.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct ReleaseEditions {
    pub editions: Vec<ReleaseEdition>,
    /// Whether more editions are saved than this answer holds.
    #[serde(default)]
    pub more: bool,
}

/// A MusicBrainz release with a barcode.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct BarcodeRelease {
    pub id: Uuid,
    /// Its release group.
    pub group: Option<Uuid>,
    pub title: String,
    /// The credited names, in order.
    pub artists: Vec<String>,
}

#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct BarcodeReleases {
    pub releases: Vec<BarcodeRelease>,
}

/// Another recording of a recording's artist with a given title.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct RecordingVersion {
    pub id: Uuid,
    pub title: String,
    pub disambiguation: Option<String>,
    pub length_ms: Option<i64>,
    /// Titles of the albums whose releases hold it, at most 50.
    pub albums: Vec<String>,
}

#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct RecordingVersions {
    pub recordings: Vec<RecordingVersion>,
}

/// How many editions one answer holds.
pub const EDITIONS: usize = 60;

/// Official videos of an artist.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct ArtistVideos {
    pub artist_id: Uuid,
    /// The artist's own videos first, then those they appear in.
    pub videos: Vec<MusicVideo>,
}

/// One official video.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct MusicVideo {
    /// The YouTube video ID.
    pub youtube: String,
    pub title: String,
    /// The MusicBrainz video recording.
    pub recording: Uuid,
    /// The artist appears on a recording credited to another first.
    pub featured: bool,
}

/// A page of distinct video works and suggested matches. Only confirmed
/// works count toward a library's missing items.
#[derive(Serialize, JsonSchema, Debug, Clone, Deserialize)]
pub struct MusicVideoCatalog {
    pub artist_id: Uuid,
    pub confirmed: usize,
    pub candidates: usize,
    pub pending: bool,
    pub videos: Vec<VideoWork>,
    /// Offset for the next page, if any.
    pub next: Option<usize>,
}

/// One creative work. The ID names the strongest provider record. Each
/// source also carries its native identifier for reconciling later evidence.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct VideoWork {
    pub id: String,
    pub title: String,
    pub version: Option<String>,
    pub year: Option<i32>,
    pub length_ms: Option<i32>,
    pub featured: bool,
    pub candidate: bool,
    pub sources: Vec<VideoEvidence>,
}

#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct VideoEvidence {
    pub provider: String,
    pub external_id: String,
    pub url: Option<String>,
    pub youtube: Option<String>,
    pub channel: Option<String>,
    pub director: Option<String>,
    /// MusicBrainz audio recording when a provider verified a song link.
    pub song: Option<Uuid>,
}

/// Titles of music papers that name an artist, the newest first.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct ArtistNews {
    pub artist_id: Uuid,
    pub stories: Vec<NewsStory>,
}

/// A story of a paper. Name the paper, and link to the story.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct NewsStory {
    pub title: String,
    pub url: String,
    /// In UTC, RFC 3339.
    pub published_at: String,
    pub paper: String,
    pub paper_url: String,
}

/// What links an item to others beyond its record.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct ItemFacts {
    pub item_id: Uuid,
    /// Albums with the music of this film or series, the oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub soundtracks: Vec<FactItem>,
    /// Films and series whose music this album has.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub soundtrack_of: Vec<FactItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awards: Option<Awards>,
    /// The book, comic, game or film behind it, with its authors.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub based_on: Vec<FactItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filmed_in: Vec<FactItem>,
    /// Places and times that the story plays in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub set_in: Vec<FactItem>,
    /// Series with an explicit order, when known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub orders: Vec<FactOrder>,
    /// Where they come from. Name each beside its facts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<FactSource>,
}

#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct FactOrder {
    pub franchise: FactItem,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<FactItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<FactItem>,
}

#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct FactItem {
    /// Open Library work ID. An edition in the library can carry the same ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openlibrary_work: Option<String>,
    /// Its record here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Uuid>,
    /// `movie`, `show`, `person`, `album`, `artist`, `book`, `comic`, `game`,
    /// `place`, `time`, `collection` or `other`.
    pub kind: String,
    pub title: String,
    /// As `2026-12-28`, or only its beginning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Who made it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub people: Vec<FactItem>,
}

/// The prizes of a title or a person.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct Awards {
    pub won: u32,
    /// Those that it won are among them.
    pub nominated: u32,
    /// The newest first, at most 100. One that it won is there once.
    pub list: Vec<Award>,
}

#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct Award {
    /// With its category, such as `Academy Award for Best Picture`.
    pub name: String,
    /// `oscar`, `palme_dor`, `golden_lion`, `golden_bear`, `emmy`,
    /// `golden_globe`, `bafta`, `grammy`, `screen_actors_guild`, `cesar`,
    /// `annie`, `saturn`, `hugo` or `peabody`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    pub won: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
    /// The title that a person had it for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<FactItem>,
    /// The people who had it for this title.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub people: Vec<FactItem>,
}

#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct FactSource {
    /// The facts that it gave: `soundtracks`, or `wikidata` for all others.
    pub facts: String,
    pub name: String,
    pub url: String,
    pub license: String,
}

/// The concerts of an artist, as the sources that may be shown name them.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct ArtistConcerts {
    pub artist_id: Uuid,
    /// A source is being asked now. Ask again in a few seconds.
    pub reading: bool,
    /// Name each one with its link wherever its concerts show. Leave the link
    /// open to search engines, so without `nofollow`.
    pub sources: Vec<ConcertSource>,
    /// From today on, the next one first.
    pub coming: Vec<Concert>,
    /// Before today, the last one first.
    pub past: Vec<Concert>,
}

#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct ConcertSource {
    pub provider: String,
    pub name: String,
    /// The artist's page there.
    pub url: Option<String>,
    /// When it was read, in RFC 3339.
    pub read_at: String,
}

#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct Concert {
    pub provider: String,
    /// Its own ID at the source, the same in every answer.
    #[serde(default)]
    pub id: String,
    /// The date at the place, as `2026-12-28`.
    pub day: String,
    /// The moment it starts, in RFC 3339.
    pub starts_at: Option<String>,
    /// The same on the clocks of the place, as `20:00`.
    #[serde(default)]
    pub local_time: Option<String>,
    /// `planned`, `moved`, `postponed`, `cancelled` or `over`.
    pub status: String,
    pub title: Option<String>,
    pub tour: Option<String>,
    pub venue: Option<String>,
    pub city: Option<String>,
    /// Two capital letters.
    pub country: Option<String>,
    /// Its page there. A concert is not shown without it.
    pub url: Option<String>,
    /// What was played, in order. Empty when nobody wrote it down.
    pub songs: Vec<ConcertSong>,
}

#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct ConcertSong {
    pub title: String,
    /// Such as an encore.
    pub part: Option<String>,
    /// Of a cover.
    pub original_artist: Option<String>,
    pub note: Option<String>,
    /// Played from a tape, not by them.
    pub tape: bool,
}

/// What says that an album record is the artist's, among several of one name.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct MoveProof {
    pub artist_id: Uuid,
    /// The record is MusicBrainz's own and credits this artist.
    pub credited: bool,
    /// An album of the artist's shop pages is a release that MusicBrainz credits
    /// to the artist: by its ID, barcode, or title and number of songs.
    pub page_proven: bool,
    /// One is a release that MusicBrainz credits to another of the name.
    pub page_disputed: bool,
}

impl MoveProof {
    /// MusicBrainz credits the record so, or its releases prove the artist's
    /// shop pages and none speaks against them.
    pub fn holds(&self) -> bool {
        self.credited || self.page_proven && !self.page_disputed
    }
}

/// The artists of one name that share a credit with an artist. Exactly one is
/// a proof of who the guest is.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct ArtistGuests {
    pub artist_id: Uuid,
    /// MusicBrainz artists.
    pub guests: Vec<Uuid>,
}

/// Who is or was in a band, and which groups a person belongs to.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct ArtistMemberships {
    pub artist_id: Uuid,
    /// `person`, `group` or another MusicBrainz artist type, in lower case.
    pub kind: Option<String>,
    /// Current members first, then by the year they joined and by name.
    pub members: Vec<Membership>,
    /// The groups this artist belongs or belonged to, in the same order.
    pub groups: Vec<Membership>,
}

/// One artist on the other end of a membership, with all their periods combined.
#[derive(Serialize, JsonSchema, Debug, Clone, Default, Deserialize)]
pub struct Membership {
    /// Catalog UUID if assigned.
    pub id: Option<Uuid>,
    pub musicbrainz: Option<Uuid>,
    pub name: String,
    /// Instruments and voices. Empty when unknown.
    pub instruments: Vec<String>,
    /// Earliest known start: a year, month or day.
    pub began: Option<String>,
    /// Latest known end. Null for a current member and when unknown.
    pub ended: Option<String>,
    /// False for a past member. Null when the source does not say.
    pub current: Option<bool>,
    /// An original member.
    pub original: bool,
    /// `musicbrainz` or `discogs`.
    pub source: String,
}

#[derive(Serialize, JsonSchema, Debug, Clone, Deserialize)]
pub struct Discography {
    pub artist_id: Uuid,
    /// Newest release date first, then title. Undated groups come last.
    pub items: Vec<DiscographyItem>,
}

#[derive(Serialize, JsonSchema, Debug, Clone, Deserialize)]
pub struct DiscographyItem {
    /// Evidence strength from 0 to 100. Not a probability. Absent for ungrouped items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<u8>,
    pub title: String,
    pub category: String,
    pub date: Option<String>,
    pub aliases: Vec<String>,
    /// Evidence used for grouping these versions. This never changes identity.
    #[serde(default)]
    pub grouped_by: Vec<GroupingEvidence>,
    /// Editions with a local track list, in preference order.
    pub track_lists: Vec<Uuid>,
    /// Preferred detail first. Only these entries represent actual entities.
    pub versions: Vec<Link>,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum GroupingEvidence {
    SharedIdentity,
    AlbumLink,
    TitleAndYear,
    EditionLabel,
    CorroboratedYear,
    TrackSequence,
    ProductCode,
    LocalizedAlias,
    CrossScriptDate,
    OperatorReview,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
pub struct Movie {
    pub id: i64,
    pub title: String,
    pub original_title: Option<String>,
    pub release_date: Option<String>,
    pub overview: Option<String>,
    pub runtime: Option<i32>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    #[serde(default)]
    pub genres: Vec<Genre>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
pub struct Genre {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Serialize, JsonSchema, Clone, Deserialize)]
pub struct Snapshot {
    pub language: String,
    pub revision: i64,
    pub movie: Movie,
}

#[derive(Debug, Serialize, JsonSchema, Clone, Deserialize)]
#[cfg_attr(feature = "server", derive(sqlx::FromRow))]
pub struct Progress {
    pub entity_id: Option<Uuid>,
    /// queued, running, ready, missing or failed.
    pub state: String,
    pub attempts: i32,
    pub revision: i64,
    pub error_code: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema, Clone, Deserialize)]
pub struct Receipt {
    pub request_id: Uuid,
}

#[derive(Default, Deserialize, JsonSchema, Debug, Clone, Serialize)]
pub struct Search {
    /// Title, alias or provider ID. Up to 256 UTF-8 bytes.
    pub q: String,
    /// Filter by catalog kind. Omit to search across kinds.
    pub kind: Option<String>,
    pub year: Option<i32>,
    /// Language or locale, e.g. en-US (default), da-DK, fr-CA or ja-JP. Case-insensitive.
    pub language: Option<String>,
    /// Defaults to 20 results.
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<i64>,
    #[schemars(range(min = 0, max = 10000))]
    pub offset: Option<i64>,
    /// Search only what is saved here. Never ask or wait for the providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved: Option<bool>,
    /// As `saved`, for a caller that takes only records titled `q`. Music
    /// records that only have it as an alias or a part can be left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact: Option<bool>,
}

#[derive(Deserialize, JsonSchema, Debug, Clone, Serialize)]
pub struct Selection {
    /// The candidate token from a provider hit.
    pub candidate: Uuid,
}

#[derive(Default, Deserialize, JsonSchema, Debug, Clone, Serialize)]
pub struct LinkQuery {
    /// Language or locale, e.g. en-US (default), da-DK, fr-CA or ja-JP. Case-insensitive.
    pub language: Option<String>,
    /// Exact link relation, for example cast, season, episode, cour or store_track.
    pub relation: Option<String>,
    /// Match the scheme of an episode placement, for example thexem or tvdb.
    pub order: Option<String>,
    /// Match the season of that same placement. Season 0 contains specials.
    pub season: Option<i32>,
    /// Match the episode label of that same placement, such as 1 or S1.
    pub number: Option<String>,
    /// Defaults to 25 links.
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<i64>,
    /// Follow the returned next offset with the same filters and language. Restart if revision changes.
    #[schemars(range(min = 0, max = 100000))]
    pub offset: Option<i64>,
}

impl LinkQuery {
    /// Whether a link passes the filters. Every order, season and number has to
    /// be in the same placement.
    pub fn matches(&self, link: &Link) -> bool {
        self.relation.as_ref().is_none_or(|r| &link.relation == r)
            && ((self.order.is_none() && self.season.is_none() && self.number.is_none())
                || link.placements.iter().any(|p| {
                    self.order.as_ref().is_none_or(|order| &p.scheme == order)
                        && self.season.is_none_or(|season| p.season == season)
                        && self.number.as_ref().is_none_or(|n| &p.episode == n)
                }))
    }
}
