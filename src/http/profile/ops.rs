use std::{
    collections::{BTreeMap, HashMap, HashSet},
    hash::{Hash, Hasher},
};

use axum::{
    Json,
    extract::{
        Path, State,
        rejection::{JsonRejection, PathRejection},
    },
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, TimeDelta, Utc};
use rand_core::{OsRng, RngCore};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use uuid::{Uuid, Variant};

use super::{
    ApiError, Page, SectionPath, Session, TimedProblem, bump_revision, conflict, current_revision,
    entry::{
        Entry, MAX_ITEMS, NamedList, Playlist, Queue, QueuePurpose, QueueShuffle, Section,
        visible_members,
    },
    hidden, invalid, limit, lists,
    media::{Media, Reference, Role},
    page, read_committed, revision, sharing, snapshot, timed_problem,
};
use crate::http::client::SmartRules;

#[derive(Deserialize, Serialize, JsonSchema)]
pub struct Input {
    op_id: Uuid,
    expected_revision: Option<String>,
    #[serde(flatten)]
    action: Action,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Create {
        name: Option<String>,
        #[serde(default)]
        items: Vec<String>,
        /// Pick by rules, in place of items: songs for a playlist, movies and
        /// series (rules with `media`) for a list.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rules: Option<SmartRules>,
        /// Playlists only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        /// Playlists only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tags: Option<Vec<String>>,
    },
    /// Change the description or tags of a playlist. A field that is left out
    /// stays; an empty one is cleared.
    Describe {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tags: Option<Vec<String>>,
    },
    /// Say whether the plays of a playlist's songs shape what Heya picks. Not
    /// for a smart playlist.
    Learn {
        id: String,
        learn: bool,
    },
    /// Change the rules of a smart playlist or list.
    SetRules {
        id: String,
        rules: SmartRules,
    },
    Rename {
        id: String,
        name: String,
    },
    Delete {
        id: String,
    },
    /// Pin a playlist or list, or move a pinned one, before another pinned one.
    /// Without `before` it goes last.
    Pin {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<String>,
    },
    Unpin {
        id: String,
    },
    Add {
        id: Option<String>,
        items: Vec<String>,
        before: Option<String>,
    },
    Remove {
        id: Option<String>,
        /// One member. Leave it out to send `items`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<String>,
        /// Several members, in place of `item`. Those that are not in the list
        /// are passed over. Not for the queue.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        items: Vec<String>,
    },
    Move {
        id: Option<String>,
        item: String,
        before: Option<String>,
    },
    InsertNext {
        items: Vec<String>,
        expected_current: Current,
        /// The files to play, each a file of one of the tracks in items. A
        /// track that gets none here plays the preferred edition again.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<Uuid>,
    },
    Append {
        items: Vec<String>,
        /// The files to play, each a file of one of the tracks in items.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<Uuid>,
    },
    ClearUpcoming {
        expected_current: Current,
    },
    ExtendMusic {
        expected_current: Current,
        source: MusicSource,
    },
    ContinueQueue {
        expected_current: Current,
    },
    Replace {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        song_page: Option<crate::http::client::SongPage>,
        items: Vec<String>,
        index: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        purpose: Option<QueuePurpose>,
        /// The files to play, each a file of one of the tracks in items.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<Uuid>,
    },
    Select {
        item: String,
    },
    ShuffleUpcoming {
        seed: Option<u32>,
        expected_current: Current,
    },
    UnshuffleUpcoming {
        expected_current: Current,
    },
}

/// Trimmed tags, each once without regard to case.
fn tidy_tags(tags: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    tags.iter()
        .map(|tag| tag.trim().to_owned())
        .filter(|tag| !tag.is_empty() && seen.insert(tag.to_lowercase()))
        .collect()
}

/// A description of at most 2,000 characters and at most 20 tags of 40.
fn describable(description: Option<&str>, tags: Option<&[String]>) -> bool {
    description.is_none_or(|text| {
        text.chars().count() <= 2000
            && !text
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t')
    }) && tags.is_none_or(|tags| {
        tags.len() <= 100
            && tidy_tags(tags).len() <= 20
            && tags.iter().all(|tag| {
                tag.trim().chars().count() <= 40 && !tag.chars().any(|c| c.is_control() || c == ',')
            })
    })
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum MusicSource {
    Similar,
    History,
    Continue,
    Stop,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
enum Current {
    Item(Uuid),
    Empty(()),
}

impl Action {
    fn id(&self) -> Option<&str> {
        match self {
            Self::Rename { id, .. } | Self::SetRules { id, .. } | Self::Delete { id } => Some(id),
            Self::Pin { id, .. } | Self::Unpin { id } | Self::Describe { id, .. } => Some(id),
            Self::Learn { id, .. } => Some(id),
            Self::Add { id, .. } | Self::Remove { id, .. } | Self::Move { id, .. } => id.as_deref(),
            _ => None,
        }
    }

    fn accepts(&self, section: Section) -> bool {
        if let Self::Remove { item, items, .. } = self
            && (item.is_some() != items.is_empty()
                || section == Section::Queue && !items.is_empty())
        {
            return false;
        }
        match section {
            Section::Lists | Section::Playlists => match self {
                Self::Create {
                    items,
                    rules,
                    description,
                    tags,
                    ..
                } => {
                    rules.as_ref().is_none_or(|rules| {
                        items.is_empty()
                            && rules.valid()
                            && rules.titles_only() == (section == Section::Lists)
                    }) && ((description.is_none() && tags.is_none())
                        || section == Section::Playlists
                            && describable(description.as_deref(), tags.as_deref()))
                }
                Self::Describe {
                    description, tags, ..
                } => {
                    section == Section::Playlists
                        && describable(description.as_deref(), tags.as_deref())
                }
                Self::Learn { .. } => section == Section::Playlists,
                Self::SetRules { rules, .. } => {
                    rules.valid() && rules.titles_only() == (section == Section::Lists)
                }
                _ => self.id().is_some(),
            },
            Section::Loved | Section::LovedAlbums | Section::LovedArtists | Section::Unlearned => {
                matches!(
                    self,
                    Self::Add {
                        id: None,
                        before: None,
                        ..
                    } | Self::Remove { id: None, .. }
                )
            }
            Section::Queue => matches!(
                self,
                Self::InsertNext { .. }
                    | Self::Append { .. }
                    | Self::Move { id: None, .. }
                    | Self::Remove { id: None, .. }
                    | Self::ClearUpcoming { .. }
                    | Self::ExtendMusic { .. }
                    | Self::ContinueQueue { .. }
                    | Self::Replace { .. }
                    | Self::Select { .. }
                    | Self::ShuffleUpcoming { .. }
                    | Self::UnshuffleUpcoming { .. }
            ),
            _ => false,
        }
    }

    fn files(&self) -> &[Uuid] {
        match self {
            Self::InsertNext { files, .. }
            | Self::Append { files, .. }
            | Self::Replace { files, .. } => files,
            _ => &[],
        }
    }

    fn references(&self) -> Result<Vec<Reference>, ApiError> {
        let items = match self {
            Self::Create { items, .. }
            | Self::Add { items, .. }
            | Self::InsertNext { items, .. }
            | Self::Append { items, .. }
            | Self::Remove { items, .. }
            | Self::Replace { items, .. } => items.as_slice(),
            _ => &[],
        };
        if items.len() > MAX_ITEMS || self.files().len() > MAX_ITEMS {
            return Err(invalid());
        }
        let item = match self {
            Self::Remove { item, .. } => item.as_ref(),
            Self::Move { item, .. } | Self::Select { item } => Some(item),
            _ => None,
        };
        let before = match self {
            Self::Add { before, .. } | Self::Move { before, .. } => before.as_ref(),
            _ => None,
        };
        items
            .iter()
            .chain(item)
            .chain(before)
            .map(|id| Reference::parse(id))
            .collect()
    }
}

#[derive(Serialize, JsonSchema)]
pub struct Applied {
    server_time: DateTime<Utc>,
    section: Section,
    applied_revision: String,
    unchanged: bool,
    id: Option<String>,
    entry: Option<Value>,
    state: Page,
}

#[derive(Serialize, JsonSchema)]
pub struct OperationConflict {
    server_time: DateTime<Utc>,
    code: &'static str,
    reason: &'static str,
    section: Section,
    id: Option<String>,
    entry: Option<Value>,
    state: Page,
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ConflictBody {
    Guard(OperationConflict),
    Problem(TimedProblem),
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ExpiryReason {
    TooOld,
    TooFarInFuture,
    LegacyId,
}

#[derive(Serialize, JsonSchema)]
pub struct Expired {
    code: &'static str,
    reason: ExpiryReason,
    server_time: DateTime<Utc>,
}

struct Outcome {
    collection_id: Option<String>,
    applied_revision: i64,
    unchanged: bool,
}

enum Fault {
    Api(ApiError),
    Conflict(&'static str),
    Expired(Expired),
}

impl From<ApiError> for Fault {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl From<sqlx::Error> for Fault {
    fn from(error: sqlx::Error) -> Self {
        Self::Api(error.into())
    }
}

fn target_changed() -> Fault {
    Fault::Conflict("target_changed")
}

/// The HTTP layer supplies the same page reader as the browse route.
pub type QueuePage = for<'a> fn(
    &'a PgPool,
    Uuid,
    &'a crate::http::client::SongPage,
) -> futures_util::future::BoxFuture<
    'a,
    Result<(Vec<Uuid>, Option<crate::http::client::SongPage>), ApiError>,
>;

pub async fn apply(
    session: Result<Session, ApiError>,
    State(pool): State<PgPool>,
    section: Result<Path<SectionPath>, PathRejection>,
    input: Result<Json<Input>, JsonRejection>,
    read_page: QueuePage,
) -> Response {
    let response = match (session, section) {
        (Ok(session), Ok(Path(SectionPath { section }))) => {
            apply_operation(&pool, session.user, section, input, Some(read_page)).await
        }
        (Err(error), _) => Err(error),
        _ => Err(invalid()),
    };
    match response {
        Ok(response) => response,
        Err(error) => {
            let (status, Json(problem)) = timed_problem(error);
            if status == StatusCode::CONFLICT {
                (status, Json(ConflictBody::Problem(problem))).into_response()
            } else {
                (status, Json(problem)).into_response()
            }
        }
    }
}

/// A new playlist of these tracks, made by the same operation as the app's own.
pub async fn create_playlist(
    pool: &PgPool,
    user: Uuid,
    op_id: Uuid,
    name: String,
    tracks: &[Uuid],
) -> Result<Response, ApiError> {
    let input = Input {
        op_id,
        expected_revision: None,
        action: Action::Create {
            name: Some(name),
            items: tracks.iter().map(Uuid::to_string).collect(),
            rules: None,
            description: None,
            tags: None,
        },
    };
    apply_operation(pool, user, Section::Playlists, Ok(Json(input)), None).await
}

/// What another API changes in a playlist, all at once or not at all.
#[derive(Default)]
pub struct PlaylistEdit {
    pub name: Option<String>,
    pub description: Option<String>,
    /// Take every song out before `add`.
    pub clear: bool,
    pub remove: Vec<Uuid>,
    pub add: Vec<Uuid>,
}

/// One operation of the app, for another API.
async fn perform(
    pool: &PgPool,
    user: Uuid,
    section: Section,
    action: Action,
) -> Result<Outcome, ApiError> {
    let input = Input {
        op_id: Uuid::now_v7(),
        expected_revision: None,
        action,
    };
    record(pool, user, section, &input, None, None)
        .await
        .map_err(|fault| match fault {
            Fault::Api(error) => error,
            Fault::Conflict(_) => conflict(),
            Fault::Expired(_) => invalid(),
        })
}

/// A new playlist of these songs, for the tools. It gives the ID.
pub async fn new_playlist(
    pool: &PgPool,
    user: Uuid,
    name: String,
    songs: &[Uuid],
    description: Option<String>,
) -> Result<Uuid, ApiError> {
    if !describable(description.as_deref(), None) {
        return Err(invalid());
    }
    let action = Action::Create {
        name: Some(name),
        items: songs.iter().map(Uuid::to_string).collect(),
        rules: None,
        description,
        tags: None,
    };
    perform(pool, user, Section::Playlists, action)
        .await?
        .collection_id
        .and_then(|id| lists::named_id(&id, "playlist"))
        .ok_or_else(|| ApiError::unavailable("a new playlist has no ID"))
}

/// Play these songs in place of the queue of the account, or after it, for the tools.
pub async fn queue_songs(
    pool: &PgPool,
    user: Uuid,
    songs: &[Uuid],
    replace: bool,
) -> Result<(), ApiError> {
    let items = songs.iter().map(Uuid::to_string).collect();
    let action = if replace {
        Action::Replace {
            song_page: None,
            items,
            index: 0,
            purpose: None,
            files: Vec::new(),
        }
    } else {
        Action::Append {
            items,
            files: Vec::new(),
        }
    };
    perform(pool, user, Section::Queue, action).await?;
    crate::http::players::queue_changed(user);
    super::dj::follow(pool, user);
    Ok(())
}

/// Apply the normal queue append inside a guest request's locked transaction.
/// The caller checks permission, quota and duplicate membership under the same lock.
pub async fn append_guest(
    conn: &mut PgConnection,
    user: Uuid,
    item: Uuid,
    guests: &[Uuid],
    note: &str,
) -> Result<(), ApiError> {
    let section = Section::Queue;
    let mut store = Store {
        conn,
        user,
        section,
    };
    let action = Action::Append {
        items: vec![item.to_string()],
        files: Vec::new(),
    };
    match store.queue_at(&action, Some(guests)).await {
        Ok(true) => {}
        Ok(false) => return Err(ApiError::new(StatusCode::CONFLICT, "song_queued")),
        Err(Fault::Api(error)) => return Err(error),
        Err(_) => return Err(conflict()),
    }
    sqlx::query("UPDATE list_items i SET note=$3 FROM lists l
                 WHERE l.origin='saved' AND l.type='queue' AND l.account_id=$1
                   AND i.origin='saved' AND i.list_id=l.id AND i.entity_id=$2 AND NOT i.queue_removed")
        .bind(user).bind(item).bind(note).execute(&mut *conn).await?;
    bump_revision(conn, user, section).await?;
    Ok(())
}

pub fn guest_appended(pool: &PgPool, user: Uuid) {
    crate::http::players::queue_changed(user);
    super::dj::follow(pool, user);
}

pub async fn forget_guest_notes(conn: &mut PgConnection, user: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE list_items i SET note=NULL FROM lists l
                 WHERE l.origin='saved' AND l.type='queue' AND l.account_id=$1
                   AND i.origin='saved' AND i.list_id=l.id AND i.note IS NOT NULL",
    )
    .bind(user)
    .execute(conn)
    .await?;
    Ok(())
}

/// Love a song, an album or an artist, or stop.
pub async fn set_loved(
    pool: &PgPool,
    user: Uuid,
    item: Uuid,
    kind: &str,
    loved: bool,
) -> Result<(), ApiError> {
    let section = match kind {
        "track" => Section::Loved,
        "album" => Section::LovedAlbums,
        "artist" => Section::LovedArtists,
        _ => return Err(hidden()),
    };
    let item = item.to_string();
    let action = if loved {
        Action::Add {
            id: None,
            items: vec![item],
            before: None,
        }
    } else {
        Action::Remove {
            id: None,
            item: Some(item),
            items: Vec::new(),
        }
    };
    perform(pool, user, section, action).await?;
    Ok(())
}

pub async fn delete_playlist(pool: &PgPool, user: Uuid, list: Uuid) -> Result<(), ApiError> {
    let id = format!("playlist-{list}");
    if perform(pool, user, Section::Playlists, Action::Delete { id })
        .await?
        .unchanged
    {
        return Err(hidden());
    }
    Ok(())
}

pub async fn edit_playlist(
    pool: &PgPool,
    user: Uuid,
    list: Uuid,
    edit: PlaylistEdit,
) -> Result<(), ApiError> {
    if !describable(edit.description.as_deref(), None) {
        return Err(invalid());
    }
    let section = Section::Playlists;
    let mut tx = read_committed(pool).await?;
    sharing::lock(&mut tx, user, Some(list)).await?;
    let mut store = Store {
        conn: &mut tx,
        user,
        section,
    };
    let changed = match store.edit(&format!("playlist-{list}"), edit).await {
        Ok(changed) => changed,
        Err(Fault::Api(error)) => return Err(error),
        Err(_) => return Err(conflict()),
    };
    if changed {
        bump_revision(&mut tx, user, section).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn apply_operation(
    pool: &PgPool,
    user: Uuid,
    section: Section,
    input: Result<Json<Input>, JsonRejection>,
    read_page: Option<QueuePage>,
) -> Result<Response, ApiError> {
    let Json(input) = input.map_err(|error| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
        } else {
            invalid()
        }
    })?;
    if !input.action.accepts(section) {
        return Err(invalid());
    }
    if let Some(id) = input.action.id() {
        section.check_key(id)?;
    }
    let expected = input
        .expected_revision
        .as_deref()
        .map(revision)
        .transpose()?;
    if expected.is_none()
        && matches!(
            input.action,
            Action::Delete { .. }
                | Action::Replace { .. }
                | Action::ExtendMusic { .. }
                | Action::ContinueQueue { .. }
        )
    {
        return Err(invalid());
    }
    let outcome = match record(pool, user, section, &input, expected, read_page).await {
        Ok(outcome) => Ok(outcome),
        Err(Fault::Conflict(reason)) => Err(reason),
        Err(Fault::Expired(expired)) => {
            return Ok((StatusCode::GONE, Json(expired)).into_response());
        }
        Err(Fault::Api(error)) => return Err(error),
    };

    if section == Section::Queue && outcome.is_ok() {
        crate::http::players::queue_changed(user);
        super::dj::follow(pool, user);
    }
    let id = match &outcome {
        Ok(receipt) => receipt.collection_id.clone(),
        Err(_) => input.action.id().map(str::to_owned),
    };
    let mut tx = snapshot(pool).await?;
    let revision = current_revision(&mut tx, user, section).await?;
    let state = page(&mut tx, user, section, revision, None, limit(None)?, true).await?;
    let entry = if let Some(id) = &id {
        if let Some(value) = state.entries.get(id) {
            Some(value.clone())
        } else {
            let mut store = Store {
                conn: &mut tx,
                user,
                section,
            };
            if let Some(entry) = store.entry(id).await? {
                let media = Media::load(store.conn, user, entry.references(), false, false).await?;
                entry.operations_view(&media)
            } else {
                None
            }
        }
    } else {
        None
    };
    let server_time = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(match outcome {
        Ok(receipt) => Json(Applied {
            server_time,
            section,
            applied_revision: receipt.applied_revision.to_string(),
            unchanged: receipt.unchanged,
            id,
            entry,
            state,
        })
        .into_response(),
        Err(reason) => (
            StatusCode::CONFLICT,
            Json(ConflictBody::Guard(OperationConflict {
                server_time,
                code: "conflict",
                reason,
                section,
                id,
                entry,
                state,
            })),
        )
            .into_response(),
    })
}

async fn record(
    pool: &PgPool,
    user: Uuid,
    section: Section,
    input: &Input,
    expected: Option<i64>,
    read_page: Option<QueuePage>,
) -> Result<Outcome, Fault> {
    // Resolve the browse page before taking the write lock. The guarded write
    // verifies that the stored cursor and selected item still match.
    let page_result = if matches!(input.action, Action::ContinueQueue { .. }) {
        Some(load_song_page(pool, user, read_page.ok_or_else(invalid)?).await)
    } else {
        None
    };
    let list = input
        .action
        .id()
        .filter(|_| section == Section::Playlists)
        .and_then(|id| lists::named_id(id, "playlist"));
    let mut tx = read_committed(pool).await?;
    let current = sharing::lock(&mut tx, user, list).await?;
    let server_time = Utc::now();
    let oldest = server_time - TimeDelta::days(7);
    let issued_at = (input.op_id.get_version_num() == 7
        && input.op_id.get_variant() == Variant::RFC4122)
        .then(|| {
            let [a, b, c, d, e, f, ..] = *input.op_id.as_bytes();
            i64::from_be_bytes([0, 0, a, b, c, d, e, f])
        })
        .and_then(DateTime::from_timestamp_millis);
    let expiration = match issued_at {
        None => Some(ExpiryReason::LegacyId),
        Some(issued_at) if issued_at < oldest => Some(ExpiryReason::TooOld),
        Some(issued_at) if issued_at > server_time + TimeDelta::minutes(5) => {
            Some(ExpiryReason::TooFarInFuture)
        }
        _ => None,
    };
    if let Some(reason) = expiration {
        return Err(Fault::Expired(Expired {
            code: "operation_expired",
            reason,
            server_time,
        }));
    }
    let action = &input.action;
    if matches!(action, Action::Create { .. }) {
        let kind = lists::named_kind(section);
        let id = format!("{kind}-{}", input.op_id);
        if lists::entry(&mut tx, user, section, &id).await?.is_some() {
            tx.commit().await?;
            return Ok(Outcome {
                collection_id: Some(id),
                applied_revision: current,
                unchanged: true,
            });
        }
    }
    if expected.is_some_and(|expected| expected != current) {
        return Err(Fault::Conflict("revision_changed"));
    }
    let mut store = Store {
        conn: &mut tx,
        user,
        section,
    };
    let (collection_id, changed) = match section {
        Section::Lists | Section::Playlists => {
            let (id, changed) = store.collection(action, input.op_id).await?;
            (Some(id), changed)
        }
        Section::Loved | Section::LovedAlbums | Section::LovedArtists | Section::Unlearned => {
            (None, store.mark(action).await?)
        }
        Section::Queue => {
            let changed = match (action, page_result) {
                (Action::ContinueQueue { expected_current }, Some(page)) => {
                    store.continue_queue(expected_current, page?).await?
                }
                _ => store.queue(action).await?,
            };
            (None, changed)
        }
        _ => return Err(invalid().into()),
    };
    let applied_revision = if changed {
        bump_revision(&mut tx, user, section).await?
    } else {
        current
    };
    tx.commit().await?;
    if changed
        && section == Section::Playlists
        && let Action::Delete { id } = action
        && let Some(list) = lists::named_id(id, lists::named_kind(section))
        && let Err(error) = crate::http::client::prune_uploads(pool, list).await
    {
        tracing::warn!(%error, %list, "could not delete the cover of a playlist");
    }
    // A connected account sends new and removed loves to ListenBrainz.
    if changed
        && section == Section::Loved
        && let Err(error) = crate::scrobble::wake(pool, user).await
    {
        tracing::warn!(%error, "could not queue ListenBrainz feedback");
    }
    Ok(Outcome {
        collection_id,
        applied_revision,
        unchanged: !changed,
    })
}

struct Store<'a> {
    conn: &'a mut PgConnection,
    user: Uuid,
    section: Section,
}

impl Store<'_> {
    async fn entry(&mut self, id: &str) -> Result<Option<Entry>, ApiError> {
        lists::entry(self.conn, self.user, self.section, id).await
    }

    async fn save(&mut self, id: &str, entry: Entry) -> Result<bool, ApiError> {
        lists::save(self.conn, self.user, self.section, id, entry).await
    }

    async fn name(&mut self, id: &str, name: Option<&str>) -> Result<String, ApiError> {
        let kind = lists::named_kind(self.section);
        let names = sqlx::query_scalar::<_, String>(
            // The names of one owner differ, whoever renames.
            "SELECT name FROM lists WHERE origin='saved' AND type=$2 AND id IS DISTINCT FROM $3
             AND account_id=coalesce((SELECT account_id FROM lists WHERE origin='saved' AND id=$3),$1)",
        )
        .bind(self.user)
        .bind(kind)
        .bind(lists::named_id(id, kind))
        .fetch_all(&mut *self.conn)
        .await?;
        let names: HashSet<_> = names
            .into_iter()
            .map(|name| name.trim().to_lowercase())
            .collect();
        let (max, reserved) = match self.section {
            Section::Lists => (80, "my list"),
            _ => (120, "loved songs"),
        };
        let invalid_name = || ApiError::new(StatusCode::BAD_REQUEST, "invalid_name");
        let Some(name) = name else {
            if self.section != Section::Playlists {
                return Err(invalid_name());
            }
            return (1..=names.len() + 1)
                .map(|n| format!("New playlist {n}"))
                .find(|name| !names.contains(&name.to_lowercase()))
                .ok_or_else(invalid_name);
        };
        let name = name.trim();
        let lower = name.to_lowercase();
        if name.is_empty()
            || name.chars().count() > max
            || name.chars().any(char::is_control)
            || lower == reserved
        {
            return Err(invalid_name());
        }
        if names.contains(&lower) {
            return Err(ApiError::new(StatusCode::CONFLICT, "name_taken"));
        }
        Ok(name.to_owned())
    }

    async fn collection(&mut self, action: &Action, op_id: Uuid) -> Result<(String, bool), Fault> {
        let role = if self.section == Section::Lists {
            Role::Saved
        } else {
            Role::Song
        };
        let id = if let Some(id) = action.id() {
            id.to_owned()
        } else {
            let prefix = if self.section == Section::Lists {
                "list"
            } else {
                "playlist"
            };
            format!("{prefix}-{op_id}")
        };
        if let Action::Delete { .. } = action {
            let removed = lists::remove(self.conn, self.user, self.section, &id).await?;
            return Ok((id, removed));
        }
        match action {
            Action::Pin { before, .. } => {
                let changed = self.pin(&id, true, before.as_deref()).await?;
                return Ok((id, changed));
            }
            Action::Unpin { .. } => {
                let changed = self.pin(&id, false, None).await?;
                return Ok((id, changed));
            }
            Action::Describe {
                description, tags, ..
            } => {
                let changed = self
                    .describe(&id, description.as_deref(), tags.as_deref())
                    .await?;
                return Ok((id, changed));
            }
            Action::Learn { learn, .. } => {
                let changed = self.learn(&id, *learn).await?;
                return Ok((id, changed));
            }
            _ => {}
        }
        let (name, old, rules) = if let Action::Create { name, rules, .. } = action {
            (
                self.name(&id, name.as_deref()).await?,
                Vec::new(),
                rules.clone(),
            )
        } else {
            let (name, members, rules) = match self.entry(&id).await? {
                Some(Entry::List(list)) => (list.name, list.items, list.rules),
                Some(Entry::Playlist(list)) => (list.name, list.tracks, list.rules),
                _ if matches!(action, Action::Move { .. }) => return Err(target_changed()),
                _ if matches!(action, Action::Remove { .. }) => return Ok((id, false)),
                _ => return Err(hidden().into()),
            };
            if let Action::Rename { name, .. } = action {
                let name = self.name(&id, Some(name)).await?;
                let changed = self
                    .save(&id, collection_entry(self.section, name, members, rules))
                    .await?;
                return Ok((id, changed));
            }
            // Rules pick the members of a smart playlist or list, and only of those.
            match (action, rules) {
                (Action::SetRules { rules, .. }, Some(_)) => {
                    let entry = collection_entry(self.section, name, members, Some(rules.clone()));
                    let changed = self.save(&id, entry).await?;
                    return Ok((id, changed));
                }
                (Action::SetRules { .. }, None) | (_, Some(_)) => return Err(invalid().into()),
                _ => (name, members, None),
            }
        };
        let refs = action.references()?;
        let media = Media::load(self.conn, self.user, refs.iter().chain(&old), true, false).await?;
        let visible = visible_members(&old, role, &media);
        let mut members = visible.clone();
        match action {
            Action::Create { .. } => members = resolved(&refs, &media, role)?,
            Action::Add { items, before, .. } => {
                let mut new = resolved(&refs[..items.len()], &media, role)?;
                new.retain(|id| !visible.contains(id));
                let at = destination(&visible, before.as_deref(), &media, role)?;
                members.splice(at..at, new);
            }
            Action::Remove { .. } => {
                let gone = named(&refs, &media, role);
                members.retain(|id| !gone.contains(id));
            }
            Action::Move { before, .. } => {
                move_member(&mut members, &refs[0], before.as_deref(), &media, role, 0)?
            }
            _ => return Err(invalid().into()),
        }
        if members == visible && !matches!(action, Action::Create { .. }) {
            return Ok((id, false));
        }
        check_growth(visible.len(), members.len())?;
        let members = keep_hidden(old, members, role, &media);
        let changed = self
            .save(&id, collection_entry(self.section, name, members, rules))
            .await?;
        if let Action::Create {
            description, tags, ..
        } = action
            && (description.is_some() || tags.is_some())
        {
            self.describe(&id, description.as_deref(), tags.as_deref())
                .await?;
        }
        Ok((id, changed))
    }

    async fn edit(&mut self, id: &str, edit: PlaylistEdit) -> Result<bool, Fault> {
        let Some(Entry::Playlist(list)) = self.entry(id).await? else {
            return Err(hidden().into());
        };
        let mut changed = false;
        let mut members = list.tracks;
        if edit.clear || !edit.remove.is_empty() || !edit.add.is_empty() {
            // Rules pick the songs of a smart playlist.
            if list.rules.is_some() {
                return Err(invalid().into());
            }
            let add: Vec<_> = edit.add.into_iter().map(Reference::canonical).collect();
            let refs = add.iter().chain(&members);
            let media = Media::load(self.conn, self.user, refs, true, false).await?;
            let visible = visible_members(&members, Role::Song, &media);
            let mut songs = visible.clone();
            songs.retain(|song| !edit.clear && !edit.remove.contains(song));
            let mut new = resolved(&add, &media, Role::Song)?;
            new.retain(|song| !songs.contains(song));
            songs.append(&mut new);
            check_growth(visible.len(), songs.len())?;
            changed = songs != visible;
            members = keep_hidden(members, songs, Role::Song, &media);
        }
        let name = match edit.name {
            Some(name) if name.trim() != list.name => {
                changed = true;
                self.name(id, Some(&name)).await?
            }
            _ => list.name,
        };
        if changed {
            let entry = collection_entry(self.section, name, members, list.rules);
            changed = self.save(id, entry).await?;
        }
        if edit.description.is_some() {
            changed |= self.describe(id, edit.description.as_deref(), None).await?;
        }
        Ok(changed)
    }

    async fn describe(
        &mut self,
        id: &str,
        description: Option<&str>,
        tags: Option<&[String]>,
    ) -> Result<bool, Fault> {
        let kind = lists::named_kind(self.section);
        let list = lists::named_id(id, kind).ok_or_else(invalid)?;
        sharing::may_change(self.conn, self.user, list).await?;
        let old: Option<(Option<String>, Vec<String>)> = sqlx::query_as(concat!(
            "SELECT l.description,l.tags FROM lists l WHERE l.origin='saved' AND l.type=$2 AND l.id=$3 AND ",
            crate::rights::list_open!("$1")
        ))
        .bind(self.user)
        .bind(kind)
        .bind(list)
        .fetch_optional(&mut *self.conn)
        .await
        .map_err(ApiError::from)?;
        let (old_description, old_tags) = old.ok_or_else(hidden)?;
        let description = match description {
            Some(text) => Some(text.trim()).filter(|text| !text.is_empty()),
            None => old_description.as_deref(),
        };
        let tags = tags.map_or_else(|| old_tags.clone(), tidy_tags);
        if description == old_description.as_deref() && tags == old_tags {
            return Ok(false);
        }
        sqlx::query(
            "UPDATE lists SET description=$2,tags=$3,updated_at=clock_timestamp() WHERE origin='saved' AND id=$1",
        )
        .bind(list)
        .bind(description)
        .bind(&tags)
        .execute(&mut *self.conn)
        .await
        .map_err(ApiError::from)?;
        sharing::tell(self.conn, self.user, list)
            .await
            .map_err(ApiError::from)?;
        Ok(true)
    }

    async fn learn(&mut self, id: &str, learn: bool) -> Result<bool, Fault> {
        let list = lists::named_id(id, lists::named_kind(self.section)).ok_or_else(invalid)?;
        let (smart, unlearned): (bool, bool) = sqlx::query_as(
            "SELECT rules IS NOT NULL,unlearned FROM lists
             WHERE origin='saved' AND account_id=$1 AND type='playlist' AND id=$2",
        )
        .bind(self.user)
        .bind(list)
        .fetch_optional(&mut *self.conn)
        .await?
        .ok_or_else(hidden)?;
        if smart {
            return Err(invalid().into());
        }
        if unlearned != learn {
            return Ok(false);
        }
        sqlx::query("UPDATE lists SET unlearned=$2,updated_at=clock_timestamp() WHERE origin='saved' AND id=$1")
            .bind(list)
            .bind(!learn)
            .execute(&mut *self.conn)
            .await?;
        Ok(true)
    }

    /// Put a playlist or list in the pinned order, or take it out, and number the rest.
    async fn pin(&mut self, id: &str, pinned: bool, before: Option<&str>) -> Result<bool, Fault> {
        let kind = lists::named_kind(self.section);
        let list = lists::named_id(id, kind).ok_or_else(invalid)?;
        let rows: Vec<(Uuid, Option<i32>)> = sqlx::query_as(
            "SELECT id,pin_position FROM lists WHERE origin='saved' AND account_id=$1 AND type=$2
             UNION ALL SELECT l.id,m.pin_position FROM list_members m JOIN lists l ON l.origin='saved' AND l.id=m.list_id
             WHERE m.account_id=$1 AND l.type=$2 ORDER BY pin_position,id",
        )
        .bind(self.user)
        .bind(kind)
        .fetch_all(&mut *self.conn)
        .await?;
        if !rows.iter().any(|row| row.0 == list) {
            return Err(hidden().into());
        }
        let old: Vec<Uuid> = rows
            .iter()
            .filter(|row| row.1.is_some())
            .map(|row| row.0)
            .collect();
        let mut order: Vec<Uuid> = old.iter().copied().filter(|&other| other != list).collect();
        if pinned {
            let at = match before {
                None => order.len(),
                Some(before) => {
                    let before = lists::named_id(before, kind).ok_or_else(invalid)?;
                    if before == list {
                        return Ok(false);
                    }
                    order
                        .iter()
                        .position(|&other| other == before)
                        .ok_or_else(target_changed)?
                }
            };
            order.insert(at, list);
        }
        if order == old {
            return Ok(false);
        }
        sqlx::query(
            "UPDATE lists SET pin_position=array_position($3::uuid[],id)-1
             WHERE origin='saved' AND account_id=$1 AND type=$2
               AND pin_position IS DISTINCT FROM array_position($3::uuid[],id)-1",
        )
        .bind(self.user)
        .bind(kind)
        .bind(&order)
        .execute(&mut *self.conn)
        .await?;
        sqlx::query(
            "UPDATE list_members m SET pin_position=array_position($3::uuid[],m.list_id)-1
             FROM lists l WHERE l.origin='saved' AND l.id=m.list_id AND m.account_id=$1 AND l.type=$2
               AND m.pin_position IS DISTINCT FROM array_position($3::uuid[],m.list_id)-1",
        )
        .bind(self.user)
        .bind(kind)
        .bind(&order)
        .execute(&mut *self.conn)
        .await?;
        Ok(true)
    }

    async fn mark(&mut self, action: &Action) -> Result<bool, Fault> {
        let role = self.section.mark_role().ok_or_else(invalid)?;
        let refs = action.references()?;
        let media = Media::load(self.conn, self.user, refs.iter(), true, false).await?;
        let (ids, add) = match action {
            Action::Add { .. } => {
                let mut ids = resolved(&refs, &media, role)?;
                // The newest-first view preserves the input order within a batch.
                ids.reverse();
                (ids, true)
            }
            Action::Remove { .. } => {
                let ids = named(&refs, &media, role);
                if ids.is_empty() {
                    return Ok(false);
                }
                (ids.into_iter().collect(), false)
            }
            _ => return Err(invalid().into()),
        };
        Ok(lists::flags(self.conn, self.user, self.section.list_type(), &ids, add).await?)
    }

    async fn continue_queue(&mut self, expected: &Current, page: SongBatch) -> Result<bool, Fault> {
        let Some(Entry::Queue(mut queue)) = self.entry("active").await? else {
            return Err(target_changed());
        };
        if queue.song_page.as_ref() != Some(&page.cursor)
            || queue.items.len() >= MAX_ITEMS
            || queue.removed.len() >= MAX_ITEMS
            || queue.music.is_some()
        {
            return Err(target_changed());
        }
        let proposed: Vec<_> = page.ids.into_iter().map(Reference::canonical).collect();
        let media = Media::load(
            self.conn,
            self.user,
            queue.items.iter().chain(&proposed),
            true,
            false,
        )
        .await?;
        let (visible, index) = queue.visible_members(&media);
        let current = visible.get(index).copied().ok_or_else(target_changed)?;
        guard_current(expected, Some(current))?;
        if media
            .canonical(&Reference::canonical(current), Role::Song)
            .is_none()
        {
            return Err(target_changed());
        }
        let mut seen: HashSet<_> = queue
            .items
            .iter()
            .filter_map(queue_item_id)
            .chain(queue.removed.iter().copied())
            .collect();
        let candidates: Vec<_> = proposed
            .iter()
            .filter_map(|item| media.canonical(item, Role::Song))
            .filter(|&id| seen.insert(id))
            .collect();
        let mut ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT c.id FROM unnest($1::uuid[]) WITH ORDINALITY AS c(id,n)
             WHERE EXISTS (SELECT FROM entities e JOIN library_access g USING (library_id)
               JOIN libraries l ON l.id=e.library_id JOIN entity_files ef ON ef.entity_id=e.id
               JOIN library_files f ON f.id=ef.file_id
               WHERE g.account_id=$2 AND e.id=c.id AND e.kind='track' AND e.available
                 AND l.removed_at IS NULL AND f.status='ok')
             ORDER BY c.n LIMIT $3",
        )
        .bind(&candidates)
        .bind(self.user)
        .bind((MAX_ITEMS - queue.items.len()) as i64)
        .fetch_all(&mut *self.conn)
        .await?;
        if let Some(shuffle) = &mut queue.shuffle {
            shuffle.added.extend(&ids);
            if let Some(seed) = shuffle.seed {
                shuffle_page(&mut ids, seed);
            }
        }
        queue
            .items
            .extend(ids.into_iter().map(Reference::canonical));
        queue.song_page = page.next;
        Ok(self.save("active", Entry::Queue(queue)).await?)
    }

    /// The chosen file of each track that `files` names. Every file must be a
    /// playable primary file of one of `tracks`, and a track takes one file.
    async fn chosen_files(
        &mut self,
        tracks: &[Uuid],
        files: &[Uuid],
    ) -> Result<BTreeMap<Uuid, Uuid>, ApiError> {
        if files.is_empty() {
            return Ok(BTreeMap::new());
        }
        let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT DISTINCT e.id,f.id FROM library_files f JOIN entity_files x ON x.file_id=f.id
             JOIN entities e ON e.id=x.entity_id AND e.kind='track' AND e.available
             JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
             JOIN library_access g ON g.library_id=e.library_id AND g.account_id=$1
             JOIN library_paths p ON p.id=f.library_path_id AND p.library_id=e.library_id
             WHERE f.id=ANY($2) AND e.id=ANY($3) AND f.class='primary' AND f.status='ok'",
        )
        .bind(self.user)
        .bind(files)
        .bind(tracks)
        .fetch_all(&mut *self.conn)
        .await?;
        let found: HashSet<_> = rows.iter().map(|row| row.1).collect();
        let mut chosen = BTreeMap::new();
        for (track, file) in rows {
            if chosen.insert(track, file).is_some() {
                return Err(invalid());
            }
        }
        if files.iter().any(|file| !found.contains(file)) {
            return Err(invalid());
        }
        Ok(chosen)
    }

    async fn queue(&mut self, action: &Action) -> Result<bool, Fault> {
        self.queue_at(action, None).await
    }

    async fn queue_at(&mut self, action: &Action, guests: Option<&[Uuid]>) -> Result<bool, Fault> {
        let mut old = match self.entry("active").await? {
            Some(Entry::Queue(queue)) => queue,
            _ => Queue::default(),
        };
        let refs = action.references()?;
        let media = Media::load(
            self.conn,
            self.user,
            refs.iter().chain(&old.items),
            true,
            true,
        )
        .await?;
        super::queue::reject_podcasts(refs.iter(), &media)?;
        let (visible, index) = old.visible_members(&media);
        let current = visible.get(index).copied();
        let upcoming = usize::from(current.is_some()) + index;
        if let Action::ExtendMusic {
            expected_current,
            source,
        } = action
        {
            guard_current(expected_current, current)?;
            if matches!(source, MusicSource::Stop) {
                if old.music.take().is_none() {
                    return Ok(false);
                }
                self.save("active", Entry::Queue(old)).await?;
                return Ok(true);
            }
            let current = current.ok_or_else(target_changed)?;
            if old.purpose.is_some()
                || old.song_page.is_some()
                || old.removed.len() >= MAX_ITEMS
                || old.items.len() >= MAX_ITEMS
                || old.items.get(old.index).and_then(Reference::single) != Some(current)
                || visible.iter().any(|&id| {
                    media
                        .canonical(&Reference::canonical(id), Role::Song)
                        .is_none()
                })
            {
                return Err(target_changed());
            }
            let (seed, remaining) = match source {
                MusicSource::Similar => (Some(current), 100),
                MusicSource::History => (None, 100),
                MusicSource::Continue => {
                    let state = old
                        .music
                        .as_ref()
                        .filter(|s| {
                            s.remaining > 0 && s.seed.is_none_or(|id| visible.contains(&id))
                        })
                        .ok_or_else(target_changed)?;
                    (state.seed, state.remaining)
                }
                MusicSource::Stop => unreachable!(),
            };
            let limit = remaining.min(10).min(MAX_ITEMS - old.items.len());
            let excluded: Vec<_> = old
                .items
                .iter()
                .filter_map(queue_item_id)
                .chain(old.removed.iter().copied())
                .collect();
            let (mut ids, approximate) = crate::http::sonic::extend_music(
                self.conn, self.user, seed, &visible, &excluded, limit,
            )
            .await?;
            // Lock the new grants and members before storing any selected IDs.
            let proposed: Vec<_> = ids.iter().copied().map(Reference::canonical).collect();
            let grants = Media::load(self.conn, self.user, proposed.iter(), true, false).await?;
            if resolved(&proposed, &grants, Role::Song)? != ids {
                return Err(target_changed());
            }
            if let Some(order) = &mut old.shuffle {
                order.added.extend(&ids);
                if let Some(seed) = order.seed {
                    shuffle_page(&mut ids, seed);
                }
            }
            old.items
                .extend(ids.iter().copied().map(Reference::canonical));
            old.music = Some(super::entry::MusicContinuation {
                seed,
                approximate,
                remaining: if ids.len() < limit {
                    0
                } else {
                    remaining - ids.len()
                },
            });
            self.save("active", Entry::Queue(old)).await?;
            return Ok(true);
        }
        let mut shuffle = old.shuffle.take();
        if let Action::UnshuffleUpcoming { expected_current } = action {
            guard_current(expected_current, current)?;
            let Some(order) = shuffle else {
                return Ok(false);
            };
            restore_upcoming(&mut old, &order, current, &visible[upcoming..], &media);
            return Ok(self.save("active", Entry::Queue(old)).await?);
        }

        // Choosing a song, also the same one again, starts it at 0.
        if matches!(action, Action::Replace { .. } | Action::Select { .. }) {
            sqlx::query("UPDATE lists SET updated_at=clock_timestamp() WHERE origin='saved' AND account_id=$1 AND type='queue'")
                .bind(self.user)
                .execute(&mut *self.conn)
                .await?;
        }
        let mut members = visible.clone();
        let mut selected = current;
        let mut purpose = old.purpose;
        let mut song_page = old.song_page.take();
        let mut shuffle_changed = false;
        match action {
            Action::Replace {
                index,
                purpose: new_purpose,
                song_page: cursor,
                ..
            } => {
                if *index >= refs.len().max(1) {
                    return Err(invalid().into());
                }
                members = resolved(&refs, &media, Role::Playable)?;
                selected = refs
                    .get(*index)
                    .and_then(|item| media.canonical(item, Role::Playable));
                purpose = *new_purpose;
                if cursor.as_ref().is_some_and(|p| !p.valid()) {
                    return Err(invalid().into());
                }
                shuffle_changed = cursor != &song_page || shuffle.is_some();
                song_page = cursor.clone();
                shuffle = None;
            }
            Action::Append { .. } => {
                let mut new = resolved(&refs, &media, Role::Playable)?;
                new.retain(|id| !visible.contains(id));
                if let Some(order) = &mut shuffle {
                    order.added.extend(&new);
                }
                if let Some(guests) = guests {
                    let after = members[upcoming..]
                        .iter()
                        .rposition(|id| guests.contains(id))
                        .map_or(upcoming, |index| upcoming + index + 1);
                    members.splice(after..after, new);
                } else {
                    members.extend(new);
                }
            }
            Action::InsertNext {
                expected_current, ..
            } => {
                guard_current(expected_current, current)?;
                let mut new = resolved(&refs, &media, Role::Playable)?;
                new.retain(|id| !visible[..upcoming].contains(id));
                if let Some(order) = &mut shuffle {
                    order
                        .added
                        .extend(new.iter().filter(|id| !visible.contains(id)));
                }
                members.splice(
                    upcoming..,
                    visible[upcoming..]
                        .iter()
                        .copied()
                        .filter(|id| !new.contains(id)),
                );
                members.splice(upcoming..upcoming, new);
            }
            Action::Move { before, .. } => move_member(
                &mut members,
                &refs[0],
                before.as_deref(),
                &media,
                Role::Playable,
                upcoming,
            )?,
            Action::Remove { .. } => {
                let item = media.canonical(&refs[0], Role::Playable);
                if item.is_some() && item == current {
                    return Err(target_changed());
                }
                if let Some(id) = item.filter(|id| visible.contains(id)) {
                    if old.removed.len() < MAX_ITEMS && !old.removed.contains(&id) {
                        old.removed.push(id);
                    }
                    if old
                        .music
                        .as_ref()
                        .is_some_and(|state| state.seed == Some(id))
                    {
                        old.music = None;
                    }
                }
                members.retain(|id| Some(*id) != item);
                if let Some(order) = &mut shuffle {
                    order.original.retain(|id| Some(*id) != item);
                    order.added.retain(|id| Some(*id) != item);
                }
            }
            Action::ClearUpcoming { expected_current } => {
                guard_current(expected_current, current)?;
                for &id in &visible[upcoming..] {
                    if old.removed.len() < MAX_ITEMS && !old.removed.contains(&id) {
                        old.removed.push(id);
                    }
                }
                members.truncate(upcoming);
                let was_shuffled = shuffle.take().is_some();
                let had_music = old.music.take().is_some();
                let had_page = song_page.take().is_some();
                shuffle_changed = was_shuffled || had_music || had_page;
            }
            Action::Select { .. } => {
                selected = Some(
                    media
                        .canonical(&refs[0], Role::Playable)
                        .filter(|id| visible.contains(id))
                        .ok_or_else(target_changed)?,
                );
            }
            Action::ShuffleUpcoming {
                seed,
                expected_current,
            } => {
                guard_current(expected_current, current)?;
                // Include the stored positions of hidden members and history so
                // the saved order still applies after grant changes or a rewind.
                let seed = seed.unwrap_or_else(|| OsRng.next_u32());
                let order = QueueShuffle {
                    seed: Some(seed),
                    original: old.items.iter().filter_map(queue_item_id).collect(),
                    added: Vec::new(),
                };
                shuffle_changed = shuffle.as_ref() != Some(&order);
                shuffle = Some(order);
                shuffle_page(&mut members[upcoming..], seed);
            }
            _ => return Err(invalid().into()),
        }

        let replace = matches!(action, Action::Replace { .. });
        // A song the listener queues is no longer the DJ's.
        let mut dj_songs = old.dj_songs.clone();
        let mut files = if replace {
            BTreeMap::new()
        } else {
            old.files.clone()
        };
        if replace || matches!(action, Action::InsertNext { .. } | Action::Append { .. }) {
            let asked = resolved(&refs, &media, Role::Playable)?;
            dj_songs.retain(|id| !replace && !asked.contains(id));
            // Play next forgets an earlier choice. Append leaves a queued
            // track where it is, so it keeps the choice.
            if matches!(action, Action::InsertNext { .. }) {
                files.retain(|id, _| !asked.contains(id));
            }
            files.extend(self.chosen_files(&asked, action.files()).await?);
        }
        let dj = old.dj;
        let select = matches!(action, Action::Select { .. });
        let selected = selected.or_else(|| members.first().copied());
        let changed = members != visible
            || selected != current
            || purpose != old.purpose
            || shuffle_changed
            || (replace && (old.music.is_some() || !old.removed.is_empty()))
            || dj_songs != old.dj_songs
            || files != old.files;
        if !replace && !select && !changed && !shuffle_changed {
            return Ok(false);
        }
        check_growth(visible.len(), members.len())?;
        let previous = if replace { Queue::default() } else { old };
        let hidden_current = previous
            .items
            .get(previous.index)
            .filter(|item| media.canonical_stored(item, Role::Playable).is_none())
            .map(|item| {
                let key = item.as_str();
                let prior = previous.items[..previous.index]
                    .iter()
                    .filter(|item| item.as_str() == key)
                    .count();
                (key.to_owned(), prior)
            });
        let mut items = keep_hidden(previous.items, members, Role::Playable, &media);
        let mut stored_index = hidden_current.and_then(|(key, prior)| {
            items
                .iter()
                .enumerate()
                .filter(|(_, item)| item.as_str() == key)
                .nth(prior)
                .map(|(index, _)| index)
        });
        let mut selected_index = selected
            .and_then(|id| items.iter().position(|item| item.single() == Some(id)))
            .unwrap_or(0);
        if select {
            if let Some(hidden_index) = stored_index.filter(|index| *index > selected_index) {
                // When the user selects the fallback before a hidden current item,
                // keep hidden playback history before the new current item.
                let (history, upcoming): (Vec<_>, Vec<_>) = items
                    .drain(selected_index + 1..=hidden_index)
                    .partition(|item| media.canonical_stored(item, Role::Playable).is_none());
                items.splice(selected_index + 1..selected_index + 1, upcoming);
                let history_count = history.len();
                items.splice(selected_index..selected_index, history);
                selected_index += history_count;
            }
            stored_index = None;
        }
        self.save(
            "active",
            Entry::Queue(Queue {
                items,
                index: stored_index.unwrap_or(selected_index),
                purpose,
                visible_current: stored_index.and(selected),
                shuffle,
                song_page,
                music: previous.music,
                removed: previous.removed,
                dj,
                dj_songs,
                files,
            }),
        )
        .await?;
        // A replace can discard hidden entries without changing the visible queue.
        Ok(changed)
    }
}

// Shuffle only the newly added suffix. Keep its original order in added
// so turning shuffle off does not disturb the current entry or history.
fn shuffle_page(ids: &mut [Uuid], seed: u32) {
    ids.sort_by_cached_key(|id| {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (seed, id).hash(&mut hasher);
        hasher.finish()
    });
}

struct SongBatch {
    cursor: crate::http::client::SongPage,
    ids: Vec<Uuid>,
    next: Option<crate::http::client::SongPage>,
}

async fn load_song_page(
    pool: &PgPool,
    user: Uuid,
    read_page: QueuePage,
) -> Result<SongBatch, Fault> {
    let mut tx = snapshot(pool).await?;
    let (_, queue) = super::queue::load(&mut tx, user)
        .await?
        .ok_or_else(target_changed)?;
    let cursor = queue.song_page.ok_or_else(target_changed)?;
    tx.commit().await?;
    let remaining = MAX_ITEMS.saturating_sub(queue.items.len());
    if remaining == 0 {
        return Err(target_changed());
    }
    let (ids, next) = read_page(pool, user, &cursor.bounded(remaining as u32)).await?;
    Ok(SongBatch { cursor, ids, next })
}

fn queue_item_id(item: &Reference) -> Option<Uuid> {
    // The last component is the stable ID of a validated stored reference,
    // including when that item is hidden from the current session.
    item.single()
        .or_else(|| item.as_str().rsplit('/').next()?.parse().ok())
}

fn restore_upcoming(
    queue: &mut Queue,
    order: &QueueShuffle,
    current: Option<Uuid>,
    upcoming: &[Uuid],
    media: &Media,
) {
    let mut ranks = HashMap::new();
    for (rank, id) in order.original.iter().chain(&order.added).enumerate() {
        ranks.entry(*id).or_insert(rank);
    }
    let shown_index = current.and_then(|id| {
        if queue.items.get(queue.index).and_then(queue_item_id) == Some(id) {
            Some(queue.index)
        } else {
            queue
                .items
                .iter()
                .position(|item| media.canonical_stored(item, Role::Playable) == Some(id))
        }
    });
    let hidden_history_end = queue.index.max(shown_index.unwrap_or_default());
    let upcoming: HashSet<_> = upcoming.iter().copied().collect();
    let (slots, mut members): (Vec<_>, Vec<_>) = queue
        .items
        .iter()
        .enumerate()
        .filter(
            |(index, item)| match media.canonical_stored(item, Role::Playable) {
                Some(id) => {
                    shown_index.is_none_or(|current| *index > current) && upcoming.contains(&id)
                }
                None => *index > hidden_history_end,
            },
        )
        .map(|(index, item)| (index, item.clone()))
        .unzip();
    members.sort_by_cached_key(|item| {
        queue_item_id(item)
            .and_then(|id| ranks.get(&id).copied())
            .unwrap_or(usize::MAX)
    });
    for (slot, item) in slots.into_iter().zip(members) {
        queue.items[slot] = item;
    }
}

fn collection_entry(
    section: Section,
    name: String,
    members: Vec<Reference>,
    rules: Option<SmartRules>,
) -> Entry {
    if section == Section::Lists {
        Entry::List(NamedList {
            name,
            items: members,
            rules,
            pinned: None,
        })
    } else {
        Entry::Playlist(Playlist {
            name,
            tracks: members,
            rules,
            pinned: None,
            cover: None,
            description: None,
            tags: Vec::new(),
            unlearned: false,
            shared: None,
        })
    }
}

/// The members to take out. One that this account cannot see is passed over.
fn named(items: &[Reference], media: &Media, role: Role) -> HashSet<Uuid> {
    items
        .iter()
        .filter_map(|item| media.canonical(item, role))
        .collect()
}

fn resolved(items: &[Reference], media: &Media, role: Role) -> Result<Vec<Uuid>, ApiError> {
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for item in items {
        let id = media.canonical(item, role).ok_or_else(hidden)?;
        if seen.insert(id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn keep_hidden(
    old: Vec<Reference>,
    members: Vec<Uuid>,
    role: Role,
    media: &Media,
) -> Vec<Reference> {
    let mut members = members.into_iter().map(Reference::canonical);
    let mut merged: Vec<_> = old
        .into_iter()
        .filter_map(|item| {
            if media.canonical_stored(&item, role).is_none() {
                Some(item)
            } else {
                members.next()
            }
        })
        .collect();
    merged.extend(members);
    merged
}

fn check_growth(previous: usize, next: usize) -> Result<(), ApiError> {
    if next > MAX_ITEMS && next > previous {
        Err(invalid())
    } else {
        Ok(())
    }
}

fn destination(
    items: &[Uuid],
    before: Option<&str>,
    media: &Media,
    role: Role,
) -> Result<usize, Fault> {
    let Some(before) = before else {
        return Ok(items.len());
    };
    let before = media
        .canonical(&Reference::parse(before)?, role)
        .ok_or_else(target_changed)?;
    items
        .iter()
        .position(|id| *id == before)
        .ok_or_else(target_changed)
}

fn move_member(
    items: &mut Vec<Uuid>,
    item: &Reference,
    before: Option<&str>,
    media: &Media,
    role: Role,
    start: usize,
) -> Result<(), Fault> {
    let id = media.canonical(item, role).ok_or_else(target_changed)?;
    let from = items
        .iter()
        .position(|item| *item == id)
        .filter(|index| *index >= start)
        .ok_or_else(target_changed)?;
    let to = destination(items, before, media, role)?;
    if to < start {
        return Err(target_changed());
    }
    items.remove(from);
    items.insert(to - usize::from(from < to), id);
    Ok(())
}

fn guard_current(expected: &Current, current: Option<Uuid>) -> Result<(), Fault> {
    let expected = match expected {
        Current::Empty(()) => None,
        Current::Item(id) => Some(*id),
    };
    if expected == current {
        Ok(())
    } else {
        Err(target_changed())
    }
}
