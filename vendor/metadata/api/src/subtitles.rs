//! Installation-private subtitle requests. No paths, provider URLs or credentials.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum SubtitleRequest {
    Status,
    Search {
        identity: SubtitleIdentity,
        moviehash: Option<String>,
        language: String,
        hearing_impaired: bool,
        forced: bool,
    },
    Acquire {
        choice: Uuid,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubtitleIdentity {
    Movie {
        tmdb: u64,
    },
    Episode {
        series: u64,
        season: u32,
        episode: u32,
    },
    ImdbMovie {
        imdb: u64,
    },
    ImdbEpisode {
        series: u64,
        season: u32,
        episode: u32,
    },
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
pub struct SubtitleCandidate {
    pub choice: Uuid,
    pub release: String,
    pub fingerprint: bool,
    pub trusted: bool,
    pub downloads: u64,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SubtitleReply {
    Disabled,
    CredentialsRejected,
    Ready,
    Matches { candidates: Vec<SubtitleCandidate> },
    Downloaded { srt: String, remaining: Option<u32> },
    Expired,
    Limited { retry_seconds: u64 },
    Quota { retry_seconds: u64 },
    InvalidSubtitle,
    Unavailable,
}
