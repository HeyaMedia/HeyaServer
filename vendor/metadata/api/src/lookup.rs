use super::{Discovery, Hit};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Submit one local intent. Retries reuse the same key and payload.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Lookup {
    /// A non-nil UUID unique to this intent and installation.
    pub key: Uuid,
    pub evidence: Discovery,
    /// Token from this installation's provider search. Supply a fresh key and
    /// evidence.kind, and omit entity_id, evidence.ids and evidence.query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<Uuid>,
    /// Catalog UUID from a local hit. Supply a fresh key and evidence.kind,
    /// and omit candidate, evidence.ids and evidence.query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<Uuid>,
    /// Distinct kind-specific sections to request explicitly. The worker also
    /// fills missing sections from configured providers using verified IDs.
    #[serde(default)]
    pub sections: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LookupState {
    Pending,
    Ready,
    NeedsSelection,
    NoMatch,
    Failed,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct LookupResult {
    /// Private lookup ID used by lookup status, independent of provider receipts.
    pub request_id: Uuid,
    pub state: LookupState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<Hit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct Completion {
    pub seq: i64,
    pub result: LookupResult,
}
/// The limits of one installation and what it has open now. Lookup answers
/// repeat them in the Heya-Queue-Open, Heya-Queue-Limit, Heya-Request-Limit
/// and Heya-Requests-Remaining headers.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema)]
pub struct ClientLimits {
    /// Requests of this installation that are waiting on providers.
    pub queue_open: u32,
    /// A lookup that needs a new provider request is refused from this many
    /// on. Lookups answered from what the service holds or already asks are not.
    pub queue_limit: u32,
    /// Requests being served now.
    pub requests_open: u32,
    /// Requests this installation may have in progress at once.
    pub request_limit: u32,
}

/// A provider that the service does not ask at the moment. Items that need it
/// wait, and go on by themselves when it is asked again.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct StoppedProvider {
    pub provider: String,
    /// `key_rejected`, `operator`, `requests_refused`, `rate_limited`,
    /// `provider_quota`, `mapping_unavailable` or `banned`. Null when unknown.
    pub reason: Option<String>,
    /// When this stop began, in RFC 3339.
    pub since: Option<String>,
    /// When it is asked again, in RFC 3339. Null when an operator has to act.
    pub until: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct CompletionPage {
    pub stream_id: Uuid,
    pub head: i64,
    pub next: i64,
    /// Lookups that transitioned from pending to a terminal outcome.
    /// Immediate outcomes are returned by submission and lookup status.
    pub completions: Vec<Completion>,
}
