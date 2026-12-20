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
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct CompletionPage {
    pub stream_id: Uuid,
    pub head: i64,
    pub next: i64,
    /// Lookups that transitioned from pending to a terminal outcome.
    /// Immediate outcomes are returned by submission and lookup status.
    pub completions: Vec<Completion>,
}
