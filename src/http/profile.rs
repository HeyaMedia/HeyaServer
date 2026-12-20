mod changes;
mod entry;
mod history;
mod media;
mod ops;
mod sessions;

use std::collections::{BTreeMap, HashSet};

use aide::axum::{
    ApiRouter,
    routing::{delete_with, get_with, post_with},
};
use axum::{
    Json,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::{
    ApiError, Problem,
    client::{Identity, Session, hidden, protected},
};
use entry::Section;
use media::Media;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/sessions",
            get_with(sessions::list, |op| {
                protected(op)
                    .id("listOwnSessions")
                    .tag("Sessions")
                    .summary("List the current account's active sessions")
                    .response::<200, Json<Vec<sessions::DeviceSession>>>()
            }),
        )
        .api_route(
            "/v1/sessions/{id}",
            delete_with(sessions::revoke, |op| {
                protected(op)
                    .id("revokeOwnSession")
                    .tag("Sessions")
                    .summary("Revoke one session of the current account and its file tickets")
                    .response::<204, ()>()
                    .response::<400, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/profile/history",
            get_with(history::read, |op| {
                protected(op)
                    .id("listeningHistory")
                    .tag("Profile")
                    .summary("List recent listening progress")
                    .response::<200, Json<history::History>>()
                    .response::<400, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/profile/changes",
            get_with(changes::read, |op| {
                op.security_requirement("session")
                    .id("profileChanges")
                    .tag("Profile")
                    .summary("Read the profile sections changed since an account cursor")
                    .response::<200, Json<changes::Feed>>()
                    .response::<400, Json<TimedProblem>>()
                    .response::<401, Json<TimedProblem>>()
                    .response::<410, Json<TimedProblem>>()
            }),
        )
        .api_route(
            "/v1/profile/{section}/ops",
            post_with(ops::apply, |op| {
                op.security_requirement("session")
                    .id("applyProfileOperation")
                    .tag("Profile")
                    .summary("Apply one idempotent edit to a profile section")
                    .response::<200, Json<ops::Applied>>()
                    .response::<400, Json<TimedProblem>>()
                    .response::<401, Json<TimedProblem>>()
                    .response::<404, Json<TimedProblem>>()
                    .response::<409, Json<ops::ConflictBody>>()
                    .response::<410, Json<ops::Expired>>()
                    .response::<413, Json<TimedProblem>>()
                    .response::<500, Json<TimedProblem>>()
            }),
        )
        .api_route(
            "/v1/profile/{section}",
            get_with(read, |op| {
                protected(op)
                    .id("readProfileSection")
                    .tag("Profile")
                    .summary("Read a page of private profile entries")
                    .response::<200, Json<Page>>()
                    .response::<400, Json<Problem>>()
                    .response::<409, Json<Problem>>()
            })
            .patch_with(change, |op| {
                protected(op)
                    .id("changeProfileSection")
                    .tag("Profile")
                    .summary("Apply changes at the supplied section revision")
                    .response::<200, Json<Revision>>()
                    .response::<400, Json<Problem>>()
                    .response::<409, Json<Problem>>()
                    .response::<413, ()>()
            }),
        )
        .layer(DefaultBodyLimit::max(512 * 1024))
}

#[derive(Deserialize, JsonSchema)]
struct SectionPath {
    section: Section,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PageQuery {
    after: Option<Uuid>,
    revision: Option<String>,
    limit: Option<i64>,
    format: Option<Format>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Format {
    Operations,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ProfilePage")]
struct Page {
    revision: String,
    entries: BTreeMap<String, Value>,
    next: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    order: Option<Vec<Uuid>>,
}

#[derive(Serialize, JsonSchema)]
struct TimedProblem {
    code: &'static str,
    server_time: DateTime<Utc>,
}

fn timed_problem(error: ApiError) -> (StatusCode, Json<TimedProblem>) {
    let (status, problem) = error.into_problem();
    (
        status,
        Json(TimedProblem {
            code: problem.code,
            server_time: std::time::SystemTime::now().into(),
        }),
    )
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Change {
    revision: String,
    #[serde(default)]
    set: BTreeMap<String, Value>,
    #[serde(default)]
    remove: Vec<String>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ProfileRevision")]
struct Revision {
    revision: String,
}

#[derive(sqlx::FromRow)]
struct Row {
    row_id: Uuid,
    key: String,
    value: Value,
}

fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_input")
}

fn conflict() -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "conflict")
}

fn revision(value: &str) -> Result<i64, ApiError> {
    value
        .parse::<i64>()
        .ok()
        .filter(|n| *n >= 0 && n.to_string() == value)
        .ok_or_else(invalid)
}

fn limit(value: Option<i64>) -> Result<i64, ApiError> {
    let value = value.unwrap_or(30);
    (1..=50)
        .contains(&value)
        .then_some(value)
        .ok_or_else(invalid)
}

async fn current_revision(
    conn: &mut PgConnection,
    user: Uuid,
    section: Section,
) -> Result<i64, ApiError> {
    Ok(sqlx::query_scalar(
        "SELECT revision FROM profile_revision WHERE account_id = $1 AND section = $2",
    )
    .bind(user)
    .bind(section.name())
    .fetch_optional(conn)
    .await?
    .unwrap_or(0))
}

async fn snapshot(pool: &PgPool) -> Result<Transaction<'_, Postgres>, ApiError> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// Read the same canonical, grant-filtered order as queue operations. A preload
/// never changes the current entry.
pub(super) async fn playback_queue(
    pool: &PgPool,
    user: Uuid,
) -> Result<(Vec<Uuid>, bool, String), ApiError> {
    let mut tx = snapshot(pool).await?;
    let revision = current_revision(&mut tx, user, Section::Queue).await?;
    let queue: sqlx::types::Json<entry::Queue> = sqlx::query_scalar(
        "SELECT value FROM profile_entry WHERE account_id=$1 AND section='queue' AND key='active'",
    )
    .bind(user)
    .fetch_one(&mut *tx)
    .await?;
    let media = Media::load(&mut tx, user, queue.items.iter(), false, false).await?;
    tx.commit().await?;
    let (members, _) = queue.visible_members(&media);
    Ok((members, queue.purpose.is_some(), revision.to_string()))
}

async fn read_committed(pool: &PgPool) -> Result<Transaction<'_, Postgres>, ApiError> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Path(SectionPath { section }): Path<SectionPath>,
    Query(query): Query<PageQuery>,
) -> Result<Json<Page>, ApiError> {
    let page_size = limit(query.limit)?;
    let expected = query.revision.as_deref().map(revision).transpose()?;
    if query.after.is_some() && expected.is_none() {
        return Err(invalid());
    }

    let mut tx = snapshot(&pool).await?;
    let revision = current_revision(&mut tx, session.user, section).await?;
    if expected.is_some_and(|n| n != revision) {
        return Err(conflict());
    }

    let page = page(
        &mut tx,
        session.user,
        section,
        revision,
        query.after,
        page_size,
        query.format.is_some(),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(page))
}

async fn page(
    conn: &mut PgConnection,
    user: Uuid,
    section: Section,
    revision: i64,
    after: Option<Uuid>,
    page_size: i64,
    operations: bool,
) -> Result<Page, ApiError> {
    if operations && section == Section::Loved {
        return ops::loved_page(conn, user, revision, after, page_size).await;
    }
    let mut rows: Vec<Row> = sqlx::query_as(
        "SELECT row_id, key, value FROM profile_entry
         WHERE account_id = $1 AND section = $2 AND ($3::uuid IS NULL OR row_id > $3)
         ORDER BY row_id LIMIT $4",
    )
    .bind(user)
    .bind(section.name())
    .bind(after)
    .bind(page_size + 1)
    .fetch_all(&mut *conn)
    .await?;
    let next = if rows.len() > page_size as usize {
        rows.pop();
        rows.last().map(|r| r.row_id)
    } else {
        None
    };
    let entries: Vec<_> = rows
        .into_iter()
        .filter_map(|row| {
            section
                .entry(&row.key, row.value)
                .ok()
                .map(|entry| (row.key, entry))
        })
        .collect();
    let media = Media::load(
        conn,
        user,
        entries.iter().flat_map(|(_, entry)| entry.references()),
        false,
        section == Section::AudioBookmarks,
    )
    .await?;
    Ok(Page {
        revision: revision.to_string(),
        entries: entries
            .into_iter()
            .filter_map(|(key, entry)| {
                let value = if operations {
                    entry.operations_view(&media)
                } else {
                    entry.visible(&media)
                };
                Some((key, value?))
            })
            .collect(),
        next,
        count: None,
        order: None,
    })
}

async fn lock_revision(
    conn: &mut PgConnection,
    user: Uuid,
    section: Section,
) -> Result<i64, ApiError> {
    sqlx::query(
        "INSERT INTO profile_revision (account_id, section) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(user)
    .bind(section.name())
    .execute(&mut *conn)
    .await?;
    Ok(sqlx::query_scalar(
        "SELECT revision FROM profile_revision WHERE account_id = $1 AND section = $2 FOR UPDATE",
    )
    .bind(user)
    .bind(section.name())
    .fetch_one(conn)
    .await?)
}

async fn bump_revision(
    conn: &mut PgConnection,
    user: Uuid,
    section: Section,
) -> Result<i64, ApiError> {
    Ok(sqlx::query_scalar(
        "UPDATE profile_revision SET revision = revision + 1
         WHERE account_id = $1 AND section = $2 RETURNING revision",
    )
    .bind(user)
    .bind(section.name())
    .fetch_one(conn)
    .await?)
}

async fn change(
    session: Session,
    State(pool): State<PgPool>,
    Path(SectionPath { section }): Path<SectionPath>,
    Json(input): Json<Change>,
) -> Result<Json<Revision>, ApiError> {
    let expected = revision(&input.revision)?;
    let count = input.set.len() + input.remove.len();
    if !(1..=100).contains(&count)
        || input.remove.iter().collect::<HashSet<_>>().len() != input.remove.len()
        || input.remove.iter().any(|key| input.set.contains_key(key))
    {
        return Err(invalid());
    }
    for key in &input.remove {
        section.check_key(key)?;
    }
    let entries = input
        .set
        .into_iter()
        .map(|(key, value)| Ok((key.clone(), section.patch_entry(&key, value)?)))
        .collect::<Result<BTreeMap<_, _>, ApiError>>()?;

    let mut tx = read_committed(&pool).await?;
    // Keep the account, revision and grant locks in the same order as operations.
    sqlx::query("SELECT id FROM account WHERE id = $1 FOR KEY SHARE")
        .bind(session.user)
        .fetch_one(&mut *tx)
        .await?;
    let revision = lock_revision(&mut tx, session.user, section).await?;
    if expected != revision {
        return Err(conflict());
    }

    let mut old = if matches!(section, Section::Playlists | Section::Lists) && !entries.is_empty() {
        let rows: Vec<(String, Value)> = sqlx::query_as(
            "SELECT key, value FROM profile_entry
             WHERE account_id = $1 AND section = $2 AND key = ANY($3)",
        )
        .bind(session.user)
        .bind(section.name())
        .bind(entries.keys().cloned().collect::<Vec<_>>())
        .fetch_all(&mut *tx)
        .await?;
        rows.into_iter()
            .filter_map(|(key, value)| section.entry(&key, value).ok().map(|entry| (key, entry)))
            .collect::<BTreeMap<_, _>>()
    } else {
        BTreeMap::new()
    };
    let media = Media::load(
        &mut tx,
        session.user,
        entries
            .values()
            .chain(old.values())
            .flat_map(|entry| entry.references()),
        true,
        section == Section::AudioBookmarks,
    )
    .await?;
    let mut rows = Vec::with_capacity(entries.len());
    for (key, mut entry) in entries {
        let id = entry.validate(&media)?;
        entry.keep_hidden_members(old.remove(&key), &media);
        rows.push((key, entry.value(), id));
    }

    let mut changed = 0;
    if !rows.is_empty() {
        let mut query = sqlx::QueryBuilder::new(
            "INSERT INTO profile_entry (account_id, section, key, value, item_id, updated_at, loved_ordinal) ",
        );
        query.push_values(
            rows.into_iter().enumerate(),
            |mut row, (index, (key, value, item))| {
                let ordinal = if section == Section::Loved {
                    index as i16
                } else {
                    0
                };
                row.push_bind(session.user)
                    .push_bind(section.name())
                    .push_bind(key)
                    .push_bind(value)
                    .push_bind(item)
                    .push(if section == Section::Loved {
                        "statement_timestamp()"
                    } else {
                        "now()"
                    })
                    .push_bind(ordinal);
            },
        );
        query.push(
            " ON CONFLICT (account_id, section, key) DO UPDATE SET
               value = excluded.value, item_id = excluded.item_id, loved_ordinal = excluded.loved_ordinal,
               updated_at = CASE WHEN excluded.section = 'loved' THEN excluded.updated_at ELSE clock_timestamp() END
              WHERE (profile_entry.value, profile_entry.item_id)
                    IS DISTINCT FROM (excluded.value, excluded.item_id)",
        );
        changed += query.build().execute(&mut *tx).await?.rows_affected();
    }
    if !input.remove.is_empty() {
        changed += sqlx::query(
            "DELETE FROM profile_entry WHERE account_id = $1 AND section = $2 AND key = ANY($3)",
        )
        .bind(session.user)
        .bind(section.name())
        .bind(input.remove)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    }
    let revision = if changed == 0 {
        revision
    } else {
        bump_revision(&mut tx, session.user, section).await?
    };
    tx.commit().await?;
    Ok(Json(Revision {
        revision: revision.to_string(),
    }))
}
