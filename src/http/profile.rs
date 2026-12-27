mod app_passwords;
mod changes;
mod covers;
mod dj;
mod entry;
mod history;
mod lists;
mod media;
mod ops;
mod podcasts;
mod preferences;
mod queue;
mod scrobbling;
mod sessions;
mod sharing;
mod tokens;

use std::collections::{BTreeMap, HashSet};

use aide::axum::{
    ApiRouter,
    routing::{delete_with, get_with, post_with, put_with},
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

use super::jellyfin::quick;
use super::{
    ApiError, Problem,
    client::{Identity, Session, hidden, protected, signed_in},
    openapi::text_media_type,
};
use entry::Section;
pub(super) use lists::named_id;
use media::Media;
pub(super) use ops::{
    PlaylistEdit, create_playlist, delete_playlist, edit_playlist, new_playlist, queue_songs,
    set_loved,
};
pub(crate) use sharing::synced as shared_playlist_synced;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .merge(dj::routes())
        .merge(sharing::routes())
        .api_route(
            "/v1/sessions",
            get_with(sessions::list, |op| {
                signed_in(op)
                    .id("listOwnSessions")
                    .tag("Sessions")
                    .summary("List the current account's active sign-ins")
                    .response::<200, Json<Vec<sessions::DeviceSession>>>()
            }),
        )
        .api_route(
            "/v1/sessions/{id}",
            delete_with(sessions::revoke, |op| {
                signed_in(op)
                    .id("revokeOwnSession")
                    .tag("Sessions")
                    .summary("Revoke one session of the current account and its file tickets")
                    .response::<204, ()>()
                    .response::<400, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/devices/codes/{code}",
            get_with(quick::look, |op| {
                use super::admin::errors;
                errors::<429>(signed_in(op), &["too_many_attempts"])
                    .id("waitingDevice")
                    .tag("Sessions")
                    .summary("Show the device that waits with this code")
                    .description("A television shows six digits for five minutes. Show the user what asks before they allow it.")
                    .response::<200, Json<quick::WaitingDevice>>()
            })
            .post_with(quick::allow, |op| {
                use super::admin::errors;
                errors::<429>(signed_in(op), &["too_many_attempts"])
                    .id("allowDevice")
                    .tag("Sessions")
                    .summary("Sign the device with this code in to the current account")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/account/app-passwords",
            post_with(app_passwords::create, |op| {
                use super::admin::errors;
                let op = errors::<400>(signed_in(op), &["invalid_input"]);
                errors::<409>(op, &["name_taken", "not_ready", "password_limit"])
                    .id("createAppPassword")
                    .tag("Sessions")
                    .summary("Create a password for one music app and return it once")
                    .response::<201, Json<app_passwords::CreatedAppPassword>>()
            }),
        )
        .api_route(
            "/v1/account/tokens",
            get_with(tokens::list, |op| {
                signed_in(op)
                    .id("listApiTokens")
                    .tag("Sessions")
                    .summary("List the current account's personal API tokens")
                    .response::<200, Json<Vec<tokens::ApiToken>>>()
            })
            .post_with(tokens::create, |op| {
                use super::admin::errors;
                let op = errors::<400>(signed_in(op), &["invalid_input"]);
                errors::<409>(op, &["token_limit"])
                    .id("createApiToken")
                    .tag("Sessions")
                    .summary("Create a personal API token and return its secret once")
                    .response::<201, Json<tokens::CreatedApiToken>>()
            }),
        )
        .api_route(
            "/v1/account/tokens/{id}",
            delete_with(tokens::revoke, |op| {
                signed_in(op)
                    .id("revokeApiToken")
                    .tag("Sessions")
                    .summary("Revoke one API token of the current account and its file tickets")
                    .response::<204, ()>()
                    .response::<400, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/account/scrobbling",
            get_with(scrobbling::read, |op| {
                signed_in(op)
                    .id("readScrobbling")
                    .tag("Profile")
                    .summary("Read where the current account's completed songs are sent")
                    .response::<200, Json<scrobbling::Scrobbling>>()
            }),
        )
        .api_route(
            "/v1/account/scrobbling/listenbrainz",
            put_with(scrobbling::connect, |op| {
                use super::admin::errors;
                let op = errors::<400>(signed_in(op), &["invalid_input", "token_refused"]);
                errors::<503>(op, &["service_unavailable"])
                    .id("connectListenBrainz")
                    .tag("Profile")
                    .summary("Store a ListenBrainz token and send songs completed from now on")
                    .response::<200, Json<scrobbling::Scrobbling>>()
            })
            .patch_with(scrobbling::settings, |op| {
                use super::admin::errors;
                errors::<409>(signed_in(op), &["not_connected"])
                    .id("configureListenBrainz")
                    .tag("Profile")
                    .summary("Turn the sending of loved songs on or off")
                    .response::<200, Json<scrobbling::Scrobbling>>()
            })
            .delete_with(scrobbling::disconnect, |op| {
                signed_in(op)
                    .id("disconnectListenBrainz")
                    .tag("Profile")
                    .summary("Forget the ListenBrainz token and stop sending songs")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/account/scrobbling/listenbrainz/import",
            get_with(scrobbling::import_status, |op| {
                signed_in(op)
                    .id("readListenBrainzImport")
                    .tag("Profile")
                    .summary("Read the progress of the ListenBrainz history import")
                    .response::<200, Json<scrobbling::HistoryImport>>()
            })
            .post_with(scrobbling::start_import, |op| {
                use super::admin::errors;
                errors::<409>(signed_in(op), &["not_connected"])
                    .id("startListenBrainzImport")
                    .tag("Profile")
                    .summary("Add past ListenBrainz listens of songs here to the play history")
                    .response::<202, Json<scrobbling::HistoryImport>>()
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
                    .summary("Read the current profile sections")
                    .response::<200, Json<changes::Feed>>()
                    .response::<400, Json<TimedProblem>>()
                    .response::<401, Json<TimedProblem>>()
                    .response::<503, Json<TimedProblem>>()
            }),
        )
        .api_route(
            "/v1/profile/{section}/ops",
            post_with(ops::apply, |op| {
                op.security_requirement("session")
                    .id("applyProfileOperation")
                    .tag("Profile")
                    .summary("Apply one guarded edit to a profile section")
                    .response::<200, Json<ops::Applied>>()
                    .response::<400, Json<TimedProblem>>()
                    .response::<401, Json<TimedProblem>>()
                    .response::<404, Json<TimedProblem>>()
                    .response::<409, Json<ops::ConflictBody>>()
                    .response::<410, Json<ops::Expired>>()
                    .response::<413, Json<TimedProblem>>()
                    .response::<500, Json<TimedProblem>>()
                    .response::<503, Json<TimedProblem>>()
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
                    .response_with::<413, String, _>(|r| {
                        text_media_type(r, "text/plain").description("Request body too large")
                    })
            }),
        )
        .layer(DefaultBodyLimit::max(512 * 1024))
        .merge(covers::routes())
        .merge(scrobbling::routes())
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
            server_time: Utc::now(),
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
    _section: Section,
) -> Result<i64, ApiError> {
    Ok(
        sqlx::query_scalar("SELECT profile_revision FROM accounts WHERE id=$1 AND NOT disabled")
            .bind(user)
            .fetch_one(conn)
            .await?,
    )
}

async fn lock_revision(
    conn: &mut PgConnection,
    user: Uuid,
    _section: Section,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT profile_revision FROM accounts WHERE id=$1 AND NOT disabled FOR NO KEY UPDATE",
    )
    .bind(user)
    .fetch_one(conn)
    .await
}

async fn bump_revision(
    conn: &mut PgConnection,
    user: Uuid,
    _section: Section,
) -> sqlx::Result<i64> {
    sqlx::query_scalar("UPDATE accounts SET profile_revision=profile_revision+1 WHERE id=$1 RETURNING profile_revision")
        .bind(user).fetch_one(conn).await
}

pub(super) async fn subscriptions_changed(conn: &mut PgConnection, user: Uuid) -> sqlx::Result<()> {
    bump_revision(conn, user, Section::Subscriptions).await?;
    Ok(())
}

/// Removing plays changes what other devices show, so they read it again.
pub(super) async fn history_changed(conn: &mut PgConnection, user: Uuid) -> sqlx::Result<()> {
    sqlx::query("UPDATE accounts SET profile_revision=profile_revision+1 WHERE id=$1")
        .bind(user)
        .execute(conn)
        .await?;
    Ok(())
}

async fn snapshot(pool: &PgPool) -> Result<Transaction<'_, Postgres>, ApiError> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// The queue's current song and the place where it waits. A song starts at 0
/// from everywhere. The one exception is the queue's own current song, when the
/// newest play of all songs is of it, has not ended, and is newer than the last
/// choice of a song in the queue (the queue row's `updated_at`). A play counts
/// as completed long before its song ends, so ten seconds must be left then.
/// None when the queue has no current song.
pub(super) async fn queued_song(
    db: impl sqlx::PgExecutor<'_>,
    user: Uuid,
) -> sqlx::Result<Option<(Uuid, i64)>> {
    sqlx::query_as(
        "SELECT m.entity_id,coalesce((SELECT last.last_position_ms FROM (
                SELECT e.entity_id,e.completed,e.last_at,e.last_position_ms
                FROM play_events e JOIN entities i ON i.id=e.entity_id AND i.kind='track'
                WHERE e.account_id=$1 ORDER BY e.last_at DESC LIMIT 1) last
            WHERE last.entity_id=m.entity_id AND last.last_at>q.updated_at
              AND (NOT last.completed OR last.last_position_ms<song.duration_ms-10000)),0)
         FROM lists q JOIN list_items m ON m.id=q.current_item_id
         JOIN entities song ON song.id=m.entity_id AND song.kind='track'
         WHERE q.account_id=$1 AND q.type='queue'",
    )
    .bind(user)
    .fetch_optional(db)
    .await
}

/// The playback sequence uses the same grant-filtered order as queue operations.
pub(super) async fn playback_queue(
    pool: &PgPool,
    user: Uuid,
) -> Result<(Vec<Uuid>, bool, String, BTreeMap<Uuid, Uuid>), ApiError> {
    let mut tx = snapshot(pool).await?;
    let revision = current_revision(&mut tx, user, Section::Queue).await?;
    let (_, queue) = queue::load(&mut tx, user).await?.ok_or_else(hidden)?;
    let media = Media::load(&mut tx, user, queue.items.iter(), false, false).await?;
    tx.commit().await?;
    let (members, _) = queue.visible_members(&media);
    let album = queue.purpose.is_some();
    Ok((members, album, revision.to_string(), queue.files))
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
    let loved_kind = match section {
        Section::Loved if operations => Some("track"),
        Section::LovedAlbums => Some("album"),
        Section::LovedArtists => Some("artist"),
        _ => None,
    };
    if let Some(kind) = loved_kind {
        return lists::loved_page(conn, user, revision, after, page_size, kind).await;
    }
    let mut rows: Vec<_> = match section {
        Section::Preferences => preferences::load(conn, user)
            .await?
            .into_iter()
            .enumerate()
            .map(|(i, (key, value))| (Uuid::from_u128(i as u128 + 1), key, value))
            .collect(),
        Section::Subscriptions => podcasts::subscriptions(conn, user).await?,
        _ => {
            let entries = lists::rows(conn, user, section).await?;
            let media = Media::load(
                conn,
                user,
                entries.iter().flat_map(|(_, _, entry)| entry.references()),
                false,
                section == Section::AudioBookmarks,
            )
            .await?;
            let mut rows: Vec<_> = entries
                .into_iter()
                .filter_map(|(id, key, entry)| {
                    let value = if operations {
                        entry.operations_view(&media)
                    } else {
                        entry.visible(&media)
                    }?;
                    Some((id, key, value))
                })
                .collect();
            if section == Section::AudioBookmarks {
                rows.extend(podcasts::bookmarks(conn, user).await?);
            }
            rows
        }
    };
    if section == Section::Queue {
        let place = queued_song(&mut *conn, user).await?.map_or(0, |(_, ms)| ms);
        for (_, key, value) in &mut rows {
            if key == "active"
                && let Some(queue) = value.as_object_mut()
            {
                queue.insert("position_ms".into(), place.into());
            }
        }
    }
    rows.sort_unstable_by_key(|row| row.0);
    if let Some(after) = after {
        rows.retain(|(id, _, _)| *id > after);
    }
    let has_more = rows.len() > page_size as usize;
    rows.truncate(page_size as usize);
    let next = if has_more {
        rows.last().map(|row| row.0)
    } else {
        None
    };
    Ok(Page {
        revision: revision.to_string(),
        entries: rows
            .into_iter()
            .map(|(_, key, value)| (key, value))
            .collect(),
        next,
        count: None,
        order: None,
    })
}

/// Put a title on the account's own list, or take it off.
pub(super) async fn set_saved(
    pool: &PgPool,
    user: Uuid,
    item: Uuid,
    saved: bool,
) -> Result<(), ApiError> {
    let (section, key) = (Section::Saved, item.to_string());
    let mut tx = read_committed(pool).await?;
    lock_revision(&mut tx, user, section).await?;
    let changed = if saved {
        let entry = section.entry(&key, Value::Bool(true))?;
        lists::save(&mut tx, user, section, &key, entry).await?
    } else {
        lists::remove(&mut tx, user, section, &key).await?
    };
    if changed {
        bump_revision(&mut tx, user, section).await?;
    }
    tx.commit().await?;
    Ok(())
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
        .map(|(key, value)| {
            let entry = section.patch_entry(&key, value)?;
            Ok((key, entry))
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    let mut tx = read_committed(&pool).await?;
    let user = session.user;
    // One playlist at a time is the rule. For more, the owners of the shared
    // ones are locked one after another in the order of the keys.
    let mut revision = 0;
    let named: Vec<_> = entries
        .iter()
        .map(|(key, _)| key)
        .chain(&input.remove)
        .filter(|_| section == Section::Playlists)
        .map(|key| lists::named_id(key, "playlist"))
        .collect();
    for list in named.into_iter().chain([None]) {
        revision = sharing::lock(&mut tx, user, list).await?;
    }
    if expected != revision {
        return Err(conflict());
    }
    let mut changed = false;
    for (key, mut entry) in entries {
        if matches!(section, Section::Playlists | Section::Lists) {
            let old = lists::entry(&mut tx, user, section, &key).await?;
            let media = Media::load(
                &mut tx,
                user,
                entry
                    .references()
                    .chain(old.iter().flat_map(|entry| entry.references())),
                true,
                false,
            )
            .await?;
            entry.validate(&media)?;
            entry.keep_hidden_members(old, &media);
        } else if section == Section::Queue {
            // Saving keeps stored items that lost their grant. A client can
            // only write items that it can read now.
            let media = Media::load(&mut tx, user, entry.references(), true, true).await?;
            queue::reject_podcasts(entry.references(), &media)?;
            entry.validate(&media)?;
            // A queue written whole chooses its song anew: it starts at 0.
            sqlx::query("UPDATE lists SET updated_at=clock_timestamp() WHERE account_id=$1 AND type='queue'")
                .bind(session.user)
                .execute(&mut *tx)
                .await?;
        }
        changed |= lists::save(&mut tx, user, section, &key, entry).await?;
    }
    for key in input.remove {
        changed |= lists::remove(&mut tx, user, section, &key).await?;
    }
    let revision = if changed {
        bump_revision(&mut tx, user, section).await?
    } else {
        revision
    };
    tx.commit().await?;
    Ok(Json(Revision {
        revision: revision.to_string(),
    }))
}
