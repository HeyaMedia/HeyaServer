use std::{
    collections::{HashMap, HashSet},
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
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::{Uuid, Variant};

use super::{
    ApiError, Page, SectionPath, Session, TimedProblem, bump_revision, current_revision,
    entry::{
        Entry, MAX_ITEMS, NamedList, Playlist, Queue, QueuePurpose, QueueShuffle, Section,
        visible_members,
    },
    hidden, invalid, limit, lock_revision,
    media::{Media, Reference, Role},
    page, read_committed, revision, snapshot, timed_problem,
};

#[derive(Deserialize, Serialize, JsonSchema)]
pub(super) struct Input {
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
    },
    Rename {
        id: String,
        name: String,
    },
    Delete {
        id: String,
    },
    Add {
        id: Option<String>,
        items: Vec<String>,
        before: Option<String>,
    },
    Remove {
        id: Option<String>,
        item: String,
    },
    Move {
        id: Option<String>,
        item: String,
        before: Option<String>,
    },
    InsertNext {
        items: Vec<String>,
        expected_current: Current,
    },
    Append {
        items: Vec<String>,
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
            Self::Rename { id, .. } | Self::Delete { id } => Some(id),
            Self::Add { id, .. } | Self::Remove { id, .. } | Self::Move { id, .. } => id.as_deref(),
            _ => None,
        }
    }

    fn accepts(&self, section: Section) -> bool {
        match section {
            Section::Lists | Section::Playlists => match self {
                Self::Create { .. } => true,
                _ => self.id().is_some(),
            },
            Section::Loved => matches!(
                self,
                Self::Add {
                    id: None,
                    before: None,
                    ..
                } | Self::Remove { id: None, .. }
            ),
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

    fn references(&self) -> Result<Vec<Reference>, ApiError> {
        let items = match self {
            Self::Create { items, .. }
            | Self::Add { items, .. }
            | Self::InsertNext { items, .. }
            | Self::Append { items }
            | Self::Replace { items, .. } => items.as_slice(),
            _ => &[],
        };
        if items.len() > MAX_ITEMS {
            return Err(invalid());
        }
        let item = match self {
            Self::Remove { item, .. } | Self::Move { item, .. } | Self::Select { item } => {
                Some(item)
            }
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
pub(super) struct Applied {
    server_time: DateTime<Utc>,
    section: Section,
    applied_revision: String,
    unchanged: bool,
    id: Option<String>,
    entry: Option<Value>,
    state: Page,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct OperationConflict {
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
pub(super) enum ConflictBody {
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
pub(super) struct Expired {
    code: &'static str,
    reason: ExpiryReason,
    server_time: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct Receipt {
    request_hash: Vec<u8>,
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

pub(super) async fn apply(
    session: Result<Session, ApiError>,
    State(pool): State<PgPool>,
    section: Result<Path<SectionPath>, PathRejection>,
    input: Result<Json<Input>, JsonRejection>,
) -> Response {
    let response = match (session, section) {
        (Ok(session), Ok(Path(SectionPath { section }))) => {
            apply_operation(&pool, session.user, section, input).await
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

async fn apply_operation(
    pool: &PgPool,
    user: Uuid,
    section: Section,
    input: Result<Json<Input>, JsonRejection>,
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
    if expected.is_none() && matches!(input.action, Action::Delete { .. } | Action::Replace { .. }
        | Action::ExtendMusic { .. } | Action::ContinueQueue { .. })
    {
        return Err(invalid());
    }
    let request = serde_json::to_vec(&(section, &input)).map_err(ApiError::unavailable)?;
    let hash = Sha256::digest(request).to_vec();
    let outcome = match record(pool, user, section, &input, expected, hash).await {
        Ok((receipt, inserted)) => {
            if inserted && let Err(error) = prune_receipts(pool).await {
                tracing::warn!(%error, "could not prune expired profile operation receipts");
            }
            Ok(receipt)
        }
        Err(Fault::Conflict(reason)) => Err(reason),
        Err(Fault::Expired(expired)) => {
            return Ok((StatusCode::GONE, Json(expired)).into_response());
        }
        Err(Fault::Api(error)) => return Err(error),
    };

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
    hash: Vec<u8>,
) -> Result<(Receipt, bool), Fault> {
    // Browse before taking a connection and the account lock. A replay uses
    // its original receipt, and a concurrent edit invalidates this result.
    let page_result = if matches!(input.action, Action::ContinueQueue { .. }) {
        Some(load_song_page(pool, user, input.op_id).await)
    } else { None };
    let mut tx = read_committed(pool).await?;
    // Account scope includes operation IDs used in any section. Serialize receipt lookup and insert.
    sqlx::query("SELECT id FROM account WHERE id = $1 FOR NO KEY UPDATE")
        .bind(user)
        .fetch_one(&mut *tx)
        .await?;
    if let Some(receipt) = sqlx::query_as::<_, Receipt>(
        "SELECT request_hash, collection_id, applied_revision, unchanged
         FROM profile_operation WHERE account_id = $1 AND op_id = $2",
    )
    .bind(user)
    .bind(input.op_id)
    .fetch_optional(&mut *tx)
    .await?
    {
        if receipt.request_hash != hash {
            return Err(ApiError::new(StatusCode::CONFLICT, "op_id_reused").into());
        }
        tx.commit().await?;
        return Ok((receipt, false));
    }
    let (server_time, oldest): (DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
        "SELECT checked_at, greatest(issued_before, checked_at - interval '7 days')
         FROM profile_receipt_pruning, (SELECT clock_timestamp() AS checked_at) AS time",
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| {
        tracing::error!("profile receipt pruning cutoff is missing");
        ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "receipt_cutoff_missing")
    })?;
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
    let current = lock_revision(&mut tx, user, section).await?;
    if expected.is_some_and(|expected| expected != current) {
        return Err(Fault::Conflict("revision_changed"));
    }

    let mut store = Store {
        conn: &mut tx,
        user,
        section,
    };
    let action = &input.action;
    let (collection_id, changed) = match section {
        Section::Lists | Section::Playlists => {
            let (id, changed) = store.collection(action).await?;
            (Some(id), changed)
        }
        Section::Loved => (None, store.loved(action).await?),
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
    sqlx::query(
        "INSERT INTO profile_operation (account_id, op_id, request_hash, collection_id, applied_revision, unchanged, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    ).bind(user).bind(input.op_id).bind(&hash).bind(&collection_id).bind(applied_revision)
        .bind(!changed).bind(server_time).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok((
        Receipt {
            request_hash: hash,
            collection_id,
            applied_revision,
            unchanged: !changed,
        },
        true,
    ))
}

async fn prune_receipts(pool: &PgPool) -> Result<(), sqlx::Error> {
    // Advancing the cutoff and deleting receipts must commit together. The
    // extra five minutes cover IDs accepted with future clock skew.
    sqlx::query(
        "WITH cutoff AS MATERIALIZED (SELECT clock_timestamp() - interval '7 days' AS issued_before),
         expired AS MATERIALIZED (
            SELECT account_id,op_id FROM profile_operation, cutoff
            WHERE created_at < cutoff.issued_before - interval '5 minutes'
            ORDER BY created_at,account_id,op_id LIMIT 64
         ), locked AS (
            SELECT singleton FROM profile_receipt_pruning WHERE EXISTS (SELECT FROM expired)
            FOR UPDATE SKIP LOCKED
         ), advanced AS (
            UPDATE profile_receipt_pruning p
            SET issued_before=greatest(p.issued_before, cutoff.issued_before)
            FROM cutoff, locked WHERE p.singleton=locked.singleton RETURNING p.singleton
         ) DELETE FROM profile_operation p USING expired e, advanced
         WHERE (p.account_id,p.op_id)=(e.account_id,e.op_id)",
    ).execute(pool).await?;
    Ok(())
}

struct Store<'a> {
    conn: &'a mut PgConnection,
    user: Uuid,
    section: Section,
}

impl Store<'_> {
    async fn entry(&mut self, id: &str) -> Result<Option<Entry>, ApiError> {
        let value = sqlx::query_scalar(
            "SELECT value FROM profile_entry WHERE account_id = $1 AND section = $2 AND key = $3",
        )
        .bind(self.user)
        .bind(self.section.name())
        .bind(id)
        .fetch_optional(&mut *self.conn)
        .await?;
        value.map(|value| self.section.entry(id, value)).transpose()
    }

    async fn save(&mut self, id: &str, entry: Entry) -> Result<bool, ApiError> {
        let count = sqlx::query(
            "INSERT INTO profile_entry (account_id, section, key, value) VALUES ($1, $2, $3, $4)
             ON CONFLICT (account_id, section, key) DO UPDATE SET
               value = excluded.value, updated_at = clock_timestamp()
             WHERE profile_entry.value IS DISTINCT FROM excluded.value",
        )
        .bind(self.user)
        .bind(self.section.name())
        .bind(id)
        .bind(entry.value())
        .execute(&mut *self.conn)
        .await?
        .rows_affected();
        Ok(count != 0)
    }

    async fn name(&mut self, id: &str, name: Option<&str>) -> Result<String, ApiError> {
        let names = sqlx::query_scalar::<_, String>(
            "SELECT value->>'name' FROM profile_entry WHERE account_id = $1 AND section = $2 AND key <> $3",
        ).bind(self.user).bind(self.section.name()).bind(id).fetch_all(&mut *self.conn).await?;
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

    async fn collection(&mut self, action: &Action) -> Result<(String, bool), Fault> {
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
            format!("{prefix}-{}", Uuid::new_v4())
        };
        if let Action::Delete { .. } = action {
            let removed = sqlx::query(
                "DELETE FROM profile_entry WHERE account_id=$1 AND section=$2 AND key=$3",
            )
            .bind(self.user)
            .bind(self.section.name())
            .bind(&id)
            .execute(&mut *self.conn)
            .await?;
            if removed.rows_affected() == 0 {
                return Err(hidden().into());
            }
            return Ok((id, true));
        }
        let (name, old) = if let Action::Create { name, .. } = action {
            (self.name(&id, name.as_deref()).await?, Vec::new())
        } else {
            let (name, members) = match self.entry(&id).await? {
                Some(Entry::List(list)) => (list.name, list.items),
                Some(Entry::Playlist(list)) => (list.name, list.tracks),
                _ if matches!(action, Action::Move { .. }) => return Err(target_changed()),
                _ if matches!(action, Action::Remove { .. }) => return Ok((id, false)),
                _ => return Err(hidden().into()),
            };
            if let Action::Rename { name, .. } = action {
                let name = self.name(&id, Some(name)).await?;
                let changed = self
                    .save(&id, collection_entry(self.section, name, members))
                    .await?;
                return Ok((id, changed));
            }
            (name, members)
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
                if let Some(target) = media.canonical(&refs[0], role) {
                    members.retain(|id| *id != target);
                }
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
            .save(&id, collection_entry(self.section, name, members))
            .await?;
        Ok((id, changed))
    }

    async fn loved(&mut self, action: &Action) -> Result<bool, Fault> {
        let refs = action.references()?;
        let media = Media::load(self.conn, self.user, refs.iter(), true, false).await?;
        let count = match action {
            Action::Add { .. } => {
                let tracks = resolved(&refs, &media, Role::Song)?;
                sqlx::query(
                    "WITH batch AS MATERIALIZED (SELECT clock_timestamp() AS applied_at)
                     INSERT INTO profile_entry (account_id, section, key, value, item_id, updated_at, loved_ordinal)
                     SELECT $1, 'loved', t.id::text, 'true', t.id, batch.applied_at, (t.n - 1)::smallint
                     FROM unnest($2::uuid[]) WITH ORDINALITY AS t(id, n) CROSS JOIN batch
                     WHERE NOT EXISTS (SELECT FROM profile_entry e
                         WHERE e.account_id = $1 AND e.section = 'loved' AND e.item_id = t.id)
                     ON CONFLICT DO NOTHING",
                )
                .bind(self.user)
                .bind(tracks)
                .execute(&mut *self.conn)
                .await?
                .rows_affected()
            }
            Action::Remove { .. } => {
                let Some(track) = media.canonical(&refs[0], Role::Song) else {
                    return Ok(false);
                };
                sqlx::query("DELETE FROM profile_entry WHERE account_id=$1 AND section='loved' AND item_id=$2")
                    .bind(self.user).bind(track).execute(&mut *self.conn).await?.rows_affected()
            }
            _ => return Err(invalid().into()),
        };
        Ok(count != 0)
    }

    async fn continue_queue(&mut self, expected: &Current, page: SongBatch) -> Result<bool, Fault> {
        let Some(Entry::Queue(mut queue)) = self.entry("active").await? else { return Err(target_changed()); };
        if queue.song_page.as_ref() != Some(&page.cursor) || queue.items.len() >= MAX_ITEMS
            || queue.removed.len() >= MAX_ITEMS || queue.music.is_some()
        {
            return Err(target_changed());
        }
        let proposed: Vec<_> = page.ids.into_iter().map(Reference::canonical).collect();
        let media = Media::load(self.conn, self.user, queue.items.iter().chain(&proposed), true, false).await?;
        let (visible, index) = queue.visible_members(&media);
        let current = visible.get(index).copied().ok_or_else(target_changed)?;
        guard_current(expected, Some(current))?;
        if media.canonical(&Reference::canonical(current), Role::Song).is_none() {
            return Err(target_changed());
        }
        let mut seen: HashSet<_> = queue.items.iter().filter_map(queue_item_id)
            .chain(queue.removed.iter().copied()).collect();
        let candidates: Vec<_> = proposed.iter().filter_map(|item| media.canonical(item, Role::Song))
            .filter(|&id| seen.insert(id)).collect();
        let mut ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT c.id FROM unnest($1::uuid[]) WITH ORDINALITY AS c(id,n)
             WHERE EXISTS(SELECT FROM sonic_source s JOIN library_access g USING(library_id)
               JOIN library_file f ON f.id=s.file_id
               WHERE g.account_id=$2 AND s.track=c.id AND f.probe->>'encrypted' IS DISTINCT FROM 'true')
             ORDER BY c.n LIMIT $3",
        ).bind(&candidates).bind(self.user).bind((MAX_ITEMS - queue.items.len()) as i64)
            .fetch_all(&mut *self.conn).await?;
        if let Some(shuffle) = &mut queue.shuffle {
            shuffle.added.extend(&ids);
            if let Some(seed) = shuffle.seed { shuffle_page(&mut ids, seed); }
        }
        queue.items.extend(ids.into_iter().map(Reference::canonical));
        queue.song_page = page.next;
        Ok(self.save("active", Entry::Queue(queue)).await?)
    }

    async fn queue(&mut self, action: &Action) -> Result<bool, Fault> {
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
            false,
        )
        .await?;
        let (visible, index) = old.visible_members(&media);
        let current = visible.get(index).copied();
        let upcoming = usize::from(current.is_some()) + index;
        if let Action::ExtendMusic { expected_current, source } = action {
            guard_current(expected_current, current)?;
            if matches!(source, MusicSource::Stop) {
                if old.music.take().is_none() {
                    return Ok(false);
                }
                self.save("active", Entry::Queue(old)).await?;
                return Ok(true);
            }
            let current = current.ok_or_else(target_changed)?;
            if old.purpose.is_some() || old.song_page.is_some() || old.removed.len() >= MAX_ITEMS
                || old.items.len() >= MAX_ITEMS
                || old.items.get(old.index).and_then(Reference::single) != Some(current)
                || visible.iter().any(|&id| media.canonical(&Reference::canonical(id), Role::Song).is_none())
            {
                return Err(target_changed());
            }
            let (seed, remaining) = match source {
                MusicSource::Similar => (Some(current), 100),
                MusicSource::History => (None, 100),
                MusicSource::Continue => {
                    let state = old.music.as_ref().filter(|s| s.remaining > 0
                        && s.seed.is_none_or(|id| visible.contains(&id))).ok_or_else(target_changed)?;
                    (state.seed, state.remaining)
                }
                MusicSource::Stop => unreachable!(),
            };
            let limit = remaining.min(10).min(MAX_ITEMS - old.items.len());
            let excluded: Vec<_> = old.items.iter().filter_map(queue_item_id)
                .chain(old.removed.iter().copied()).collect();
            let (mut ids, approximate) = crate::http::sonic::extend_music(
                self.conn, self.user, seed, &visible, &excluded, limit,
            ).await?;
            // Lock the new grants and members before storing any selected IDs.
            let proposed: Vec<_> = ids.iter().copied().map(Reference::canonical).collect();
            let grants = Media::load(self.conn, self.user, proposed.iter(), true, false).await?;
            if resolved(&proposed, &grants, Role::Song)? != ids {
                return Err(target_changed());
            }
            if let Some(order) = &mut old.shuffle {
                order.added.extend(&ids);
                if let Some(seed) = order.seed { shuffle_page(&mut ids, seed); }
            }
            old.items.extend(ids.iter().copied().map(Reference::canonical));
            old.music = Some(super::entry::MusicContinuation {
                seed, approximate, remaining: if ids.len() < limit { 0 } else { remaining - ids.len() },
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
                if cursor.as_ref().is_some_and(|p| !p.valid()) { return Err(invalid().into()); }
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
                members.extend(new);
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
                    if old.music.as_ref().is_some_and(|state| state.seed == Some(id)) {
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
        let select = matches!(action, Action::Select { .. });
        let selected = selected.or_else(|| members.first().copied());
        let changed = members != visible || selected != current || purpose != old.purpose
            || shuffle_changed || (replace && (old.music.is_some() || !old.removed.is_empty()));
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

async fn load_song_page(pool: &PgPool, user: Uuid, op_id: Uuid) -> Result<SongBatch, Fault> {
    let (sqlx::types::Json(cursor), size): (sqlx::types::Json<crate::http::client::SongPage>, i32) = sqlx::query_as(
        "SELECT value->'song_page',jsonb_array_length(value->'items') FROM profile_entry WHERE account_id=$1 AND section='queue'
         AND key='active' AND value ? 'song_page' AND NOT EXISTS (
             SELECT FROM profile_operation WHERE account_id=$1 AND op_id=$2)",
    ).bind(user).bind(op_id).fetch_optional(pool).await?.ok_or_else(target_changed)?;
    let remaining = MAX_ITEMS.saturating_sub(size as usize);
    if remaining == 0 { return Err(target_changed()); }
    let (ids, next) = crate::http::client::queue_page(pool, user, &cursor.bounded(remaining as u32)).await?;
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

fn collection_entry(section: Section, name: String, members: Vec<Reference>) -> Entry {
    if section == Section::Lists {
        Entry::List(NamedList {
            name,
            items: members,
        })
    } else {
        Entry::Playlist(Playlist {
            name,
            tracks: members,
        })
    }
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

pub(super) async fn loved_page(
    conn: &mut PgConnection,
    user: Uuid,
    revision: i64,
    after: Option<Uuid>,
    page_size: i64,
) -> Result<Page, ApiError> {
    let (mut order, count, found): (Vec<Uuid>, i64, bool) = sqlx::query_as(
        "WITH visible AS (
            SELECT DISTINCT ON (e.item_id) e.item_id, e.updated_at, -e.loved_ordinal AS batch_order, e.row_id
            FROM profile_entry e JOIN media_item i ON i.id=e.item_id AND i.available AND i.kind='track'
            JOIN library_access a ON a.library_id=i.library_id AND a.account_id=e.account_id
            WHERE e.account_id=$1 AND e.section='loved'
            ORDER BY e.item_id, e.updated_at DESC, batch_order DESC, e.row_id DESC
        ), anchor AS (SELECT updated_at, batch_order, row_id FROM visible WHERE item_id=$2)
        SELECT ARRAY(SELECT item_id FROM visible
            WHERE $2::uuid IS NULL OR (updated_at,batch_order,row_id) < (SELECT updated_at,batch_order,row_id FROM anchor)
            ORDER BY updated_at DESC,batch_order DESC,row_id DESC LIMIT $3),
            (SELECT count(*) FROM visible), ($2 IS NULL OR EXISTS (SELECT FROM anchor))",
    ).bind(user).bind(after).bind(page_size + 1).fetch_one(conn).await?;
    if !found {
        return Err(super::conflict());
    }
    let next = if order.len() > page_size as usize {
        order.pop();
        order.last().copied()
    } else {
        None
    };
    let entries = order
        .iter()
        .map(|id| (id.to_string(), Value::Bool(true)))
        .collect();
    Ok(Page {
        revision: revision.to_string(),
        entries,
        next,
        count: Some(count),
        order: Some(order),
    })
}
