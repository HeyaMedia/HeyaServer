//! Authenticated event streams for catalog, account progress and administration.
mod activity;
mod catalog;
mod live;
pub use live::browser_token;
mod look;
mod playbacks;
mod told;
mod watch;

pub(crate) use catalog::{CatalogEntity, notify_catalog_batch, notify_catalog_reset};
pub use catalog::{ask, asked, forget, notify_podcast, notify_watch};
pub(crate) use told::note_change;
pub use told::tell_administrators;
pub use told::{Asker, note_changes};

use std::{
    collections::{BTreeMap, HashMap},
    convert::Infallible,
    sync::{LazyLock, Mutex},
    time::Duration,
};

use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures_util::stream;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, types::Json};
use tokio::time::{Instant, sleep, timeout};
use uuid::Uuid;

use super::{
    ApiError, Problem,
    client::{Session, unauthorized},
    openapi::text_media_type,
    players,
};

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route("/v1/events", get_with(open, |op| {
        op.id("libraryEvents").tag("Library")
            .security_requirement("session")
            .summary("Stream authenticated revision markers as text/event-stream")
            .description("Use catalog=true for a bounded list of new visible catalog items. Compare revision markers on reconnect and read the resources through their normal endpoints.")
            .response_with::<200, String, _>(|r| {
                text_media_type(r, "text/event-stream")
                    .description("Server-sent revision events with JSON data and keep-alive comments")
            })
            .response::<401, axum::Json<Problem>>()
            .response::<429, axum::Json<Problem>>()
            .response::<503, axum::Json<Problem>>()
    }))
    .merge(live::routes())
}

/// How often the changes of a scan or of a running playback are told.
const PAUSE_BETWEEN: Duration = Duration::from_secs(10);
static OPEN: LazyLock<Mutex<HashMap<Uuid, usize>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// How many event streams each account has open.
pub fn open_streams() -> Vec<(Uuid, i64)> {
    let open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    open.iter().map(|(id, n)| (*id, *n as i64)).collect()
}

struct Slot(Uuid);
impl Slot {
    fn take(user: Uuid) -> Result<Self, ApiError> {
        let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        if open.values().sum::<usize>() >= 64 || open.get(&user).copied().unwrap_or(0) >= 8 {
            return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "event_limit"));
        }
        *open.entry(user).or_default() += 1;
        Ok(Self(user))
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = open.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.0);
            }
        }
    }
}

#[derive(Deserialize, JsonSchema)]
struct Options {
    #[serde(default)]
    catalog: bool,
}

#[derive(Deserialize, Serialize, PartialEq)]
struct CatalogItem {
    id: Uuid,
    library_id: Uuid,
    parent_id: Option<Uuid>,
    kind: String,
    added_at: String,
}

#[derive(Serialize, PartialEq, sqlx::FromRow)]
struct Snapshot {
    library: String,
    profile: String,
    jobs: Option<String>,
    admin: Option<String>,
    /// A counter for each part of the own profile. It grows when the part
    /// changes; a part that never changed is missing.
    sections: Json<BTreeMap<String, i64>>,
    /// The revision that an edit of the profile answers with, so that a client
    /// can tell its own edit from another device's.
    edit_revision: String,
    #[serde(skip)]
    grant_scope: String,
    #[serde(skip)]
    recent: Json<Vec<CatalogItem>>,
}

impl Snapshot {
    /// Whether this change can wait for the next report: the library alone, or
    /// with it the progress and history of something that still plays.
    fn can_wait(&self, last: &Self, resting: bool) -> bool {
        self.jobs == last.jobs
            && self.admin == last.admin
            && self.grant_scope == last.grant_scope
            && self.edit_revision == last.edit_revision
            && only_playing(&last.sections.0, &self.sections.0, resting)
    }
}

/// Whether the parts of the profile that changed are only those that something
/// still playing changes all the time.
fn only_playing(last: &BTreeMap<String, i64>, next: &BTreeMap<String, i64>, resting: bool) -> bool {
    next.iter().all(|(name, revision)| {
        (!resting && matches!(name.as_str(), "progress" | "history"))
            || last.get(name) == Some(revision)
    })
}

#[derive(Serialize)]
struct Revision<'a> {
    #[serde(flatten)]
    snapshot: &'a Snapshot,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    items_added: Vec<&'a CatalogItem>,
}

/// The newest changes of a library, as one text to compare. A change that was
/// saved late can carry an older time than one that others have seen already,
/// so the newest time alone would hide it. It is still missed when more than
/// this many others are written, saved and read by a client between the last
/// write of a transaction and its commit.
macro_rules! newest_changes {
    ($library:literal) => {
        concat!(
            "(SELECT md5(string_agg(concat_ws(':',b.id,b.changed_at),',' ORDER BY b.changed_at DESC,b.id))
               FROM (SELECT e.id,e.changed_at FROM entities e WHERE e.library_id=",
            $library,
            " ORDER BY e.changed_at DESC,e.id LIMIT 50) b)"
        )
    };
}
pub(super) use newest_changes;

// Recheck the session and grants in the statement that reads marker and item data.
async fn snapshot(pool: &PgPool, session: &Session, catalog: bool) -> Result<Snapshot, ApiError> {
    let read = sqlx::query_as::<_, Snapshot>(concat!(r#"
        WITH principal AS (
            SELECT s.id,s.account_id,u.is_admin,u.profile_revision FROM account_sessions s JOIN accounts u ON u.id=s.account_id
            WHERE s.id=$1 AND s.account_id=$2 AND NOT u.disabled AND s.revoked_at IS NULL AND s.expires_at>now()
        ), grants AS (
            SELECT l.id,l.name FROM library_access a
            JOIN libraries l ON l.id=a.library_id JOIN principal p ON p.account_id=a.account_id
            WHERE l.removed_at IS NULL
        ), scope AS (
            SELECT string_agg(g.id::text,',' ORDER BY g.id) grant_scope,
                string_agg(concat_ws('|',g.id,g.name,
                    "#, newest_changes!("g.id"), r#"),
                    ',' ORDER BY g.id) content FROM grants g
        ), marks AS (
            SELECT coalesce(jsonb_object_agg(m.section,m.revision),'{}'::jsonb) AS sections
            FROM revisions m JOIN principal p ON p.account_id=m.account_id AND m.scope='profile'
        ), user_state AS (
            SELECT p.*,
                (SELECT max(shelf_changed_at) FROM account_items
                   WHERE position_unit IS NOT NULL AND account_id=p.account_id) AS shelf_revision
            FROM principal p
        )
        SELECT md5(concat_ws('/',p.id,p.is_admin,scope.grant_scope,scope.content,
            p.shelf_revision,p.profile_revision)) library,
          md5(concat_ws('/',p.id,scope.grant_scope,marks.sections)) profile,
          CASE WHEN p.is_admin THEN md5(concat_ws('/',p.id,
            (SELECT string_agg(concat_ws('|',r.id,r.version),',' ORDER BY r.id)
                FROM (SELECT s.id,s.xmin AS version FROM task_runs s
                      WHERE s.record_type='task' AND (s.library_id IS NULL OR s.library_id IN (SELECT id FROM grants))
                      ORDER BY s.id DESC LIMIT 64) r),
            (SELECT string_agg(concat_ws('|',j.id,j.state,j.attempt,j.finalized_at),',' ORDER BY j.id)
                FROM (
                    (SELECT id,state,attempt,finalized_at FROM river_job j
                     WHERE j.kind NOT IN ('library_scan','library_identify','library_process','library_probe','sonic_analysis','detect_markers','track_loudness','track_fingerprint','video_keyframes','video_trickplay','artwork_warm','on_screen')
                        OR EXISTS (SELECT FROM grants g WHERE g.id::text=coalesce(j.args->>'library_id',j.args->>'id'))
                     ORDER BY id DESC LIMIT 128)
                    UNION
                    (SELECT id,state,attempt,finalized_at FROM river_job j WHERE j.state='running'
                        AND (j.kind NOT IN ('library_scan','library_identify','library_process','library_probe','sonic_analysis','detect_markers','track_loudness','track_fingerprint','video_keyframes','video_trickplay','artwork_warm','on_screen')
                          OR EXISTS (SELECT FROM grants g WHERE g.id::text=coalesce(j.args->>'library_id',j.args->>'id')))
                     ORDER BY id DESC LIMIT 64)
                ) j)
          )) END jobs,
          CASE WHEN p.is_admin THEN md5(concat_ws('/',p.id,
            (SELECT id FROM audit_log ORDER BY id DESC LIMIT 1),
            (SELECT string_agg(concat(p.id,p.paused),',' ORDER BY p.id) FROM playbacks p
                JOIN account_sessions s ON s.id=p.account_session_id
                WHERE p.expires_at>now() AND "#, super::playback::runs!(), r#"),
            (SELECT count(*) FROM account_sessions WHERE revoked_at IS NULL AND expires_at>now())
          )) END admin,
          marks.sections,
          p.profile_revision::text edit_revision,
          coalesce(scope.grant_scope,'') grant_scope,
          CASE WHEN $3 THEN (
              WITH recent AS MATERIALIZED (
                  SELECT b.* FROM grants g CROSS JOIN LATERAL (
                      SELECT id,library_id,parent_id,added_at FROM entities
                      WHERE library_id=g.id AND available
                        AND coalesce(min_age,(SELECT age_unrated($2)))<=(SELECT age_ceiling($2))
                      ORDER BY added_at DESC,id DESC LIMIT 24
                  ) b ORDER BY b.added_at DESC,b.id DESC LIMIT 24
              ), parents AS (
                  SELECT p.id,p.library_id,p.parent_id FROM recent r
                  JOIN entities p ON p.id=r.parent_id AND p.library_id=r.library_id AND p.available
              ), ids AS (
                  SELECT id,library_id FROM recent
                  UNION SELECT id,library_id FROM parents
                  UNION SELECT b.id,b.library_id FROM parents p
                      JOIN entities b ON b.id=p.parent_id AND b.library_id=p.library_id AND b.available
              )
              SELECT coalesce(jsonb_agg(jsonb_build_object('id',b.id,'library_id',b.library_id,
                  'parent_id',b.parent_id,'kind',CASE WHEN b.kind='series' THEN l.kind ELSE b.kind END,
                  'added_at',b.added_at::text) ORDER BY b.added_at,b.id),'[]'::jsonb) FROM ids i
              JOIN entities b ON b.id=i.id AND b.library_id=i.library_id AND b.available
              JOIN libraries l ON l.id=i.library_id
          ) ELSE '[]'::jsonb END recent
        FROM user_state p CROSS JOIN scope CROSS JOIN marks
    "#)).bind(session.id).bind(session.user).bind(catalog).fetch_optional(pool);
    timeout(Duration::from_secs(3), read)
        .await
        .map_err(ApiError::unavailable)??
        .ok_or_else(unauthorized)
}

async fn open(
    session: Session,
    State(pool): State<PgPool>,
    Query(options): Query<Options>,
) -> Result<Response, ApiError> {
    let slot = Slot::take(session.user)?;
    let first = snapshot(&pool, &session, options.catalog).await?;
    let expires = Instant::now() + Duration::from_secs(900);
    // A scan changes the library all the time: tell of that alone less often.
    let state = (pool, session, slot, first, true, None::<Instant>);
    let events =
        stream::unfold(
            state,
            move |(pool, session, slot, last, first, mut held)| async move {
                if first {
                    let event = Event::default().event("revision").json_data(&last).ok()?;
                    return Some((
                        Ok::<_, Infallible>(event),
                        (pool, session, slot, last, false, held),
                    ));
                }
                loop {
                    sleep(Duration::from_secs(2)).await;
                    if Instant::now() >= expires {
                        return None;
                    }
                    let next = snapshot(&pool, &session, options.catalog).await.ok()?;
                    if next == last {
                        continue;
                    }
                    // A change that can wait goes out at once, and the next
                    // of its kind after the pause.
                    if next.can_wait(&last, players::resting(session.user)) {
                        if held.is_some_and(|at| at.elapsed() < PAUSE_BETWEEN) {
                            continue;
                        }
                        held = Some(Instant::now());
                    }
                    // Older rows can enter the recent page after a deletion. Only report
                    // additions at or beyond the last observed publication per library.
                    let latest = last
                        .recent
                        .0
                        .iter()
                        .fold(HashMap::new(), |mut latest, item| {
                            latest.insert(item.library_id, item.added_at.as_str());
                            latest
                        });
                    let cutoff = last.recent.0.last().map(|item| item.added_at.as_str());
                    let items_added =
                        next.recent
                            .0
                            .iter()
                            .filter(|item| {
                                last.grant_scope == next.grant_scope
                                    && latest
                                        .get(&item.library_id)
                                        .copied()
                                        .or(cutoff)
                                        .is_none_or(|at| item.added_at.as_str() >= at)
                                    && !last.recent.0.iter().any(|old| {
                                        old.id == item.id && old.added_at == item.added_at
                                    })
                            })
                            .collect();
                    let event = Event::default()
                        .event("revision")
                        .json_data(Revision {
                            snapshot: &next,
                            items_added,
                        })
                        .ok()?;
                    return Some((
                        Ok::<_, Infallible>(event),
                        (pool, session, slot, next, false, held),
                    ));
                }
            },
        );
    let sse = Sse::new(events).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)));
    Ok(([("x-accel-buffering", "no")], sse).into_response())
}
