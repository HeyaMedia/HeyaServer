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
    newest_changes, only_playing,
    playbacks::Playbacks,
    told::{Marks, Written, mark, no_rooms},
    unauthorized, watch,
};
use crate::http::{listen, playback::Ended, players, rooms};

const PROTOCOL: &str = "heya.events.v1";
const CREDENTIAL_PREFIX: &str = "heya.bearer.";
const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
const IO_TIMEOUT: Duration = Duration::from_secs(3);
/// What lets a client ask less often: messages that it gets, and those that it
/// can send.
const TELLS: [&str; 6] = [
    "playback_ended",
    "look",
    "tell",
    "changed",
    "changed_own",
    "marks",
];

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route("/v1/events/ws", get_with(open, |op| {
            op.id("liveEvents").tag("Library").security_requirement("session")
                .summary("Open the authenticated WebSocket event stream")
                .description("Use the session bearer header or offer heya.events.v1 and heya.bearer.<token> as WebSocket subprotocols. JSON messages are tagged by type (resync, catalog, watch, podcasts, queue, profile, players, command, room, room_member, room_items, room_message, room_message_removed, room_invitation, room_invitation_gone, room_ended, playback_ended, assistant, state, told, changed, marks, or admin-only activity). A client can send look and tell. Refresh authorized resources on connect and resync, except those whose part of the marks is the same as before.")
                .response::<101, ()>()
                .response::<401, Json<Problem>>()
                .response::<429, Json<Problem>>()
                .response::<503, Json<Problem>>()
        }))
        .layer(Extension(Bus::default()))
        .layer(Extension(Inside::default()))
}

/// The token that a browser offers with a socket, before it is checked.
pub fn browser_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .find_map(|value| value.trim().strip_prefix(CREDENTIAL_PREFIX))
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
    let (incoming, written) = bus.subscribe(&pool);
    Ok(ws
        .protocols([PROTOCOL])
        .max_message_size(look::MAX_MESSAGE)
        .max_frame_size(look::MAX_MESSAGE)
        .on_upgrade(move |mut socket| async move {
            let _slot = slot;
            let _arrival = rooms::Arrival::new(&pool, session.user);
            serve(&mut socket, &pool, &session, caller, incoming, written).await;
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
    /// The names of the libraries, to notice that one changed.
    names: String,
    /// The newest changes of the libraries, as one text.
    newest: String,
    /// The counters of what the account and the administrators changed.
    own_changes: i64,
    admin_changes: i64,
    /// Since when PostgreSQL runs. A crash can lose the last counts.
    database_since: DateTime<Utc>,
    /// When the newest episode of the shows that the account follows was found.
    episode_found: Option<DateTime<Utc>>,
    newest_jobs: Option<String>,
    /// The account is in a party or invited to one.
    in_rooms: bool,
    observed_at: DateTime<Utc>,
}

async fn scope(conn: &mut PgConnection, session: &Session) -> sqlx::Result<Option<Scope>> {
    sqlx::query_as(concat!(
        "SELECT a.is_admin AS admin,statement_timestamp() AS observed_at,
                concat_ws(',',a.max_age,a.show_unrated) AS age,a.max_age IS NOT NULL AS limited,
                coalesce((SELECT jsonb_object_agg(m.section,m.revision) FROM revisions m
                          WHERE m.scope='profile' AND m.account_id=a.id),'{}'::jsonb) AS sections,
                a.profile_revision::text AS edit_revision,
                pg_postmaster_start_time() AS database_since,
                coalesce((SELECT m.revision FROM revisions m WHERE m.scope='changes' AND m.account_id=a.id),0) AS own_changes,
                coalesce((SELECT m.revision FROM revisions m WHERE m.scope='changes' AND m.account_id IS NULL),0) AS admin_changes,
                (SELECT max(n.found_at) FROM podcast_state p CROSS JOIN LATERAL (
                     SELECT max(e.found_at) AS found_at FROM podcast_episodes e
                     WHERE e.feed_key=p.feed_key AND e.found_at IS NOT NULL) n
                 WHERE p.account_id=a.id AND p.episode_key IS NULL) AS episode_found,
                EXISTS (SELECT FROM room_members r WHERE r.account_id=a.id
                        AND r.state IN ('invited','here','away','apart')) AS in_rooms,
                CASE WHEN a.is_admin THEN concat_ws('/',(SELECT id FROM task_runs WHERE record_type='task' ORDER BY id DESC LIMIT 1),
                    (SELECT max(id) FROM river_job)) END AS newest_jobs,
                coalesce(o.names,'') AS names,coalesce(o.newest,'') AS newest,
                ARRAY(SELECT l.id FROM library_access g JOIN libraries l ON l.id=g.library_id
                      WHERE g.account_id=a.id AND l.removed_at IS NULL ORDER BY l.id) AS libraries
         FROM accounts a JOIN account_sessions s ON s.account_id=a.id
         CROSS JOIN LATERAL (
             SELECT string_agg(l.name,'/' ORDER BY l.id) AS names,
                    string_agg(", newest_changes!("l.id"), ",'/' ORDER BY l.id) AS newest
             FROM library_access g JOIN libraries l ON l.id=g.library_id
             WHERE g.account_id=a.id AND l.removed_at IS NULL) o
         WHERE a.id=$1 AND s.id=$2 AND NOT a.disabled AND s.revoked_at IS NULL AND s.expires_at>now()"
    )).bind(session.user).bind(session.id).fetch_optional(conn).await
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
        /// The state now, unless `only` names what to read.
        #[serde(skip_serializing_if = "Option::is_none")]
        marks: Option<&'a Marks>,
    },
    /// The state that the messages before this one lead to.
    Marks {
        marks: &'a Marks,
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
    /// The account changed something at these addresses, or an administrator
    /// did, which only administrators hear.
    Changed {
        of: Vec<String>,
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
    /// A part of the answer to a question of this sign-in.
    Assistant {
        #[serde(flatten)]
        event: crate::http::ai::Event,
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
    /// What the client was told of: the counters, and the newest episode.
    own_changes: i64,
    admin_changes: i64,
    episode_found: Option<DateTime<Utc>>,
    /// The marks of what the client was told, and those that it has.
    marks: Marks,
    marks_sent: Marks,
    marked: Option<Instant>,
    /// Messages about changes were lost here.
    lost: bool,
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
            own_changes: 0,
            admin_changes: 0,
            episode_found: None,
            marks: Marks::default(),
            marks_sent: Marks::default(),
            marked: None,
            lost: false,
        }
    }

    /// Bring the marks up to what the messages of this sample tell. A part with
    /// a change that the client is not told of yet keeps its mark, so that the
    /// client reads too much after a gap and never too little.
    fn mark(&mut self, sample: &Sample) {
        let scope = &sample.scope;
        let all = sample.resync.is_some();
        if all {
            self.own_changes = self.own_changes.max(scope.own_changes);
            self.admin_changes = self.admin_changes.max(scope.admin_changes);
            self.episode_found = self.episode_found.max(scope.episode_found);
        }
        let marks = &mut self.marks;
        if all || (!self.titles_lost && (sample.titles || !sample.catalog.is_empty())) {
            marks.catalog = mark(&(
                scope.admin,
                &scope.libraries,
                &scope.age,
                &scope.names,
                &scope.newest,
            ));
        }
        marks.profile = mark(&self.profile);
        if all {
            marks.rooms = no_rooms();
        }
        if scope.in_rooms {
            marks.has_rooms();
        }
        if scope.own_changes <= self.own_changes {
            marks.own = mark(&(scope.own_changes, scope.database_since));
        }
        if scope.episode_found <= self.episode_found {
            marks.podcasts = mark(&scope.episode_found);
        }
        if !scope.admin {
            (marks.admin, marks.jobs) = (None, None);
            return;
        }
        if scope.admin_changes <= self.admin_changes {
            marks.admin = Some(mark(&(scope.admin_changes, scope.database_since)));
        }
        if all || self.activity != sample.activity {
            marks.jobs = Some(mark(&(&sample.activity, &scope.newest_jobs)));
        }
    }

    /// The marks, when the client does not have them yet.
    fn marks_due(&mut self) -> Option<&Marks> {
        if self.marks == self.marks_sent
            || (self.marks.can_wait(&self.marks_sent)
                && self.marked.is_some_and(|at| at.elapsed() < PAUSE_BETWEEN))
        {
            return None;
        }
        Some(self.marks_are_sent())
    }

    fn marks_are_sent(&mut self) -> &Marks {
        self.marked = Some(Instant::now());
        self.marks_sent = self.marks.clone();
        &self.marks_sent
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
    let mut gap = std::mem::take(&mut previous.lost);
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
                || before.age != scope.age
                || before.names != scope.names =>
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
            // Titles and watch states are found by their times. The rest is not.
            Notice::Started => {
                gap |= scope.own_changes > previous.own_changes
                    || (scope.admin && scope.admin_changes > previous.admin_changes)
                    || scope.episode_found > previous.episode_found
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
            previous.episode_found = previous.episode_found.max(Some(*found_at));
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
    mut written: broadcast::Receiver<Written>,
) {
    let mut state = StreamState::new();
    let mut looks = Looks::default();
    let mut tells = Tells::new(caller.clone());
    let mut signals = players::subscribe();
    let mut parties = rooms::subscribe();
    let mut imports = crate::services::runs::events();
    let mut answers = crate::http::ai::events();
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
                            Ok(data) => {
                                state.marks.has_rooms();
                                send_message(socket, Message::Text(data.into())).await
                                    && match state.marks_due() {
                                        Some(marks) => send(socket, Event::Marks { marks }).await,
                                        None => true,
                                    }
                            }
                            Err(_) => false,
                        },
                        Ok(Ok(None)) => true,
                        // The client reads the room again when it connects.
                        _ => false,
                    },
                    Err(broadcast::error::RecvError::Lagged(_)) =>
                        send(socket, Event::Resync { reason: "gap", tells: &[], only: &[], marks: None }).await,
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
            answer = answers.recv(), if state.scope.is_some() => {
                // A client that misses a number reads the answer again.
                let sent = match answer {
                    Ok(event) if event.session == session.id =>
                        send(socket, Event::Assistant { event }).await,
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
            change = written.recv(), if state.scope.is_some() => {
                let admin = state.scope.as_ref().is_some_and(|scope| scope.admin);
                let of = match change {
                    Ok(Written { account: None, revision, of }) if admin => {
                        state.admin_changes = state.admin_changes.max(revision);
                        looks.changed();
                        Some(of)
                    }
                    Ok(Written { account, revision, of }) if account == Some(session.user) => {
                        state.own_changes = state.own_changes.max(revision);
                        Some(of)
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        state.lost = true;
                        None
                    }
                    _ => None,
                };
                if let Some(of) = of && !send(socket, Event::Changed { of: vec![of] }).await { break; }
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
                state.mark(&sample);
                state.scope = Some(sample.scope);
                if let Some(reason) = sample.resync {
                    let tells: &[_] = if reason == "connected" { &TELLS } else { &[] };
                    let marks = Some(state.marks_are_sent());
                    if !send(socket, Event::Resync { reason, tells, only: &[], marks }).await { break; }
                }
                if sample.titles
                    && !send(socket, Event::Resync { reason: "gap", tells: &[], only: &["catalog"], marks: None }).await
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
                if let Some(marks) = state.marks_due()
                    && !send(socket, Event::Marks { marks }).await
                { break; }
            }
            _ = ping.tick() => {
                if last_pong.elapsed() >= Duration::from_secs(45)
                    || !send_message(socket, Message::Ping(Default::default())).await
                { break; }
                // It says nothing by itself while it is paused.
                if players::paused(session.user, session.id) == Some(true) {
                    crate::http::playback::still_there(pool, session.id).await;
                }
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
