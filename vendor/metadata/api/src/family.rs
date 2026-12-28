//! How songs belong together: versions of one work, remixes and samples.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// MusicBrainz IDs of the recordings to read the families of.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct FamilyRequest {
    pub recordings: Vec<Uuid>,
}

/// The songs that belong to one recording.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SongFamily {
    /// The works that the recording performs, with what others made of them.
    pub works: Vec<WorkVersions>,
    pub links: Vec<SongLinks>,
}

/// The recordings of one work by other artists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkVersions {
    pub id: Uuid,
    pub title: String,
    /// MusicBrainz marks the recording itself as a cover.
    pub cover: bool,
    /// The first recording, by any artist. Only set when MusicBrainz marks
    /// others as covers and the earliest one is by one artist only.
    pub original: Option<SongVersion>,
    /// How many other artists recorded the work.
    pub total: u32,
    /// One recording for each other artist, the most released one first.
    pub items: Vec<SongVersion>,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SongLink {
    Samples,
    SampledBy,
    RemixOf,
    Remixes,
    MashesUp,
    MashedUpIn,
}

/// The recordings that one kind of link leads to, the most released one first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SongLinks {
    pub kind: SongLink,
    pub total: u32,
    pub items: Vec<SongVersion>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SongVersion {
    /// The MusicBrainz recording ID.
    pub id: Uuid,
    pub title: String,
    pub artists: Vec<SongArtist>,
    /// The year of its first dated release.
    pub year: Option<i16>,
    /// How many tracks of releases have it.
    pub releases: u32,
    /// What MusicBrainz says about a version, such as `cover`, `live` or `instrumental`.
    pub marks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SongArtist {
    /// The MusicBrainz artist ID.
    pub id: Uuid,
    /// The name as credited.
    pub name: String,
}

/// Where a recording or a release was made.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MadeAt {
    /// `recorded`, `mixed`, `mastered`, `produced` or `engineered`.
    pub role: String,
    /// The MusicBrainz ID of the place, or of the area if `area` is true.
    pub id: Uuid,
    pub name: String,
    pub area: bool,
    /// The city or region that the place lies in.
    pub city: Option<String>,
}

/// A label that a release names.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReleaseLabel {
    /// The MusicBrainz label ID.
    pub id: Uuid,
    pub name: String,
    pub catalog_number: Option<String>,
}
