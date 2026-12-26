use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};

use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    Extension, Json,
    extract::{
        FromRequestParts, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderValue, Request, header},
    response::Response,
};
use chrono::{DateTime, Utc};
use futures_util::SinkExt;
use serde::Serialize;
use sqlx::{PgConnection, PgPool, types::Json as Stored};
use tokio::{
    sync::broadcast,
    time::{Instant, MissedTickBehavior, interval, timeout},
};
use uuid::Uuid;

use super::{
    ApiError, PAUSE_BETWEEN, Problem, Session, Slot, activity,
    catalog::{self, Bus, DELTA_LIMIT, Notice},
    look::{self, Caller, Incoming, Inside, Looks, Tells},
    only_playing,
    playbacks::Playbacks,
    unauthorized, watch,
};
use crate::http::{listen, playback::Ended, players, rooms};

const PROTOCOL: &str = "heya.events.v1";
const CREDENTIAL_PREFIX: &str = "heya.bearer.";
const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
const IO_TIMEOUT: Duration = Duration::from_secs(3);
/// What lets a client ask less often: messages that it gets, and those that it
/// can send.
const TELLS: [&str; 4] = ["playback_ended", "look", "tell", "changed"];

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route("/v1/events/ws", get_with(open, |op| {
            op.id("liveEvents").tag("Library").security_requirement("session")
                .summary("Open the authenticated WebSocket event stream")
                .description("Use the session bearer header or offer heya.events.v1 and heya.bearer.<token> as WebSocket subprotocols. JSON messages are tagged by type (resync, catalog, watch, podcasts, queue, profile, players, command, room, room_member, room_items, room_message, room_message_removed, room_invitation, room_invitation_gone, room_ended, playback_ended, state, told, or admin-only activity and changed). A client can send look and tell. Refresh authorized resources on connect and resync.")
                .response::<101, ()>()
                .response::<401, Json<Problem>>()
                .response::<429, Json<Problem>>()
                .response::<503, Json<Problem>>()
        }))
        .layer(Extension(Bus::default()))
        .layer(Extension(Inside::default()))
}

fn browser_credential(headers: &HeaderMap) -> Result<HeaderValue, ApiError> {
    let mut offered = headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim);
    let mut protocol = false;
    let mut token = None;
    for value in &mut offered {
        if value == PROTOCOL {
            protocol = true;
        } else if let Some(value) = value.strip_prefix(CREDENTIAL_PREFIX)
            && token.replace(value).is_some()
        {
            return Err(unauthorized());
        }
    }
    let token = token
        .filter(|token| {
            protocol && token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
        })
        .ok_or_else(unauthorized)?;
    let mut value =
        HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| unauthorized())?;
    value.set_sensitive(true);
    Ok(value)
}

async fn open(
    State(pool): State<PgPool>,
    Extension(bus): Extension<Bus>,
    Extension(inside): Extension<Inside>,
    mut headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    if !headers.contains_key(header::AUTHORIZATION) {
        let credential = browser_credential(&headers)?;
        headers.insert(header::AUTHORIZATION, credential);
    }
    let (mut parts, ()) = Request::new(()).into_parts();
    parts.headers = headers;
    let session = timeout(IO_TIMEOUT, Session::from_request_parts(&mut parts, &pool))
        .await
        .map_err(ApiError::unavailable)??;
    let slot = Slot::take(session.user)?;
    let caller = Caller {
        account: session.user,
        api_token: session.api_token,
        credential: parts
            .headers
            .get(header::AUTHORIZATION)
            .cloned()
            .ok_or_else(unauthorized)?,
        pool: pool.clone(),
        inside,
    };
    let incoming = bus.subscribe(&pool);
    Ok(ws
        .protocols([PROTOCOL])
        .max_message_size(look::MAX_MESSAGE)
        .max_frame_size(look::MAX_MESSAGE)
        .on_upgrade(move |mut socket| async move {
            let _slot = slot;
            let _arrival = rooms::Arrival::new(&pool, session.user);
            serve(&mut socket, &pool, &session, caller, incoming).await;
            players::leave(session.user, session.id);
        }))
}

#[derive(sqlx::FromRow)]
struct Scope {
    admin: bool,
    libraries: Vec<Uuid>,
    /// The age limit, to notice that it changed.
    age: String,
    limited: bool,
    /// The counters and the edit revision of the own profile.
    sections: Stored<BTreeMap<String, i64>>,
    edit_revision: String,
    observed_at: DateTime<Utc>,
}

async fn scope(conn: &mut PgConnection, session: &Session) -> sqlx::Result<Option<Scope>> {
    sqlx::query_as(
        "SELECT a.is_admin AS admin,statement_timestamp() AS observed_at,
                concat_ws(',',a.max_age,a.show_unrated) AS age,a.max_age IS NOT NULL AS limited,
                coalesce((SELECT jsonb_object_agg(m.section,m.revision) FROM profile_marks m
                          WHERE m.account_id=a.id),'{}'::jsonb) AS sections,
                a.profile_revision::text AS edit_revision,
                ARRAY(SELECT l.id FROM library_access g JOIN libraries l ON l.id=g.library_id
                      WHERE g.account_id=a.id AND l.removed_at IS NULL ORDER BY l.id) AS libraries
         FROM accounts a JOIN account_sessions s ON s.account_id=a.id
         WHERE a.id=$1 AND s.id=$2 AND NOT a.disabled AND s.revoked_at IS NULL AND s.expires_at>now()",
    ).bind(session.user).bind(session.id).fetch_optional(conn).await
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event<'a> {
    Resync {
        reason: &'static str,
        /// The messages that a client need not ask for, in the first resync.
        #[serde(skip_serializing_if = "<[_]>::is_empty")]
        tells: &'static [&'static str],
        /// What was missed, when it was not everything.
        #[serde(skip_serializing_if = "<[_]>::is_empty")]
        only: &'static [&'static str],
    },
    Catalog {
        changes: Vec<catalog::Change>,
    },
    Watch {
        changes: Vec<watch::Change>,
        up_next: Vec<watch::UpNext>,
    },
    /// Shows that the account follows have new episodes.
    Podcasts {
        shows: Vec<listen::Arrival>,
    },
    Activity {
        #[serde(flatten)]
        snapshot: &'a activity::Snapshot,
    },
    /// An administrator changed something at these addresses.
    Changed {
        of: Vec<Arc<str>>,
    },
    /// The account's players changed.
    Players {
        #[serde(flatten)]
        view: players::Players,
    },
    /// The account's queue has a new revision.
    Queue {},
    /// A part of the own profile changed. The same values as in `/v1/events`.
    Profile {
        sections: &'a BTreeMap<String, i64>,
        edit_revision: &'a str,
    },
    /// Loudness or the audible part of a song that the account asked for.
    SongMeasured {
        item_id: Uuid,
        file_id: Uuid,
    },
    /// A preview or an import of lists moved on.
    Import {
        #[serde(flatten)]
        progress: crate::services::runs::Event,
    },
    /// A playback of this sign-in ended, and not because its client ended it.
    PlaybackEnded {
        playback_id: Uuid,
        reason: Ended,
    },
    /// Another client or an administrator controls this session's player.
    Command {
        #[serde(flatten)]
        command: players::Instruction,
    },
}

async fn send(socket: &mut WebSocket, event: Event<'_>) -> bool {
    match serde_json::to_string(&event) {
        Ok(data) => send_message(socket, Message::Text(data.into())).await,
        Err(_) => false,
    }
}

async fn send_message(socket: &mut WebSocket, message: Message) -> bool {
    matches!(timeout(IO_TIMEOUT, socket.send(message)).await, Ok(Ok(())))
}

struct StreamState {
    scope: Option<Scope>,
    floor: Option<DateTime<Utc>>,
    catalog_seen: HashMap<(Uuid, Uuid), String>,
    /// More titles changed than one message names, and the client was not told.
    titles_lost: bool,
    /// When the client was last told so.
    titles_told: Option<Instant>,
    watch_seen: HashMap<Uuid, String>,
    activity: Option<activity::Snapshot>,
    /// The counters and the edit revision that the client was last told.
    profile: Option<(BTreeMap<String, i64>, String)>,
    /// When a change that playback alone made was last told.
    held: Option<Instant>,
    playbacks: Playbacks,
}

impl StreamState {
    fn new() -> Self {
        Self {
            scope: None,
            floor: None,
            catalog_seen: HashMap::new(),
            titles_lost: false,
            titles_told: None,
            watch_seen: HashMap::new(),
            activity: None,
            profile: None,
            held: None,
            playbacks: Playbacks::default(),
        }
    }

    /// The profile message that is due now, if one is.
    fn profile_due(&mut self, scope: &Scope, resting: bool) -> bool {
        let (sections, revision) = (&scope.sections.0, &scope.edit_revision);
        let can_wait = match &self.profile {
            Some((last, told)) if told == revision => {
                if last == sections {
                    return false;
                }
                only_playing(last, sections, resting)
            }
            _ => false,
        };
        if can_wait {
            if self.held.is_some_and(|at| at.elapsed() < PAUSE_BETWEEN) {
                return false;
            }
            self.held = Some(Instant::now());
        }
        self.profile = Some((sections.clone(), revision.clone()));
        true
    }
}

struct Sample {
    scope: Scope,
    resync: Option<&'static str>,
    /// Only the lists of titles have to be read again.
    titles: bool,
    catalog: catalog::Changes,
    watch: watch::Changes,
    podcasts: Vec<listen::Arrival>,
    /// Item and file of each measured song that the account asked for.
    measured: Vec<(Uuid, Uuid)>,
    activity: Option<activity::Snapshot>,
    ended: Vec<(Uuid, Ended)>,
}

async fn sample(
    pool: &PgPool,
    session: &Session,
    previous: &mut StreamState,
    incoming: &mut broadcast::Receiver<Arc<Notice>>,
) -> sqlx::Result<Option<Sample>> {
    // Take only the buffered notifications. Slow clients receive an explicit gap.
    let mut notices = Vec::new();
    let mut gap = false;
    for _ in 0..256 {
        match incoming.try_recv() {
            Ok(notice) => notices.push(notice),
            Err(broadcast::error::TryRecvError::Lagged(_)) => gap = true,
            Err(_) => break,
        }
    }
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let Some(scope) = scope(&mut tx, session).await? else {
        return Ok(None);
    };
    let mut resync = match &previous.scope {
        None => Some("connected"),
        Some(before)
            if before.admin != scope.admin
                || before.libraries != scope.libraries
                || before.age != scope.age =>
        {
            previous.activity = None;
            Some("scope_changed")
        }
        Some(_) if gap => Some("gap"),
        Some(_) => None,
    };
    let mut catalog = catalog::Changes::default();
    let mut lost = false;
    let mut hints = BTreeSet::new();
    for notice in &notices {
        match notice.as_ref() {
            Notice::Catalog {
                library_id,
                changes,
            } if !lost && scope.libraries.binary_search(library_id).is_ok() => {
                for change in changes {
                    catalog.merge(*library_id, change.clone());
                }
                lost = catalog.overflow();
            }
            Notice::Reset { library_id } if scope.libraries.binary_search(library_id).is_ok() => {
                lost = true
            }
            Notice::Watch { account_id, id } if *account_id == session.user => {
                hints.insert(*id);
                gap |= hints.len() > DELTA_LIMIT;
            }
            Notice::Gap => gap = true,
            _ => {}
        }
        if gap {
            resync.get_or_insert("gap");
            break;
        }
    }
    let mut watch = watch::Changes::default();
    if resync.is_none()
        && let (Some(before), Some(floor)) = (&previous.scope, previous.floor)
    {
        // Overlap short transactions whose timestamps precede commit. Bound the version cache.
        let since = floor.max(before.observed_at - chrono::TimeDelta::seconds(4));
        lost = lost
            || catalog
                .fallback(&mut tx, &scope.libraries, since, &mut previous.catalog_seen)
                .await?;
        watch = watch::changes(
            &mut tx,
            session.user,
            &scope.libraries,
            since,
            hints,
            &mut previous.watch_seen,
        )
        .await?;
        if watch.overflow {
            resync = Some("gap");
        }
    }
    if resync.is_some() {
        previous.floor = Some(scope.observed_at);
        previous.catalog_seen.clear();
        previous.watch_seen.clear();
        catalog = catalog::Changes::default();
        previous.titles_lost = false;
        lost = false;
    }
    if lost {
        previous.catalog_seen.clear();
        catalog = catalog::Changes::default();
        previous.titles_lost = true;
    }
    // A scan changes many titles for minutes. The lists follow now and then.
    let titles = previous.titles_lost
        && previous
            .titles_told
            .is_none_or(|at| at.elapsed() >= PAUSE_BETWEEN);
    if titles {
        previous.titles_lost = false;
        previous.titles_told = Some(Instant::now());
    }
    // A gap may have hidden others, but these are known.
    let mut measured = Vec::new();
    for notice in &notices {
        if let Notice::Measured { file_id, to, .. } = notice.as_ref() {
            let mine = to.iter().filter(|(account, _)| *account == session.user);
            measured.extend(mine.map(|&(_, item)| (item, *file_id)));
        }
    }
    let mut podcasts = Vec::new();
    for notice in &notices {
        if let Notice::Podcast { feed_key, found_at } = notice.as_ref() {
            podcasts.extend(listen::arrival(&mut tx, session.user, feed_key, *found_at).await?);
        }
    }
    let activity = if scope.admin {
        Some(activity::snapshot(&mut tx).await?)
    } else {
        None
    };
    let ended = previous.playbacks.ended(&mut tx, session.id).await?;
    if scope.limited {
        catalog.drop_closed(&mut tx, session.user).await?;
    }
    tx.commit().await?;
    Ok(Some(Sample {
        scope,
        resync,
        titles,
        catalog,
        watch,
        podcasts,
        measured,
        activity,
        ended,
    }))
}

async fn serve(
    socket: &mut WebSocket,
    pool: &PgPool,
    session: &Session,
    caller: Caller,
    mut incoming: broadcast::Receiver<Arc<Notice>>,
) {
    let mut state = StreamState::new();
    let mut looks = Looks::default();
    let mut tells = Tells::new(caller.clone());
    let mut written = look::written();
    let mut signals = players::subscribe();
    let mut parties = rooms::subscribe();
    let mut imports = crate::services::runs::events();
    let players = || Event::Players {
        view: players::view(session.user, session.id),
    };
    let mut ticks = interval(SAMPLE_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut ping = interval(Duration::from_secs(15));
    ping.tick().await;
    let mut last_pong = Instant::now();
    loop {
        tokio::select! {
            // Clients expect the connected resync first.
            signal = signals.recv(), if state.scope.is_some() => {
                let sent = match signal {
                    Ok(players::Signal::Command { player, command }) if player == session.id =>
                        send(socket, Event::Command { command }).await,
                    Ok(players::Signal::Changed { account }) if account == session.user =>
                        send(socket, players()).await,
                    Ok(players::Signal::Queue { account }) if account == session.user =>
                        send(socket, Event::Queue {}).await,
                    Err(broadcast::error::RecvError::Lagged(_)) =>
                        send(socket, players()).await && send(socket, Event::Queue {}).await,
                    _ => true,
                };
                if !sent { break; }
            }
            signal = parties.recv(), if state.scope.is_some() => {
                let sent = match signal {
                    Ok(signal) => match timeout(
                        IO_TIMEOUT,
                        rooms::event(pool, session.user, session.id, signal),
                    ).await {
                        Ok(Ok(Some(event))) => match serde_json::to_string(&event) {
                            Ok(data) => send_message(socket, Message::Text(data.into())).await,
                            Err(_) => false,
                        },
                        Ok(Ok(None)) => true,
                        // The client reads the room again when it connects.
                        _ => false,
                    },
                    Err(broadcast::error::RecvError::Lagged(_)) =>
                        send(socket, Event::Resync { reason: "gap", tells: &[], only: &[] }).await,
                    Err(_) => true,
                };
                if !sent { break; }
            }
            progress = imports.recv(), if state.scope.is_some() => {
                let sent = match progress {
                    Ok(progress) if progress.account == session.user =>
                        send(socket, Event::Import { progress }).await,
                    _ => true,
                };
                if !sent { break; }
            }
            message = looks.next() => {
                if !send_message(socket, Message::Text(message.into())).await { break; }
            }
            message = tells.next() => {
                if !send_message(socket, Message::Text(message.into())).await { break; }
            }
            path = written.recv(), if state.scope.as_ref().is_some_and(|scope| scope.admin) => {
                let path = match path {
                    Ok(path) => path,
                    // Some were missed, so all of it may have changed.
                    Err(_) => "/v1/admin".into(),
                };
                looks.changed();
                if !send(socket, Event::Changed { of: vec![path] }).await { break; }
            }
            _ = ticks.tick() => {
                players::alive(session.user, session.id);
                players::expire(session.user);
                let sample = match timeout(IO_TIMEOUT, sample(pool, session, &mut state, &mut incoming)).await {
                    Ok(Ok(Some(sample))) => sample,
                    Ok(Ok(None)) => {
                        for playback_id in state.playbacks.all() {
                            let reason = Ended::Revoked;
                            if !send(socket, Event::PlaybackEnded { playback_id, reason }).await { break; }
                        }
                        break;
                    }
                    _ => break,
                };
                let profile = state.profile_due(&sample.scope, players::resting(session.user));
                state.scope = Some(sample.scope);
                if let Some(reason) = sample.resync {
                    let tells: &[_] = if reason == "connected" { &TELLS } else { &[] };
                    if !send(socket, Event::Resync { reason, tells, only: &[] }).await { break; }
                }
                if sample.titles
                    && !send(socket, Event::Resync { reason: "gap", tells: &[], only: &["catalog"] }).await
                { break; }
                if sample.resync == Some("connected") && !send(socket, players()).await { break; }
                if profile
                    && let Some((sections, edit_revision)) = &state.profile
                    && !send(socket, Event::Profile { sections, edit_revision }).await
                { break; }
                let changes = sample.catalog.into_wire();
                if !changes.is_empty() || sample.titles || sample.resync.is_some() || state.activity != sample.activity {
                    looks.changed();
                }
                looks.start(&caller);
                if !changes.is_empty() && !send(socket, Event::Catalog { changes }).await { break; }
                if (!sample.watch.rows.is_empty() || !sample.watch.up_next.is_empty()) && !send(socket,
                    Event::Watch { changes: sample.watch.rows, up_next: sample.watch.up_next },
                ).await { break; }
                let mut open = true;
                for (playback_id, reason) in sample.ended {
                    open = open && send(socket, Event::PlaybackEnded { playback_id, reason }).await;
                }
                for (item_id, file_id) in sample.measured {
                    open = open && send(socket, Event::SongMeasured { item_id, file_id }).await;
                }
                if !open { break; }
                if !sample.podcasts.is_empty()
                    && !send(socket, Event::Podcasts { shows: sample.podcasts }).await
                { break; }
                if state.activity != sample.activity {
                    if let Some(snapshot) = &sample.activity && !send(socket, Event::Activity { snapshot }).await {
                        break;
                    }
                    state.activity = sample.activity;
                }
            }
            _ = ping.tick() => {
                if last_pong.elapsed() >= Duration::from_secs(45)
                    || !send_message(socket, Message::Ping(Default::default())).await
                { break; }
            }
            message = socket.recv() => match message {
                Some(Ok(Message::Pong(_))) => last_pong = Instant::now(),
                Some(Ok(Message::Ping(_))) => {}, // Axum automatically replies.
                // A newer client may send what this server does not know.
                Some(Ok(Message::Text(text))) => match serde_json::from_str(&text) {
                    Ok(Incoming::Look { at }) => {
                        let mut open = true;
                        for refused in looks.replace(at) {
                            open = open && send_message(socket, Message::Text(refused.into())).await;
                        }
                        if !open { break; }
                        looks.start(&caller);
                    }
                    Ok(Incoming::Tell { id, calls }) => tells.add(id, calls),
                    Err(_) => {}
                },
                Some(Ok(Message::Close(_))) => {
                    // Flush the peer's close acknowledgement before dropping the socket.
                    let _ = timeout(IO_TIMEOUT, socket.flush()).await;
                    break;
                }
                _ => break,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_auth_requires_a_version_and_exactly_one_session() {
        let token = "0".repeat(64);
        let mut headers = HeaderMap::new();
        headers.append(
            header::SEC_WEBSOCKET_PROTOCOL,
            format!("{CREDENTIAL_PREFIX}{token}").parse().unwrap(),
        );
        assert!(browser_credential(&headers).is_err());
        headers.append(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(PROTOCOL),
        );
        let Ok(value) = browser_credential(&headers) else {
            panic!("a single session and the required protocol must be accepted");
        };
        assert_eq!(value.to_str().unwrap(), format!("Bearer {token}"));
        assert!(value.is_sensitive());
        headers.append(
            header::SEC_WEBSOCKET_PROTOCOL,
            format!("{CREDENTIAL_PREFIX}{token}").parse().unwrap(),
        );
        assert!(browser_credential(&headers).is_err());
    }
}
