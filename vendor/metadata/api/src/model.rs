use std::collections::BTreeMap;

use crate::{MadeAt, ReleaseLabel};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub type Claims = BTreeMap<String, String>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Rating {
    pub source: String,
    pub system: String,
    pub value: f64,
    pub scale: f64,
    pub votes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Image {
    pub id: String,
    pub source: String,
    pub category: String,
    /// Full-size provider URL or TMDB file path. Independent of catalogue display size.
    pub path: String,
    /// Optional provider-supplied preview, when the URL cannot be built from the full-size path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail: Option<String>,
    pub language: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Fanart.tv upvotes. A missing count is distinct from a reported zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub likes: Option<u32>,
    /// How many TMDB users voted for the picture, when any did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub votes: Option<u32>,
    /// Their average out of ten.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
pub struct Reference {
    /// Catalog kind of the target when the reference can be opened as a record.
    pub kind: String,
    pub scheme: String,
    pub value: String,
}

/// Strongest occurrence of an outgoing recommendation from one provider.
/// The reference stays in that provider's original namespace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RecommendationSource {
    pub provider: String,
    pub target: Reference,
    pub rank: u32,
    pub score: Option<f64>,
}

/// What a shop says of a song's words. No value: no shop says.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Explicit {
    NotExplicit,
    /// An edition with the explicit words taken out.
    Clean,
    Explicit,
}

impl Explicit {
    pub fn name(self) -> &'static str {
        match self {
            Self::NotExplicit => "not_explicit",
            Self::Clean => "clean",
            Self::Explicit => "explicit",
        }
    }

    pub fn named(name: &str) -> Option<Self> {
        [Self::NotExplicit, Self::Clean, Self::Explicit]
            .into_iter()
            .find(|mark| mark.name() == name)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Link {
    pub source: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub titles: Claims,
    pub relation: String,
    pub title: String,
    /// Primary release format, independent of classifications such as soundtrack.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_type: Option<String>,
    /// Provider reference. Use its scheme and value as an entry in discovery ids.
    pub target: Option<Reference>,
    /// Catalog UUID if assigned. The target may still require an explicit fetch.
    pub entity_id: Option<Uuid>,
    pub role: Option<String>,
    pub character: Option<String>,
    pub medium: Option<i32>,
    pub track_number: Option<String>,
    pub duration_ms: Option<i64>,
    pub credits: Vec<Credit>,
    pub external_ids: Claims,
    /// Known numbering for the linked episode. These do not replace the target ID.
    pub placements: Vec<Placement>,
    pub position: Option<i32>,
    /// Native similarity or recommendation score. Scales vary by source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    /// Evidence behind a combined recommendation, with one vote per source.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub recommendation_sources: Vec<RecommendationSource>,
    pub date: Option<String>,
    pub image: Option<String>,
    /// Optional provider preview for the linked item. The image field retains the full path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_thumbnail: Option<String>,
    /// Origin of the linked item's image if it differs from the link provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_source: Option<String>,
    /// Fanart.tv upvotes for the linked image, such as a release-group cover.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_likes: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overview: Option<String>,
    /// Of a song: this release's track where its list says, else the recording.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit: Option<Explicit>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Film {
    pub budget: Option<u64>,
    pub revenue: Option<u64>,
    pub runtime: Option<i32>,
    pub status: Option<String>,
    pub tagline: Option<String>,
    pub original_language: Option<String>,
    pub countries: Vec<String>,
    pub languages: Vec<String>,
    pub keywords: Vec<String>,
    pub homepage: Option<String>,
    pub releases: Vec<ReleaseEvent>,
    pub popularity: Option<f64>,
    pub adult: Option<bool>,
    pub animation: Option<bool>,
}

#[derive(
    Debug, Default, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
pub struct ReleaseEvent {
    pub region: String,
    pub date: Option<String>,
    pub certification: Option<String>,
    pub format: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Detail {
    Movie(Film),
    Person(Person),
    Tv(Series),
    Anime(Series),
    Season(Season),
    AnimeSeason(Season),
    Episode(Episode),
    AnimeEpisode(Episode),
    /// Collection members are exposed as links. This variant omits data.
    Collection,
    Artist(Artist),
    ReleaseGroup(Album),
    Release(Release),
    Recording(Recording),
    Work(Work),
    Book(crate::BookDetails),
    Audiobook(crate::BookDetails),
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Evidence {
    pub source: String,
    pub language: Option<String>,
    pub rule: String,
}

/// JustWatch data via TMDb. Show the attribution alongside any offers.
/// Regions share one provider directory per movie or series.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct WatchAvailability {
    pub attribution: String,
    pub providers: BTreeMap<String, WatchProvider>,
    pub regions: BTreeMap<String, WatchRegion>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct WatchProvider {
    pub name: String,
    pub logo_path: Option<String>,
    /// Verified movie or series homepage for this service. Use for streaming
    /// only when this provider is listed for the viewer's country.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct WatchRegion {
    /// TMDb's regional watch page, shared by all offers in this market.
    pub url: String,
    /// Provider IDs in display order, grouped by stream, free, ads, rent or buy.
    pub offers: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Record {
    pub id: Uuid,
    /// Language of the stored edition used for revision and batch tracking.
    /// Title and overview can use other languages, reported in evidence.
    pub language: String,
    pub ids: Claims,
    pub title: String,
    pub original_title: Option<String>,
    pub overview: Option<String>,
    pub aliases: Vec<String>,
    /// The names of an artist: its title, aliases and translations, without
    /// the search hints of MusicBrainz, which are misspellings and other
    /// things that people type. A search hint that a credit or a legal name
    /// also gives is a name. Only artists have this list. A record without it
    /// says nothing about which of its aliases are names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub names: Option<Vec<String>>,
    pub date: Option<String>,
    pub genres: Vec<String>,
    /// How the music feels, from a fixed list: `Happy`, `Energetic`, `Angry`,
    /// `Intense`, `Epic`, `Dreamy`, `Relaxed`, `Reflective`, `Dark`, `Sad` or
    /// `Romantic`. Only music records have them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub moods: Vec<String>,
    #[serde(default)]
    pub lyrics: Option<Lyrics>,
    #[serde(default)]
    pub metrics: BTreeMap<String, u64>,
    pub ratings: Vec<Rating>,
    pub artwork: Vec<Image>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<WatchAvailability>,
    pub detail: Detail,
    pub counts: BTreeMap<String, usize>,
    pub evidence: BTreeMap<String, Evidence>,
    pub policy: u32,
    /// Only a name from a list so far: no provider was asked about it, so most
    /// of the record is missing. A read of it by itself asks. A holder of a
    /// fuller record keeps that one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub listed: bool,
    /// The first answers about seasons of this series are still on their way,
    /// so episodes are missing. It takes seconds for each season. Read the
    /// record again later, without a tag. It says nothing about a season that
    /// no provider has episodes of.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub filling: bool,
}

#[derive(Debug, Serialize, JsonSchema, Clone, Deserialize)]
pub struct Edition {
    /// Content revision for record.id in record.language.
    pub revision: i64,
    /// Saved locales with a title or overview. "und" offers a distinct untagged original title.
    #[serde(default)]
    pub available_languages: Vec<String>,
    pub record: Record,
}

#[derive(Debug, Serialize, JsonSchema, Clone, Deserialize)]
#[cfg_attr(feature = "server", derive(sqlx::FromRow))]
pub struct SourceState {
    pub provider: String,
    pub external: String,
    pub language: String,
    pub state: String,
    pub attempts: i32,
    pub error_code: Option<String>,
    pub fresh: bool,
    pub revision: i64,
    pub adapter: i32,
    pub checked_at: Option<i64>,
    pub observed_title: Option<String>,
    pub observed_date: Option<String>,
    pub deferred: bool,
    pub deadline: Option<i64>,
    pub digest: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema, Clone, Deserialize)]
pub struct Explanation {
    pub result: Edition,
    pub sources: Vec<SourceState>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Person {
    pub birth_place: Option<String>,
    pub died: Option<String>,
    pub department: Option<String>,
    pub homepage: Option<String>,
    pub gender: Option<i32>,
    pub popularity: Option<f64>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Series {
    pub original_language: Option<String>,
    pub status: Option<String>,
    pub format: Option<String>,
    pub in_production: Option<bool>,
    pub last_air_date: Option<String>,
    pub seasons: Option<i32>,
    /// Validated TheXEM seasons for anime published as a single TMDB season.
    /// The inclusive episode ranges address the original TMDB season 1.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub season_order: Vec<SeasonRange>,
    pub episodes: Option<i32>,
    pub runtimes: Vec<i32>,
    pub languages: Vec<String>,
    pub countries: Vec<String>,
    pub keywords: Vec<String>,
    pub certifications: Claims,
    pub homepage: Option<String>,
    pub next_air_date: Option<String>,
    /// Original broadcast and streaming schedule, independent of regional offers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broadcast: Option<Broadcast>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Broadcast {
    pub network: Option<String>,
    pub web_channel: Option<String>,
    pub country: Option<String>,
    pub timezone: Option<String>,
    pub days: Vec<String>,
    /// Local wall time as HH:MM. Absent when the provider gives no time.
    pub time: Option<String>,
    pub previous: Option<ScheduledEpisode>,
    pub next: Option<ScheduledEpisode>,
    pub official_site: Option<String>,
    pub source_url: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ScheduledEpisode {
    pub season: Option<i32>,
    pub number: Option<i32>,
    pub title: Option<String>,
    pub date: Option<String>,
    /// TVmaze timestamp including UTC offset when known.
    pub airstamp: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SeasonRange {
    /// Persistent catalog record for this mapped season.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<Uuid>,
    pub season: i32,
    pub first_episode: i32,
    pub last_episode: i32,
    pub anidb_id: Option<String>,
    pub date: Option<String>,
    pub poster: Option<String>,
}

impl SeasonRange {
    pub fn contains(&self, n: i32) -> bool {
        (self.first_episode..=self.last_episode).contains(&n)
    }

    pub fn episode_count(&self) -> i32 {
        self.last_episode - self.first_episode + 1
    }
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Season {
    /// Provider's parent series ID. Treat it as a string.
    pub series_id: String,
    pub number: i32,
    pub episode_count: Option<i32>,
    /// Entry scoped to this part of the series. Never an identifier for the full series.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anidb_entry: Option<String>,
}
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Episode {
    /// Provider's parent series ID. Treat it as a string.
    pub series_id: String,
    pub season: i32,
    pub episode: i32,
    pub category: Option<String>,
    pub production_code: Option<String>,
    pub runtime: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
pub struct Placement {
    pub scheme: String,
    pub season: i32,
    pub episode: String,
    pub absolute: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Artist {
    pub category: Option<String>,
    pub gender: Option<String>,
    pub sort_name: Option<String>,
    pub area: Option<String>,
    pub country: Option<String>,
    pub ended: Option<bool>,
    pub end_date: Option<String>,
    pub disambiguation: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Album {
    pub primary_type: Option<String>,
    pub secondary_types: Vec<String>,
    pub disambiguation: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Medium {
    pub position: i32,
    pub format: Option<String>,
    pub title: Option<String>,
    pub track_count: Option<i32>,
    pub disc_ids: Vec<String>,
}
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Release {
    /// What the release is: album, single or EP, as its store or its group says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_type: Option<String>,
    pub barcode: Option<String>,
    pub country: Option<String>,
    pub script: Option<String>,
    pub language: Option<String>,
    pub status: Option<String>,
    pub media: Vec<Medium>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Recording {
    pub duration_ms: Option<i64>,
    pub video: Option<bool>,
    pub isrcs: Vec<String>,
    pub disambiguation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit: Option<Explicit>,
}
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Work {
    pub category: Option<String>,
    pub iswcs: Vec<String>,
    pub languages: Vec<String>,
}
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Credit {
    pub name: String,
    pub id: Option<String>,
    pub join_phrase: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Lyrics {
    pub id: String,
    pub instrumental: bool,
    pub plain_sha256: Option<String>,
    pub synced_sha256: Option<String>,
    /// LRCLIB availability only. Older index entries have no word timing flag.
    #[serde(default)]
    pub has_plain: bool,
    #[serde(default)]
    pub has_synced: bool,
    pub has_word_sync: Option<bool>,
}

/// MusicBrainz IDs of the recordings and releases to read credits for.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct CreditRequest {
    pub recordings: Vec<Uuid>,
    pub releases: Vec<Uuid>,
}

/// Credits by MusicBrainz ID. An ID with no credits is absent.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct CreditPage {
    pub recordings: BTreeMap<Uuid, RecordingCredits>,
    /// Credits that apply to a whole release.
    pub releases: BTreeMap<Uuid, Vec<ArtistRole>>,
    /// Where whole releases were made.
    pub release_places: BTreeMap<Uuid, Vec<MadeAt>>,
    /// The labels that releases name.
    pub labels: BTreeMap<Uuid, Vec<ReleaseLabel>>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct RecordingCredits {
    pub credits: Vec<ArtistRole>,
    /// The works that the recording performs, with their writers.
    pub works: Vec<PerformedWork>,
    /// Where the recording was made.
    pub places: Vec<MadeAt>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PerformedWork {
    pub id: Uuid,
    pub title: String,
    pub credits: Vec<ArtistRole>,
    /// What MusicBrainz says about this version, such as `cover`, `live` or `instrumental`.
    #[serde(default)]
    pub marks: Vec<String>,
}

/// One MusicBrainz artist relationship.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ArtistRole {
    /// The relationship type, such as `producer`, `instrument` or `composer`.
    pub role: String,
    /// Instruments, voices and qualifiers such as `guest`, as credited.
    pub attributes: Vec<String>,
    /// The name as credited on this relationship.
    pub name: String,
    /// The MusicBrainz artist ID.
    pub artist: Uuid,
}
