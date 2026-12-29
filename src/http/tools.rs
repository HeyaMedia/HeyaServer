//! What the assistant and the radio host can ask of the library.

use super::{ApiError, client::Session};
use axum::http::StatusCode;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

/// For whom a tool runs, and how far it may go.
#[derive(Clone)]
pub struct Caller {
    pub session: Session,
    pub change: Change,
    /// Whether the tools may read what the account played and watched.
    pub history: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Change {
    /// Read only.
    None,
    /// A new playlist is a proposal, which the person saves or not.
    Propose,
    /// Save at once.
    Save,
}

/// A tool as a model sees it.
pub struct Tool {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    /// JSON Schema. Every object names all its properties as required and takes
    /// no others; one that can be left out also takes null.
    pub input: Value,
    /// Whether the tool changes something for this caller.
    pub changes: bool,
}

#[derive(Debug, Default)]
pub struct Answer {
    /// For the model.
    pub value: Value,
    /// The titles in the answer, for a client that shows its own rows.
    pub found: Vec<Found>,
    pub proposal: Option<Proposal>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// song, album, artist, playlist, film, show, season or episode.
    pub kind: &'static str,
    pub id: Uuid,
}

/// A playlist that nobody has saved yet.
#[derive(Debug)]
pub struct Proposal {
    pub name: String,
    pub songs: Vec<Uuid>,
    pub why: Option<String>,
}

/// Why a call did nothing. The message is for the model, so it says what to do.
#[derive(Debug)]
pub struct Refusal {
    /// unknown_tool, invalid_arguments, not_allowed, not_found, busy or unavailable.
    pub code: &'static str,
    pub message: String,
}

impl Refusal {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn arguments(message: impl Into<String>) -> Self {
        Self::new("invalid_arguments", message)
    }

    pub fn missing(message: impl Into<String>) -> Self {
        Self::new("not_found", message)
    }
}

impl From<ApiError> for Refusal {
    fn from(error: ApiError) -> Self {
        let (status, problem) = error.into_problem();
        match status {
            StatusCode::NOT_FOUND => {
                Self::missing("There is nothing with this ID, or the account cannot open it.")
            }
            StatusCode::BAD_REQUEST => {
                Self::arguments(format!("Heya refused these values: {}.", problem.code))
            }
            StatusCode::FORBIDDEN => Self::new("not_allowed", "The account may not do this."),
            StatusCode::CONFLICT => Self::new(
                "busy",
                "Something else changed this at the same time. Read it again, then repeat the call.",
            ),
            StatusCode::TOO_MANY_REQUESTS => Self::new(
                "busy",
                "The server is busy. Wait a moment, then repeat the call.",
            ),
            _ => {
                tracing::error!(code = problem.code, "a tool failed");
                Self::new("unavailable", "The server cannot answer this now.")
            }
        }
    }
}

impl From<sqlx::Error> for Refusal {
    fn from(error: sqlx::Error) -> Self {
        ApiError::from(error).into()
    }
}

pub type Outcome = Result<Answer, Refusal>;

/// The browse routes supply the tools when the assistant routes are built.
pub trait Tools: Send + Sync + 'static {
    fn list(caller: &Caller) -> Vec<Tool>;
    fn call(
        pool: &PgPool,
        caller: &Caller,
        name: &str,
        arguments: Value,
    ) -> impl Future<Output = Outcome> + Send;
}
