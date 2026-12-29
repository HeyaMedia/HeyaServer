//! Control of an app by another app of the same account.
//!
//! An app that lets itself be controlled says what it can do and keeps a live
//! connection open. Another sign-in of the account then sees it, with what it
//! plays, and its orders go out over that connection. Nobody sees or controls
//! the apps of another account, and nothing of this is stored.

use std::{
    collections::HashMap,
    sync::{
        LazyLock, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    address,
    answer::{Answer, Refusal, id, time},
    item::{self, Parts},
    lists::{Names, exists, named},
    media,
    params::Params,
    session::{Caller, Device, described},
};

/// A player that is silent for this long has gone.
const SILENT: Duration = Duration::from_secs(5 * 60);
/// What an app said is forgotten this long after its connection ended.
const KEPT: Duration = Duration::from_secs(60 * 60);
/// Orders that wait for a slow connection.
const WAITING: usize = 16;
/// How many texts an app can name, and how long each is.
const MOST: usize = 100;
const LONGEST: usize = 200;

/// The orders that an address can name, in the writing of the messages.
const ORDERS: [&str; 9] = [
    "Stop",
    "Pause",
    "Unpause",
    "NextTrack",
    "PreviousTrack",
    "Seek",
    "Rewind",
    "FastForward",
    "PlayPause",
];
const WAYS: [&str; 5] = [
    "PlayNow",
    "PlayNext",
    "PlayLast",
    "PlayInstantMix",
    "PlayShuffle",
];

/// An order: the kind of its message, and what it says.
pub(super) type Order = (&'static str, Value);

#[derive(Clone)]
struct Playing {
    title: Uuid,
    file: Option<Uuid>,
    /// What the player reports about itself, by the names of the answer.
    state: Value,
}

#[derive(Clone)]
struct App {
    account: Uuid,
    client: Option<String>,
    device: Option<String>,
    device_id: Option<String>,
    version: Option<String>,
    media: Vec<String>,
    commands: Vec<String>,
    controllable: bool,
    playing: Option<Playing>,
    /// When it last said something about playing.
    reported: Option<(Instant, crate::Timestamp)>,
    /// The number of its live connection, and the way to it.
    line: Option<(u64, mpsc::Sender<Order>)>,
    seen: Instant,
}

impl App {
    fn new(account: Uuid) -> Self {
        Self {
            account,
            client: None,
            device: None,
            device_id: None,
            version: None,
            media: Vec::new(),
            commands: Vec::new(),
            controllable: false,
            playing: None,
            reported: None,
            line: None,
            seen: Instant::now(),
        }
    }

    fn now(&self) -> Option<&Playing> {
        let (at, _) = self.reported.as_ref()?;
        self.playing.as_ref().filter(|_| at.elapsed() < SILENT)
    }
}

/// What each sign-in said.
static APPS: LazyLock<Mutex<HashMap<Uuid, App>>> = LazyLock::new(Mutex::default);

fn apps() -> MutexGuard<'static, HashMap<Uuid, App>> {
    APPS.lock().unwrap_or_else(|error| error.into_inner())
}

/// Change what is known of the sign-in that asks.
fn note(caller: &Caller, headers: &HeaderMap, change: impl FnOnce(&mut App)) {
    let mut apps = apps();
    apps.retain(|_, app| app.line.is_some() || app.seen.elapsed() < KEPT);
    let app = apps
        .entry(caller.session)
        .or_insert_with(|| App::new(caller.rights.account));
    app.seen = Instant::now();
    if let Some(said) = Device::sent(headers) {
        app.client = said.client.or(app.client.take());
        app.device = said.device.or(app.device.take());
        app.device_id = said.id.or(app.device_id.take());
        app.version = said.version.or(app.version.take());
    }
    change(app);
}

/// The live connection of an app, for as long as this value lives.
pub(super) struct Line {
    session: Uuid,
    number: u64,
}

impl Line {
    pub(super) fn open(
        caller: &Caller,
        headers: &HeaderMap,
        params: &Params,
    ) -> (Self, mpsc::Receiver<Order>) {
        static NUMBER: AtomicU64 = AtomicU64::new(0);
        let number = NUMBER.fetch_add(1, Ordering::Relaxed);
        let (send, receive) = mpsc::channel(WAITING);
        note(caller, headers, |app| {
            if app.device_id.is_none() {
                app.device_id = params.get("deviceid").and_then(super::session::plain);
            }
            app.line = Some((number, send));
        });
        let session = caller.session;
        (Self { session, number }, receive)
    }
}

impl Drop for Line {
    fn drop(&mut self) {
        let mut apps = apps();
        // An app that connected again has a newer one.
        if let Some(app) = apps.get_mut(&self.session)
            && app.line.as_ref().is_some_and(|(n, _)| *n == self.number)
        {
            app.line = None;
            app.seen = Instant::now();
        }
    }
}

/// The texts of a list, which comes in a body or behind commas in an address.
fn texts(body: &Value, query: &Params, name: &str) -> Vec<String> {
    let clean = |text: &str| (text.len() <= LONGEST).then(|| text.to_owned());
    let found: Vec<String> = match field(body, name) {
        Some(Value::Array(list)) => list
            .iter()
            .filter_map(Value::as_str)
            .filter_map(clean)
            .collect(),
        Some(Value::String(list)) => list.split(',').filter_map(clean).collect(),
        _ => query
            .list(&name.to_ascii_lowercase())
            .filter_map(clean)
            .collect(),
    };
    found.into_iter().take(MOST).collect()
}

fn field<'a>(body: &'a Value, name: &str) -> Option<&'a Value> {
    body.as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

/// An app says what it can do.
pub(super) async fn capabilities(
    caller: Caller,
    headers: HeaderMap,
    query: Params,
    body: Bytes,
) -> StatusCode {
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    let controllable = field(&body, "SupportsMediaControl")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| query.is("supportsmediacontrol"));
    note(&caller, &headers, |app| {
        app.media = texts(&body, &query, "PlayableMediaTypes");
        app.commands = texts(&body, &query, "SupportedCommands");
        app.controllable = controllable;
    });
    StatusCode::NO_CONTENT
}

/// A player says what it plays and how.
pub(super) fn heard(
    caller: &Caller,
    headers: &HeaderMap,
    title: Uuid,
    file: Option<Uuid>,
    said: &Params,
) {
    let mut state = json!({
        "CanSeek": said.is("canseek"),
        "IsPaused": said.is("ispaused"),
        "IsMuted": said.is("ismuted"),
        "RepeatMode": "RepeatNone",
        "PlaybackOrder": "Default",
    });
    for (name, key) in [
        ("PositionTicks", "positionticks"),
        ("VolumeLevel", "volumelevel"),
        ("AudioStreamIndex", "audiostreamindex"),
        ("SubtitleStreamIndex", "subtitlestreamindex"),
    ] {
        let number = said.get(key).and_then(|text| text.parse::<f64>().ok());
        if let Some(number) = number.filter(|number| number.is_finite()) {
            state[name] = json!(number as i64);
        }
    }
    let ways = ["DirectPlay", "DirectStream", "Transcode"];
    if let Some(way) = said.get("playmethod").and_then(|way| written(&ways, way)) {
        state["PlayMethod"] = way.into();
    }
    note(caller, headers, |app| {
        app.playing = Some(Playing { title, file, state });
        app.reported = Some((Instant::now(), chrono::Utc::now()));
    });
}

/// A paused player is still there.
pub(super) fn still_there(caller: &Caller) {
    if let Some(app) = apps().get_mut(&caller.session)
        && app.playing.is_some()
    {
        app.reported = Some((Instant::now(), chrono::Utc::now()));
    }
}

pub(super) fn silent(caller: &Caller) {
    if let Some(app) = apps().get_mut(&caller.session) {
        app.playing = None;
        app.reported = Some((Instant::now(), chrono::Utc::now()));
    }
}

/// How the messages write one of these words.
fn written(words: &[&'static str], said: &str) -> Option<&'static str> {
    words
        .iter()
        .find(|word| word.eq_ignore_ascii_case(said))
        .copied()
}

/// The sign-in that asks. An app that looks for others to control also gets
/// those of the same account that are there now.
pub(super) async fn sessions(
    caller: Caller,
    State(pool): State<PgPool>,
    headers: HeaderMap,
    params: Params,
) -> Answer<Json<Value>> {
    let looks = params.id("controllablebyuserid")?;
    caller.is(looks)?;
    note(&caller, &headers, |_| {});
    let account = caller.rights.account;
    let device = params.get("deviceid");
    let mut found: Vec<(Uuid, App)> = apps()
        .iter()
        .filter(|(session, app)| match looks {
            Some(_) => app.account == account && app.controllable && app.line.is_some(),
            None => **session == caller.session,
        })
        .filter(|(_, app)| device.is_none_or(|id| app.device_id.as_deref() == Some(id)))
        .map(|(session, app)| (*session, app.clone()))
        .collect();
    found.sort_by(|a, b| (&a.1.device, a.0).cmp(&(&b.1.device, b.0)));
    let mut titles: Vec<Uuid> = found
        .iter()
        .filter_map(|(_, app)| Some(app.now()?.title))
        .collect();
    titles.sort_unstable();
    titles.dedup();
    let mut items: HashMap<String, Value> = HashMap::new();
    for item in item::read(&pool, &caller, &titles, Parts::Card).await? {
        let Json(value) = item::json(&item)?;
        items.insert(item.id, value);
    }
    let mut answer = Vec::with_capacity(found.len());
    for (session, app) in found {
        let mut one = described(&caller, session)?;
        let there = app.line.is_some() && app.controllable;
        one["SupportsMediaControl"] = there.into();
        one["SupportsRemoteControl"] = there.into();
        one["PlayableMediaTypes"] = json!(app.media);
        one["SupportedCommands"] = json!(app.commands);
        one["Capabilities"] = json!({
            "PlayableMediaTypes": app.media,
            "SupportedCommands": app.commands,
            "SupportsMediaControl": app.controllable,
            "SupportsPersistentIdentifier": true,
        });
        for (name, value) in [
            ("Client", &app.client),
            ("DeviceName", &app.device),
            ("DeviceId", &app.device_id),
            ("ApplicationVersion", &app.version),
        ] {
            if let Some(value) = value {
                one[name] = value.as_str().into();
            }
        }
        if let Some((_, at)) = app.reported {
            one["LastPlaybackCheckIn"] = time(at).into();
        }
        if let Some(playing) = app.now()
            && let Some(item) = items.get(&id(playing.title))
        {
            one["NowPlayingItem"] = item.clone();
            one["PlayState"] = playing.state.clone();
            if let Some(file) = playing.file {
                // Signed for the one that asks, as in every other answer.
                one["PlayState"]["MediaSourceId"] = id(address::of(caller.session, file)?).into();
            }
        }
        answer.push(one);
    }
    Ok(Json(answer.into()))
}

/// Send an order to an app of the same account.
async fn pass(caller: &Caller, session: Uuid, order: Order) -> Answer<StatusCode> {
    let line = apps()
        .get(&session)
        .filter(|app| app.account == caller.rights.account && app.controllable)
        .and_then(|app| Some(app.line.as_ref()?.1.clone()))
        .ok_or(Refusal::Missing)?;
    let (kind, mut data) = order;
    data["ControllingUserId"] = id(caller.rights.account).into();
    line.try_send((kind, data))
        .map_err(|_| Refusal::Unavailable)?;
    Ok(StatusCode::NO_CONTENT)
}

fn whole(params: &Params, name: &'static str) -> Answer<Option<i64>> {
    params
        .get(name)
        .map(|text| text.parse().map_err(|_| Refusal::Invalid(name)))
        .transpose()
}

/// Play these titles.
pub(super) async fn play(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
    params: Params,
) -> Answer<StatusCode> {
    let session = named(&names, "session")?;
    let way = params
        .get("playcommand")
        .and_then(|way| written(&WAYS, way))
        .ok_or(Refusal::Invalid("playCommand"))?;
    let titles: Vec<Uuid> = params.ids("itemids").collect::<Answer<_>>()?;
    let first = *titles.first().ok_or(Refusal::Invalid("itemIds"))?;
    if titles.len() > 1000 {
        return Err(Refusal::Invalid("itemIds"));
    }
    exists(&pool, &caller, first).await?;
    let mut data = json!({
        "ItemIds": titles.into_iter().map(id).collect::<Vec<_>>(),
        "PlayCommand": way,
    });
    for (name, key) in [
        ("StartPositionTicks", "startpositionticks"),
        ("AudioStreamIndex", "audiostreamindex"),
        ("SubtitleStreamIndex", "subtitlestreamindex"),
        ("StartIndex", "startindex"),
    ] {
        if let Some(number) = whole(&params, key)? {
            data[name] = number.into();
        }
    }
    // The ID of a version is signed for one sign-in, so the other gets its own.
    if let Some(source) = params.get("mediasourceid")
        && let Some(file) = media::chosen(&pool, &caller, first, Some(source)).await?
    {
        data["MediaSourceId"] = id(address::of(session, file)?).into();
    }
    pass(&caller, session, ("Play", data)).await
}

/// Pause, go on, seek and such.
pub(super) async fn order(caller: Caller, names: Names, params: Params) -> Answer<StatusCode> {
    let said = names.get("order").map(String::as_str).unwrap_or_default();
    let command = written(&ORDERS, said).ok_or(Refusal::Invalid("command"))?;
    let mut data = json!({ "Command": command });
    if let Some(ticks) = whole(&params, "seekpositionticks")? {
        data["SeekPositionTicks"] = ticks.into();
    }
    pass(&caller, named(&names, "session")?, ("Playstate", data)).await
}

/// The volume, the tracks, and whatever else the app said that it can do.
pub(super) async fn command(caller: Caller, names: Names, body: Bytes) -> Answer<StatusCode> {
    let session = named(&names, "session")?;
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    let said = match names.get("name") {
        Some(name) => name.as_str(),
        None => field(&body, "Name")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    };
    let known = apps()
        .get(&session)
        .filter(|app| app.account == caller.rights.account)
        .ok_or(Refusal::Missing)?
        .commands
        .iter()
        .find(|name| name.eq_ignore_ascii_case(said))
        .cloned();
    let name = known.ok_or(Refusal::Invalid("Name"))?;
    let arguments: serde_json::Map<String, Value> = field(&body, "Arguments")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, value)| value.is_string())
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let data = json!({ "Name": name, "Arguments": arguments });
    pass(&caller, session, ("GeneralCommand", data)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abilities_come_in_a_body_or_an_address() {
        let body = json!({"playableMediaTypes": ["Video", 3], "SupportedCommands": "Mute,Unmute"});
        let none = Params::default();
        assert_eq!(texts(&body, &none, "PlayableMediaTypes"), ["Video"]);
        assert_eq!(texts(&body, &none, "SupportedCommands"), ["Mute", "Unmute"]);
        let query = Params::read("playableMediaTypes=Audio,Video");
        let found = texts(&Value::Null, &query, "PlayableMediaTypes");
        assert_eq!(found, ["Audio", "Video"]);
    }

    #[test]
    fn an_order_is_written_as_the_apps_read_it() {
        assert_eq!(written(&ORDERS, "nexttrack"), Some("NextTrack"));
        assert_eq!(written(&ORDERS, "format"), None);
    }
}
