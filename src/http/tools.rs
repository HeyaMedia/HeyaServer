//! What a language model may do here: find, read, make and play. MCP and Heya's
//! own assistant call the same tools. Each call runs as one account, through the
//! functions behind Heya's own routes, so it sees and changes exactly what the
//! account can.
//!
//! No tool deletes media or a playlist, changes files or settings, or reads
//! what another account did. An answer holds no path, account name or address.

mod find;
mod make;
mod play;
mod read;
mod rows;

use axum::http::StatusCode;
use schemars::{JsonSchema, generate::SchemaSettings};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{ApiError, client::Session};

/// The most rows of one answer.
const MOST: usize = 50;

/// For whom a tool runs, and how far it may go.
#[derive(Clone)]
pub(in crate::http) struct Caller {
    pub(in crate::http) session: Session,
    pub(in crate::http) change: Change,
    /// Whether the tools may read what the account played and watched.
    pub(in crate::http) history: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::http) enum Change {
    /// Read only.
    None,
    /// A new playlist is a proposal, which the person saves or not.
    Propose,
    /// Save at once.
    Save,
}

/// A tool as a model sees it.
pub(in crate::http) struct Tool {
    pub(in crate::http) name: &'static str,
    pub(in crate::http) title: &'static str,
    pub(in crate::http) description: &'static str,
    /// JSON Schema. Every object names all its properties as required and takes
    /// no others; one that can be left out also takes null.
    pub(in crate::http) input: Value,
    /// Whether the tool changes something for this caller.
    pub(in crate::http) changes: bool,
}

#[derive(Debug, Default)]
pub(in crate::http) struct Answer {
    /// For the model.
    pub(in crate::http) value: Value,
    /// The titles in the answer, for a client that shows its own rows.
    pub(in crate::http) found: Vec<Found>,
    pub(in crate::http) proposal: Option<Proposal>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::http) struct Found {
    /// song, album, artist, playlist, film, show, season or episode.
    pub(in crate::http) kind: &'static str,
    pub(in crate::http) id: Uuid,
}

/// A playlist that nobody has saved yet.
#[derive(Debug)]
pub(in crate::http) struct Proposal {
    pub(in crate::http) name: String,
    pub(in crate::http) songs: Vec<Uuid>,
    pub(in crate::http) why: Option<String>,
}

/// Why a call did nothing. The message is for the model, so it says what to do.
#[derive(Debug)]
pub(in crate::http) struct Refusal {
    /// unknown_tool, invalid_arguments, not_allowed, not_found, busy or unavailable.
    pub(in crate::http) code: &'static str,
    pub(in crate::http) message: String,
}

impl Refusal {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn arguments(message: impl Into<String>) -> Self {
        Self::new("invalid_arguments", message)
    }

    fn missing(message: impl Into<String>) -> Self {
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

type Outcome = Result<Answer, Refusal>;

/// One of the tools, before it is known who asks.
struct Entry {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    input: fn() -> Value,
    /// The least that a caller must be allowed.
    needs: Change,
    /// Reads what the account played, so it is not there without that leave.
    history: bool,
    /// Properties that do.
    history_fields: &'static [&'static str],
}

const TOOLS: &[Entry] = &[
    find::SEARCH,
    find::SONGS,
    find::SIMILAR,
    find::GENRES,
    find::TITLES,
    find::NEXT_EPISODES,
    read::TITLE,
    read::PLAYLISTS,
    read::PLAYLIST,
    read::STATISTICS,
    make::CREATE,
    make::CHANGE,
    make::ORDER,
    make::LOVE,
    play::PLAYERS,
    play::SONGS,
];

impl Entry {
    fn open_to(&self, caller: &Caller) -> bool {
        caller.change >= self.needs && (caller.history || !self.history)
    }
}

/// The tools that this caller may use, always in the same order.
pub(in crate::http) fn list(caller: &Caller) -> Vec<Tool> {
    TOOLS
        .iter()
        .filter(|tool| tool.open_to(caller))
        .map(|tool| {
            let mut input = (tool.input)();
            if !caller.history {
                for field in tool.history_fields {
                    if let Some(properties) = input["properties"].as_object_mut() {
                        properties.remove(*field);
                    }
                    if let Some(required) = input["required"].as_array_mut() {
                        required.retain(|name| name != field);
                    }
                }
            }
            Tool {
                name: tool.name,
                title: tool.title,
                description: tool.description,
                input,
                changes: tool.needs != Change::None && caller.change == Change::Save,
            }
        })
        .collect()
}

/// Run one tool. Whatever a model makes up gets a [`Refusal`].
pub(in crate::http) async fn call(
    pool: &PgPool,
    caller: &Caller,
    name: &str,
    arguments: Value,
) -> Outcome {
    let Some(tool) = TOOLS.iter().find(|tool| tool.name == name) else {
        return Err(Refusal::new(
            "unknown_tool",
            "There is no tool with this name.",
        ));
    };
    if !tool.open_to(caller) {
        return Err(Refusal::new(
            "not_allowed",
            if tool.history && !caller.history {
                "The person has not allowed the use of what they played."
            } else {
                "This access may only read."
            },
        ));
    }
    if !caller.history
        && let Some(field) = tool
            .history_fields
            .iter()
            .find(|field| !arguments[**field].is_null())
    {
        return Err(Refusal::new(
            "not_allowed",
            format!("Leave out {field}: the person has not allowed the use of what they played."),
        ));
    }
    match tool.name {
        "search" => find::search(pool, caller, given(arguments)?).await,
        "find_songs" => find::songs(pool, caller, given(arguments)?).await,
        "similar_music" => find::similar(pool, caller, given(arguments)?).await,
        "list_genres" => find::genres(pool, caller, given(arguments)?).await,
        "find_films_and_shows" => find::titles(pool, caller, given(arguments)?).await,
        "next_episodes" => find::next_episodes(pool, caller, given(arguments)?).await,
        "get_title" => read::title(pool, caller, given(arguments)?).await,
        "list_playlists" => read::playlists(pool, caller, given(arguments)?).await,
        "get_playlist" => read::playlist(pool, caller, given(arguments)?).await,
        "my_statistics" => read::statistics(pool, caller, given(arguments)?).await,
        "create_playlist" => make::create(pool, caller, given(arguments)?).await,
        "change_playlist" => make::change(pool, caller, given(arguments)?).await,
        "order_playlist" => make::order(pool, caller, given(arguments)?).await,
        "set_loved" => make::love(pool, caller, given(arguments)?).await,
        "list_players" => play::players(caller, given(arguments)?),
        "play_songs" => play::songs(pool, caller, given(arguments)?).await,
        _ => Err(Refusal::new(
            "unknown_tool",
            "There is no tool with this name.",
        )),
    }
}

/// The arguments as the tool takes them. No arguments are the same as `{}`.
fn given<T: DeserializeOwned>(arguments: Value) -> Result<T, Refusal> {
    let arguments = if arguments.is_null() {
        json!({})
    } else {
        arguments
    };
    serde_json::from_value(arguments)
        .map_err(|error| Refusal::arguments(format!("The arguments do not fit: {error}.")))
}

/// The schema of a tool's arguments, in the narrow form that OpenAI's strict
/// mode takes and MCP takes too.
fn schema<T: JsonSchema>() -> Value {
    let settings = SchemaSettings::draft2020_12().with(|s| {
        s.inline_subschemas = true;
        s.meta_schema = None;
    });
    let mut schema = settings
        .into_generator()
        .into_root_schema_for::<T>()
        .to_value();
    narrow(&mut schema);
    if let Some(root) = schema.as_object_mut() {
        root.remove("description");
        root.entry("properties").or_insert_with(|| json!({}));
        root.insert("additionalProperties".into(), false.into());
    }
    schema
}

fn narrow(schema: &mut Value) {
    let Some(object) = schema.as_object_mut() else {
        if let Some(list) = schema.as_array_mut() {
            list.iter_mut().for_each(narrow);
        }
        return;
    };
    for word in ["title", "format", "default", "minimum", "maximum"] {
        // A property can have such a name; only words of the schema are plain.
        if object.get(word).is_some_and(|value| !value.is_object()) {
            object.remove(word);
        }
    }
    // Providers take a choice between shapes in this form only.
    if let Some(choices) = object.remove("oneOf") {
        object.insert("anyOf".into(), choices);
    }
    if let Some(names) = object
        .get("properties")
        .and_then(Value::as_object)
        .map(|all| all.keys().cloned().collect::<Vec<_>>())
    {
        object.insert("required".into(), names.into());
        object.insert("additionalProperties".into(), false.into());
    }
    object.values_mut().for_each(narrow);
}

/// The rows that a call asks for: at most [`MOST`], and `usual` without a wish.
fn rows_wanted(limit: Option<u32>, usual: usize) -> usize {
    limit.map_or(usual, |limit| (limit as usize).clamp(1, MOST))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(change: Change, history: bool) -> Caller {
        Caller {
            session: Session::nobody(),
            change,
            history,
        }
    }

    fn names(caller: &Caller) -> Vec<&'static str> {
        list(caller).iter().map(|tool| tool.name).collect()
    }

    /// Each object takes only what it names, and names all of it as required.
    /// Strict providers know no `oneOf`.
    fn strict(schema: &Value) {
        if let Some(properties) = schema["properties"].as_object() {
            assert_eq!(schema["additionalProperties"], false, "{schema}");
            assert!(!schema.to_string().contains("\"oneOf\""), "{schema}");
            let required = schema["required"].as_array().map_or(0, Vec::len);
            assert_eq!(required, properties.len(), "{schema}");
        }
        match schema {
            Value::Object(object) => {
                assert!(!object.contains_key("$ref"), "{schema}");
                object.values().for_each(strict);
            }
            Value::Array(list) => list.iter().for_each(strict),
            _ => {}
        }
    }

    #[test]
    fn a_caller_sees_only_what_it_may_use() {
        let read = names(&caller(Change::None, true));
        assert!(read.contains(&"find_songs") && read.contains(&"my_statistics"));
        assert!(!read.contains(&"create_playlist") && !read.contains(&"play_songs"));
        let propose = names(&caller(Change::Propose, false));
        assert!(propose.contains(&"create_playlist"));
        assert!(!propose.contains(&"change_playlist") && !propose.contains(&"list_players"));
        assert!(!propose.contains(&"my_statistics") && !propose.contains(&"next_episodes"));
        assert_eq!(names(&caller(Change::Save, true)).len(), TOOLS.len());
        assert!(
            list(&caller(Change::Propose, true))
                .iter()
                .all(|tool| !tool.changes)
        );
    }

    #[test]
    fn every_schema_is_strict() {
        for history in [true, false] {
            for tool in list(&caller(Change::Save, history)) {
                assert_eq!(tool.input["type"], "object", "{}", tool.name);
                assert!(tool.input["properties"].is_object(), "{}", tool.name);
                strict(&tool.input);
                let text = tool.input.to_string();
                assert_eq!(
                    text.contains("not_played_days"),
                    history && tool.name == "find_songs"
                );
            }
        }
    }

    #[tokio::test]
    async fn what_a_model_makes_up_is_refused() {
        let pool = PgPool::connect_lazy("postgres://127.0.0.1:1/unreachable").unwrap();
        let refused = |caller: Caller, name: &'static str, arguments: Value| {
            let pool = pool.clone();
            async move {
                call(&pool, &caller, name, arguments)
                    .await
                    .unwrap_err()
                    .code
            }
        };
        let all = caller(Change::Save, true);
        assert_eq!(refused(all.clone(), "rm", json!({})).await, "unknown_tool");
        for arguments in [
            json!(3),
            json!([]),
            json!({"id": "x"}),
            json!({"colour": 1}),
        ] {
            let code = refused(all.clone(), "get_title", arguments).await;
            assert_eq!(code, "invalid_arguments");
        }
        let reader = caller(Change::None, false);
        let songs = json!({"name": "x", "songs": []});
        assert_eq!(
            refused(reader.clone(), "create_playlist", songs).await,
            "not_allowed"
        );
        let shy = json!({"not_played_days": 30});
        assert_eq!(
            refused(reader.clone(), "find_songs", shy).await,
            "not_allowed"
        );
        assert_eq!(
            refused(reader, "my_statistics", json!({})).await,
            "not_allowed"
        );
    }
}
