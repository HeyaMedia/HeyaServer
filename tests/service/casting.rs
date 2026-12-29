//! Playback on a Chromecast. A stand-in on this computer speaks its protocol
//! and fetches what it is told to play, as the page of Google does.
use std::{
    panic::Location,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use reqwest::Method;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{broadcast, mpsc},
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use uuid::Uuid;

use super::{
    play_audio::album,
    support::{Api, Postgres, Service, eventually},
    video_made::drawn,
};

const RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
const MEDIA: &str = "urn:x-cast:com.google.cast.media";
const PAGE: &str = "page-1";

#[derive(Default)]
struct State {
    open: bool,
    /// What was loaded, and the status and first bytes of its address.
    loaded: Vec<(Value, u16, Vec<u8>)>,
    picture: Option<u16>,
    player: String,
    reason: Option<&'static str>,
    place: f64,
    /// Since when it plays from there, while it reads a stream.
    since: Option<Instant>,
    /// It takes one address for each song only.
    old: bool,
    refused: u32,
    /// Where the server is after a new start, when it has another port. Empty
    /// until the test knows it.
    moved: Option<String>,
    /// What came of each stream, and whether it came to its end.
    streams: Vec<(Vec<u8>, Option<bool>)>,
    media: i64,
    volume: f64,
    /// How loud the page plays the titles, each time that somebody said so.
    levels: Vec<f64>,
    subtitles: Option<String>,
    connections: u32,
    /// So often it still refuses to open the page, as a television does that
    /// wakes up.
    asleep: u32,
    launches: u32,
}

impl State {
    fn now(&self) -> f64 {
        let moved = self
            .since
            .map_or(0.0, |since| since.elapsed().as_secs_f64());
        self.place + moved
    }

    fn receiver(&self, request: &Value) -> Value {
        let page = json!({"appId": "CC1AD845", "sessionId": "session-1", "transportId": PAGE});
        let apps = if self.open { vec![page] } else { vec![] };
        json!({"type": "RECEIVER_STATUS", "requestId": request,
            "status": {"applications": apps, "volume": {"level": self.volume}}})
    }

    fn media(&self, request: &Value) -> Value {
        let status = match self.loaded.last() {
            Some((load, ..)) if self.media > 0 => vec![json!({
                "mediaSessionId": self.media, "playerState": self.player,
                "idleReason": self.reason, "currentTime": self.now(), "media": load["media"],
            })],
            _ => vec![],
        };
        json!({"type": "MEDIA_STATUS", "requestId": request, "status": status})
    }
}

/// What the test does to the device.
#[derive(Clone, Copy)]
enum Event {
    /// The title played to its end.
    Finish,
    /// The network of the device goes away for a moment.
    Drop,
    /// Somebody opens another app on it.
    Taken,
}

#[derive(Clone)]
struct Device {
    port: u16,
    state: Arc<Mutex<State>>,
    events: broadcast::Sender<Event>,
}

fn is_stream(load: &Value) -> bool {
    let address = load["media"]["contentId"].as_str();
    address.unwrap().contains("/v1/players/streams/")
}

fn text(out: &mut Vec<u8>, tag: u8, text: &str) {
    out.push(tag);
    let mut length = text.len();
    while length >= 0x80 {
        out.push(length as u8 | 0x80);
        length >>= 7;
    }
    out.push(length as u8);
    out.extend(text.as_bytes());
}

async fn write(stream: &mut TlsStream<TcpStream>, from: &str, space: &str, body: &Value) {
    let mut message = vec![0x08, 0];
    text(&mut message, 0x12, from);
    text(&mut message, 0x1a, "*");
    text(&mut message, 0x22, space);
    message.extend([0x28, 0]);
    text(&mut message, 0x32, &body.to_string());
    let _ = stream
        .write_all(&(message.len() as u32).to_be_bytes())
        .await;
    let _ = stream.write_all(&message).await;
    let _ = stream.flush().await;
}

/// The namespace and the content of a message.
fn read(message: &[u8]) -> (String, Value) {
    let (mut at, mut space, mut body) = (0, String::new(), Value::Null);
    let number = |at: &mut usize| {
        let (mut value, mut shift) = (0usize, 0);
        loop {
            let byte = message[*at];
            *at += 1;
            value |= usize::from(byte & 0x7f) << shift;
            shift += 7;
            if byte < 0x80 {
                return value;
            }
        }
    };
    while at < message.len() {
        let tag = number(&mut at);
        let value = number(&mut at);
        if tag & 7 == 2 {
            let field = &message[at..at + value];
            at += value;
            match tag >> 3 {
                4 => space = String::from_utf8(field.to_vec()).unwrap(),
                6 => body = serde_json::from_slice(field).unwrap(),
                _ => {}
            }
        }
    }
    (space, body)
}

impl Device {
    async fn start() -> Self {
        let made = rcgen::generate_simple_self_signed(vec!["cast".into()]).unwrap();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(made.signing_key.serialize_der()));
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![made.cert.der().clone()], key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let device = Self {
            port: listener.local_addr().unwrap().port(),
            state: Arc::new(Mutex::new(State {
                volume: 0.5,
                ..State::default()
            })),
            events: broadcast::channel(8).0,
        };
        let own = device.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let (own, acceptor) = (own.clone(), acceptor.clone());
                tokio::spawn(async move {
                    if let Ok(stream) = acceptor.accept(socket).await {
                        own.state.lock().unwrap().connections += 1;
                        own.serve(stream).await;
                    }
                });
            }
        });
        device
    }

    async fn serve(self, mut stream: TlsStream<TcpStream>) {
        let mut events = self.events.subscribe();
        let (loads, mut fetched) = mpsc::unbounded_channel::<Value>();
        let mut bytes = Vec::new();
        loop {
            while bytes.len() >= 4 {
                let length = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
                if bytes.len() < 4 + length {
                    break;
                }
                let (space, body) = read(&bytes[4..4 + length]);
                bytes.drain(..4 + length);
                if let Some((from, answer)) = self.answer(&space, &body, &loads) {
                    write(&mut stream, from, &space, &answer).await;
                }
            }
            tokio::select! {
                read = stream.read_buf(&mut bytes) => if read.unwrap_or(0) == 0 { return },
                Some(request) = fetched.recv() => {
                    if let Some(request) = request.get("refused") {
                        let no = json!({"type": "LOAD_FAILED", "requestId": request});
                        write(&mut stream, PAGE, MEDIA, &no).await;
                        continue;
                    }
                    let status = self.state.lock().unwrap().media(&request);
                    write(&mut stream, PAGE, MEDIA, &status).await;
                }
                event = events.recv() => match event.unwrap() {
                    Event::Drop => return,
                    Event::Finish => {
                        let status = {
                            let mut state = self.state.lock().unwrap();
                            (state.player, state.reason) = ("IDLE".into(), Some("FINISHED"));
                            state.media(&json!(0))
                        };
                        write(&mut stream, PAGE, MEDIA, &status).await;
                    }
                    Event::Taken => {
                        let status = {
                            let mut state = self.state.lock().unwrap();
                            state.open = false;
                            state.receiver(&json!(0))
                        };
                        write(&mut stream, "receiver-0", RECEIVER, &status).await;
                    }
                }
            }
        }
    }

    fn answer(
        &self,
        space: &str,
        body: &Value,
        loads: &mpsc::UnboundedSender<Value>,
    ) -> Option<(&'static str, Value)> {
        let mut state = self.state.lock().unwrap();
        let request = &body["requestId"];
        match (space, body["type"].as_str().unwrap()) {
            (RECEIVER, kind) => {
                match kind {
                    "LAUNCH" => {
                        state.launches += 1;
                        if state.asleep > 0 {
                            state.asleep -= 1;
                            let no = json!({"type": "LAUNCH_ERROR", "requestId": request,
                                "reason": "CANCELLED"});
                            return Some(("receiver-0", no));
                        }
                        state.open = true;
                    }
                    "STOP" => (state.open, state.media) = (false, 0),
                    "SET_VOLUME" => state.volume = body["volume"]["level"].as_f64().unwrap(),
                    _ => {}
                }
                Some(("receiver-0", state.receiver(request)))
            }
            (MEDIA, "LOAD") => {
                let (own, load, loads) = (self.clone(), body.clone(), loads.clone());
                tokio::spawn(async move { own.load(load, loads).await });
                // A last word about the title before, as after a question that
                // crossed with this one.
                Some((PAGE, state.media(&json!(0))))
            }
            (MEDIA, kind) => {
                match kind {
                    "PLAY" => {
                        state.player = "PLAYING".into();
                        let stream = state.loaded.last().is_some_and(|l| is_stream(&l.0));
                        state.since = stream.then(Instant::now);
                    }
                    "PAUSE" => {
                        (state.place, state.since) = (state.now(), None);
                        state.player = "PAUSED".into();
                    }
                    "SET_VOLUME" => {
                        let level = body["volume"]["level"].as_f64().unwrap();
                        state.levels.push(level);
                    }
                    "SEEK" => state.place = body["currentTime"].as_f64().unwrap(),
                    _ => {}
                }
                Some((PAGE, state.media(request)))
            }
            (space, "GET_DEVICE_INFO") if space.ends_with("receiver.discovery") => {
                let info = json!({"type": "DEVICE_INFO", "requestId": request, "deviceId": "A-bc",
                    "friendlyName": "Living room", "deviceModel": "Chromecast Ultra",
                    "deviceCapabilities": 6149});
                Some(("receiver-0", info))
            }
            (space, "PING") if space.ends_with("heartbeat") => {
                Some(("receiver-0", json!({"type": "PONG"})))
            }
            _ => None,
        }
    }

    /// Fetch as a browser on another origin does.
    async fn load(self, load: Value, loads: mpsc::UnboundedSender<Value>) {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let origin = |request: reqwest::RequestBuilder| {
            request.header("origin", "https://www.gstatic.com").send()
        };
        let mut url = load["media"]["contentId"].as_str().unwrap().to_owned();
        let moved = loop {
            let moved = self.with(|state| state.moved.clone());
            if moved.as_deref() != Some("") {
                break moved;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        if let Some(server) = moved {
            url = server + &url[url.find("/v1/").unwrap()..];
        }
        if is_stream(&load) {
            let mut state = self.state.lock().unwrap();
            if state.old {
                state.refused += 1;
                let _ = loads.send(json!({"refused": load["requestId"]}));
                return;
            }
        }
        let asked = client.request(Method::OPTIONS, &url);
        assert_eq!(origin(asked).await.unwrap().status(), 204);
        let answer = origin(client.get(&url).header("range", "bytes=0-6")).await;
        let answer = answer.unwrap();
        assert_eq!(answer.headers()["access-control-allow-origin"], "*");
        let status = answer.status().as_u16();
        let bytes = if is_stream(&load) {
            self.listen(answer).await
        } else {
            answer.bytes().await.unwrap().to_vec()
        };
        let mut picture = None;
        if let Some(url) = load["media"]["metadata"]["images"][0]["url"].as_str() {
            picture = Some(origin(client.get(url)).await.unwrap().status().as_u16());
        }
        let mut subtitles = None;
        if load["activeTrackIds"] == json!([1]) {
            let url = load["media"]["tracks"][0]["trackContentId"]
                .as_str()
                .unwrap();
            let answer = origin(client.get(url)).await.unwrap();
            assert_eq!(answer.headers()["access-control-allow-origin"], "*");
            subtitles = Some(answer.text().await.unwrap());
        }
        let request = load["requestId"].clone();
        {
            let mut state = self.state.lock().unwrap();
            state.place = load["currentTime"].as_f64().unwrap();
            let begins = load["autoplay"] == true;
            let player = if begins { "PLAYING" } else { "PAUSED" };
            (state.player, state.reason) = (player.into(), None);
            state.since = (begins && is_stream(&load)).then(Instant::now);
            state.subtitles = subtitles;
            (state.media, state.picture) = (state.media + 1, picture);
            state.loaded.push((load, status, bytes));
        }
        let _ = loads.send(request);
    }

    /// Read a stream as it comes. Its first bytes.
    async fn listen(&self, mut answer: reqwest::Response) -> Vec<u8> {
        let first = answer.chunk().await.unwrap().unwrap().to_vec();
        let (own, number) = {
            let mut state = self.state.lock().unwrap();
            state.streams.push((first.clone(), None));
            (self.clone(), state.streams.len() - 1)
        };
        tokio::spawn(async move {
            loop {
                let part = answer.chunk().await;
                let mut state = own.state.lock().unwrap();
                match part {
                    Ok(Some(part)) => state.streams[number].0.extend(part),
                    end => {
                        state.streams[number].1 = Some(end.is_ok());
                        return;
                    }
                }
            }
        });
        first
    }

    fn report(&self, server: &str, address: &str) -> Value {
        json!({"server": server, "devices": [{"kind": "cast", "key": "abc", "name": "Living room",
            "model": "Chromecast Ultra", "address": address, "port": self.port, "video": true}]})
    }

    fn with<T>(&self, look: impl FnOnce(&State) -> T) -> T {
        look(&self.state.lock().unwrap())
    }
}

/// Wait until the device looks so in the list of players. It names the place
/// in the test and what the list said last when that never happens.
#[track_caller]
pub fn player(api: &Api<'_>, shows: impl Fn(&Value) -> bool) -> impl Future<Output = Value> {
    let asked = Location::caller();
    async move {
        let mut last = Value::Null;
        for _ in 0..600 {
            last = api.get("/v1/players").await["players"].take();
            let all = last.as_array().unwrap();
            let found = all.iter().find(|player| player["kind"] == "cast");
            if let Some(found) = found.filter(|found| shows(found)) {
                return found.clone();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("{asked}: the list of players says {last}")
    }
}

pub async fn command(api: &Api<'_>, id: &str, body: Value) {
    let path = format!("/v1/players/{id}/commands");
    api.request(Method::POST, &path, Some(&body), 202).await;
}

pub async fn titles(db: &PgPool, kind: &str) -> Vec<Uuid> {
    let list = "SELECT id FROM entities WHERE kind=$1 ORDER BY display_title,id";
    let list = sqlx::query_scalar(list).bind(kind);
    list.fetch_all(db).await.unwrap()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn a_chromecast_plays_the_queue_and_films_without_the_app() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_TEST_CAST_STANDIN", "1");
    let (music, films) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    album(music.path()).await;
    #[rustfmt::skip]
    let encode = [
        "-f", "lavfi", "-i", "sine=f=440:d=60", "-f", "lavfi", "-i", "sine=f=880:d=60",
        "-map", "0", "-map", "1", "-map", "2", "-c:a", "aac", "-metadata:s:a:0", "language=eng",
        "-metadata:s:a:1", "language=deu", "-c:v", "libx264", "-pix_fmt", "yuv420p",
    ];
    let cue = "1\n00:00:01,000 --> 00:00:50,000\nA line to read\n";
    std::fs::write(films.path().join("Clip (2024).en.srt"), cue).unwrap();
    let clip = films.path().join("Clip (2024).mp4");
    drawn("color=blue:size=320x180:rate=24:d=60", &encode, &clip).await;
    service.cli(&["migrate"]).await;
    for (name, kind, root) in [("songs", "music", &music), ("films", "movies", &films)] {
        let root = root.path().to_str().unwrap();
        service.cli(&["library", "add", name, kind, root]).await;
        service.cli(&["library", "scan", name]).await;
    }
    let (songs, film) = (titles(&db, "track").await, titles(&db, "movie").await[0]);
    let owner = service.create_account("owner", true).await;
    let guest = service.create_account("guest", false).await;
    for library in ["songs", "films"] {
        service.cli(&["user", "grant", "owner", library]).await;
    }
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let other = Api::login(&service, &server, &guest).await;

    // An app reports what it sees. Only its account gets the device. This one
    // refuses a stream of several songs, so it gets each one by itself.
    let device = Device::start().await;
    device.state.lock().unwrap().old = true;
    let here = server.url("");
    let nearby = "/v1/players/nearby";
    let away = device.report(&here, "8.8.8.8");
    let refused = api.request(Method::PUT, nearby, Some(&away), 400).await;
    assert_eq!(refused["code"], "not_a_private_address");
    for forbidden in ["169.254.169.254", "fe80::1"] {
        let bad = device.report(&here, forbidden);
        let refused = api.request(Method::PUT, nearby, Some(&bad), 400).await;
        assert_eq!(refused["code"], "not_a_private_address", "{forbidden}");
    }
    // A client-supplied server address is ignored: the device always fetches
    // from the server's own address.
    let near = device.report("http://10.0.0.99:9999", "127.0.0.1");
    api.request(Method::PUT, nearby, Some(&near), 204).await;
    let idle = player(&api, |_| true).await;
    let id = idle["id"].as_str().unwrap().to_owned();
    assert_eq!(idle["name"], "Living room");
    assert_eq!(
        (&idle["state"], &idle["video"]),
        (&json!("ready"), &json!(true))
    );
    assert!(idle["item"].is_null());
    assert_eq!(other.get("/v1/players").await["players"], json!([]));
    let start = json!({"command": "start"});
    let path = format!("/v1/players/{id}/commands");
    other.request(Method::POST, &path, Some(&start), 404).await;

    // The queue starts, and the device can read the song and its cover.
    let queue = json!({"op_id": Uuid::now_v7(), "op": "replace", "items": songs, "index": 0,
        "expected_revision": api.get("/v1/profile/queue?format=operations").await["revision"]});
    let ops = "/v1/profile/queue/ops";
    api.request(Method::POST, ops, Some(&queue), 200).await;
    command(&api, &id, start.clone()).await;
    let playing = player(&api, |p| {
        !p["item"].is_null() && p["paused"] == false && p["state"] == "ready"
    })
    .await;
    assert_eq!(playing["item"], json!(songs[0]));
    assert_eq!(playing["volume"], 0.5);
    device.with(|state| {
        let (load, status, bytes) = &state.loaded[0];
        assert_eq!((*status, &bytes[..4]), (206, &b"fLaC"[..]));
        assert_eq!(load["media"]["contentType"], "audio/flac");
        assert_eq!(load["media"]["metadata"]["artist"], "Sine");
        assert_ne!(state.picture, Some(404));
        assert_eq!(state.refused, 1);
    });

    // Its commands.
    command(&api, &id, json!({"command": "pause"})).await;
    player(&api, |p| p["paused"] == true && p["state"] == "ready").await;
    command(&api, &id, json!({"command": "seek", "position_ms": 3000})).await;
    player(&api, |p| p["position_ms"] == 3000).await;
    command(&api, &id, json!({"command": "volume", "level": 0.25})).await;
    player(&api, |p| p["volume"] == 0.25).await;
    assert_eq!(device.with(|state| state.volume), 0.25);

    // The end of a song leads to the next, for the queue of the account too.
    device.events.send(Event::Finish).ok().unwrap();
    player(&api, |p| {
        p["item"] == json!(songs[1]) && p["paused"] == false
    })
    .await;
    let current: Uuid = sqlx::query_scalar(
        "SELECT i.entity_id FROM lists l JOIN list_items i ON i.origin='saved' AND i.id=l.current_item_id
         WHERE l.origin='saved' AND l.type='queue'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(current, songs[1]);
    let open: i64 = sqlx::query_scalar("SELECT count(*) FROM playbacks")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(open, 1);

    // The same song again, not louder than the account wants it.
    let wish = "INSERT INTO config(account_id,key,value)
        SELECT id,'loudness_target','-23' FROM accounts WHERE username='owner'";
    sqlx::query(wish).execute(&db).await.unwrap();
    command(&api, &id, json!({"command": "repeat", "repeat": "one"})).await;
    player(&api, |p| p["repeat"] == "one").await;
    let loads = device.with(|state| state.loaded.len());
    for turn in 1..=2 {
        device.events.send(Event::Finish).ok().unwrap();
        eventually("the song begins again", async || {
            (device.with(|state| state.loaded.len()) == loads + turn).then_some(())
        })
        .await;
        player(&api, |p| {
            p["item"] == json!(songs[1]) && p["paused"] == false
        })
        .await;
    }
    let level = device.with(|state| *state.levels.last().unwrap());
    assert!((0.1..1.0).contains(&level), "{level}");

    // A lost connection comes back without a new load.
    let loads = device.with(|state| state.loaded.len());
    device.events.send(Event::Drop).ok().unwrap();
    player(&api, |p| p["state"] == "connecting").await;
    player(&api, |p| p["state"] == "ready" && p["paused"] == false).await;
    assert_eq!(device.with(|state| state.loaded.len()), loads);

    // Every change of the queue was accepted.
    assert!(
        !server.log().contains("could not change the queue"),
        "{}",
        server.log()
    );

    // So does a restart of the server, before any app says anything.
    server.stop().await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let again = player(&api, |p| p["state"] == "ready" && p["paused"] == false).await;
    assert_eq!(
        (again["id"].as_str().unwrap(), &again["item"]),
        (&*id, &json!(songs[1]))
    );
    assert_eq!(device.with(|state| state.loaded.len()), loads);
    assert_eq!(again["repeat"], "one");
    command(&api, &id, json!({"command": "repeat", "repeat": "off"})).await;
    // This server has another port now, which the app reports.
    let near = device.report(&server.url(""), "127.0.0.1");
    api.request(Method::PUT, nearby, Some(&near), 204).await;
    command(&api, &id, json!({"command": "next"})).await;
    player(&api, |p| {
        p["item"] == json!(songs[2]) && p["paused"] == false
    })
    .await;

    // A film takes the place of the music.
    command(
        &api,
        &id,
        json!({"command": "open", "item": film, "position_ms": 20_000}),
    )
    .await;
    player(&api, |p| p["item"] == json!(film) && p["paused"] == false).await;
    device.with(|state| {
        let (load, status, _) = state.loaded.last().unwrap();
        assert!([200, 206].contains(status), "{status}");
        assert_eq!(load["currentTime"], 20.0);
        assert_eq!(load["media"]["metadata"]["metadataType"], 1);
    });

    // Other tracks load it again at its place, and it stays paused.
    let all = api.get(&format!("/v1/items/{film}/tracks")).await;
    let (german, text) = (
        &all["audio_tracks"][1]["id"],
        &all["subtitle_tracks"][0]["id"],
    );
    let first = player(&api, |p| p["state"] == "ready").await;
    assert_eq!(first["file_id"], all["file_id"]);
    assert_ne!(&first["audio_track"], german);
    let pick = json!({"command": "tracks", "audio_track": german, "subtitle_track": text});
    command(&api, &id, pick).await;
    player(&api, |p| {
        p["audio_track"] == *german && p["subtitle_track"] == *text && p["state"] == "ready"
    })
    .await;
    device.with(|state| {
        let place = state.loaded.last().unwrap().0["currentTime"]
            .as_f64()
            .unwrap();
        assert!((20.0..30.0).contains(&place), "{place}");
        let read = state.subtitles.as_ref().unwrap();
        assert!(
            read.starts_with("WEBVTT") && read.contains("A line to read"),
            "{read}"
        );
    });
    // Both at once: the device has not said yet that it paused.
    command(&api, &id, json!({"command": "pause"})).await;
    command(
        &api,
        &id,
        json!({"command": "tracks", "subtitle_track": -1}),
    )
    .await;
    let still = player(&api, |p| {
        p["subtitle_track"].is_null() && p["state"] == "ready"
    })
    .await;
    assert_eq!(
        (&still["paused"], &still["audio_track"]),
        (&json!(true), german)
    );
    assert!(device.with(|state| state.subtitles.is_none()));

    // Stop closes the page and keeps the place.
    command(&api, &id, json!({"command": "stop"})).await;
    player(&api, |p| p["item"].is_null()).await;
    eventually("the page is closed", async || {
        (!device.with(|state| state.open)).then_some(())
    })
    .await;
    let place = api.get(&format!("/v1/items/{film}")).await["item"]["position"].as_i64();
    assert!(
        place.is_some_and(|ms| (20_000..40_000).contains(&ms)),
        "{place:?}"
    );
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM cast_playbacks")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(kept, 0);

    // Somebody else opens another app there: Heya lets go.
    command(&api, &id, start.clone()).await;
    player(&api, |p| {
        p["paused"] == false && p["state"] == "ready" && !p["item"].is_null()
    })
    .await;
    device.events.send(Event::Taken).ok().unwrap();
    player(&api, |p| p["item"].is_null() && p["state"] == "ready").await;

    // A device that is off.
    let mut gone = device.report(&server.url(""), "127.0.0.1");
    gone["devices"][0]["port"] = 1.into();
    api.request(Method::PUT, nearby, Some(&gone), 204).await;
    command(&api, &id, start).await;
    let off = player(&api, |p| p["state"] == "unreachable").await;
    assert!(off["item"].is_null());

    // Without a report the device leaves the list.
    let none = json!({"server": server.url(""), "devices": []});
    api.request(Method::PUT, nearby, Some(&none), 204).await;
    let list = api.get("/v1/players").await;
    assert_eq!(list["players"], json!([]));
    tokio::time::sleep(Duration::from_millis(50)).await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_administrator_sets_the_casting_address() {
    let pg = Postgres::start().await;
    let (url, _db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;

    // The address for devices is a setting.
    let setting = "/v1/admin/network/casting";
    assert_eq!(api.get(setting).await, json!({"address": null}));
    let wrong = json!({"address": "nas"});
    api.request(Method::PUT, setting, Some(&wrong), 400).await;
    let right = json!({"address": "http://192.168.1.2:3070"});
    api.request(Method::PUT, setting, Some(&right), 204).await;
    assert_eq!(api.get(setting).await, right);
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_administrator_adds_a_device_and_chooses_who_may_use_it() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_TEST_CAST_STANDIN", "1");
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let guest = service.create_account("guest", false).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let other = Api::login(&service, &server, &guest).await;
    let device = Device::start().await;
    let (devices, nearby) = ("/v1/admin/devices", "/v1/players/nearby");
    let sees = async |api: &Api<'_>, report: &Value| {
        api.request(Method::PUT, nearby, Some(report), 204).await;
        let list = api.get("/v1/players").await;
        list["players"].as_array().unwrap().len()
    };

    let typed = |address: &str, port| json!({"address": address, "port": port});
    for (address, port, status, code) in [
        ("8.8.8.8", 8009, 400, "not_a_private_address"),
        ("127.0.0.1", 1, 409, "device_unreachable"),
    ] {
        let body = typed(address, port);
        let no = api
            .request(Method::POST, devices, Some(&body), status)
            .await;
        assert_eq!(no["code"], code);
    }
    let body = typed("127.0.0.1", device.port);
    other.request(Method::POST, devices, Some(&body), 403).await;
    let made = api.request(Method::POST, devices, Some(&body), 201).await;
    assert_eq!(made["name"], "Living room");
    assert_eq!(
        (&made["video"], &made["by_hand"]),
        (&json!(true), &json!(true))
    );

    // An app at home gets it without a find of its own, and only once.
    let none = json!({"server": server.url(""), "devices": []});
    let found = device.report(&server.url(""), "127.0.0.1");
    assert_eq!(sees(&other, &none).await, 1);
    assert_eq!(sees(&other, &found).await, 1);
    let all = api.get(devices).await;
    assert_eq!(all.as_array().unwrap().len(), 1);

    // A limit counts at once, also under another name.
    let path = format!("{devices}/{}", made["id"].as_str().unwrap());
    let few = json!({"everyone": false, "accounts": []});
    api.request(Method::PUT, &path, Some(&few), 204).await;
    assert_eq!(other.get("/v1/players").await["players"], json!([]));
    let mut disguised = found.clone();
    disguised["devices"][0]["key"] = "another".into();
    let unknown = json!({"server": server.url(""), "devices": [{"kind": "cast",
        "key": "stranger", "name": "Probe", "model": "Cast", "address": "192.168.1.77",
        "port": 8009, "video": false}]});
    for report in [&none, &found, &disguised, &unknown] {
        assert_eq!(sees(&other, report).await, 0);
    }
    // The restricted account could not add unknown devices or alter the manual one.
    assert_eq!(api.get(devices).await.as_array().unwrap().len(), 1);
    assert_eq!(sees(&api, &none).await, 1);
    let account: Uuid = sqlx::query_scalar("SELECT id FROM accounts WHERE username='guest'")
        .fetch_one(&db)
        .await
        .unwrap();
    let named = json!({"everyone": false, "accounts": [account]});
    api.request(Method::PUT, &path, Some(&named), 204).await;
    assert_eq!(sees(&other, &none).await, 1);
    // A non-admin cannot overwrite an administrator-entered device's address.
    let mut moved = found.clone();
    moved["devices"][0]["address"] = "192.168.1.99".into();
    assert_eq!(sees(&other, &moved).await, 1);
    assert_eq!(api.get(devices).await[0]["address"], "127.0.0.1");
    assert_eq!(api.get(devices).await[0]["accounts"], json!([account]));
    let nobody = json!({"everyone": false, "accounts": [Uuid::now_v7()]});
    api.request(Method::PUT, &path, Some(&nobody), 400).await;

    api.request(Method::DELETE, &path, None, 204).await;
    assert_eq!(other.get("/v1/players").await["players"], json!([]));
    assert_eq!(sees(&other, &none).await, 0);
    assert_eq!(sees(&other, &found).await, 1);
    server.stop().await;
}

/// The sound that a device got: its seconds, and the quietest twentieth of a
/// second with its number, but for the short fade at the start and the very end.
async fn sound(flac: &[u8]) -> (f64, (usize, f32)) {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), flac).unwrap();
    let mut read = tokio::process::Command::new("ffmpeg");
    read.args(["-v", "error", "-i"]).arg(file.path());
    read.args(["-ac", "1", "-ar", "8000", "-f", "f32le", "pipe:1"]);
    let pcm = read.output().await.unwrap().stdout;
    let pcm: Vec<f32> = (pcm.as_chunks::<4>().0.iter())
        .map(|&sample| f32::from_le_bytes(sample))
        .collect();
    let end = pcm.len().saturating_sub(800);
    let loud = |part: &[f32]| (part.iter().map(|s| s * s).sum::<f32>() / 400.0).sqrt();
    let parts = pcm[..end]
        .as_chunks::<400>()
        .0
        .iter()
        .map(|part| loud(part))
        .enumerate()
        .skip(2);
    let quietest = parts.min_by(|a, b| a.1.total_cmp(&b.1));
    (pcm.len() as f64 / 8000.0, quietest.unwrap_or_default())
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn songs_reach_a_chromecast_as_one_stream() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_TEST_CAST_STANDIN", "1");
    let (music, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    album(music.path()).await;
    service.cli(&["migrate"]).await;
    let root = music.path().to_str().unwrap();
    service
        .cli(&["library", "add", "songs", "music", root])
        .await;
    service.cli(&["library", "scan", "songs"]).await;
    let songs = titles(&db, "track").await;
    let owner = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "songs"]).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let device = Device::start().await;
    let nearby = "/v1/players/nearby";
    let near = device.report(&server.url(""), "127.0.0.1");
    api.request(Method::PUT, nearby, Some(&near), 204).await;
    let id = player(&api, |_| true).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let line_up = async |api: &Api<'_>, items: &[Uuid], purpose: Option<&str>| {
        let queue = json!({"op_id": Uuid::now_v7(), "op": "replace", "items": items, "index": 0,
            "purpose": purpose, "expected_revision":
                api.get("/v1/profile/queue?format=operations").await["revision"]});
        api.request(Method::POST, "/v1/profile/queue/ops", Some(&queue), 200)
            .await;
    };
    let start = json!({"command": "start", "position_ms": 0, "dj_mixing": true});
    let sounds = |song: Uuid| {
        move |p: &Value| p["item"] == json!(song) && p["paused"] == false && p["state"] == "ready"
    };

    // An album without a gap: three songs of six seconds, in one address.
    line_up(&api, &songs, Some("album_playback")).await;
    command(&api, &id, start.clone()).await;
    let first = player(&api, sounds(songs[0])).await;
    assert_eq!(first["dj_mixing"], true);
    device.with(|state| {
        let (load, status, bytes) = &state.loaded[0];
        assert_eq!((*status, &bytes[..4]), (200, &b"fLaC"[..]));
        let about = &load["media"]["metadata"];
        assert_eq!(
            (&about["title"], &about["artist"]),
            (&json!("Waves"), &json!("Sine"))
        );
    });
    for song in &songs[1..] {
        player(&api, sounds(*song)).await;
    }
    let (flac, loads) = eventually("the whole album was sent", async || {
        device.with(|state| {
            let (flac, end) = state.streams.last().unwrap();
            (*end == Some(true)).then(|| (flac.clone(), state.loaded.len()))
        })
    })
    .await;
    assert_eq!(loads, 1);
    let (seconds, quietest) = sound(&flac).await;
    assert!((17.95..18.1).contains(&seconds), "{seconds}");
    assert!(quietest.1 > 0.03, "{quietest:?}");
    eventually("the device played all of it", async || {
        device.with(|state| (state.now() >= seconds).then_some(()))
    })
    .await;
    device.events.send(Event::Finish).ok().unwrap();
    player(&api, |p| p["item"].is_null()).await;
    let (plays, whole): (i64, i64) =
        sqlx::query_as("SELECT count(*),count(*) FILTER (WHERE completed) FROM play_events")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!((plays, whole), (3, 3));
    let open = "SELECT count(*) FROM playbacks";
    let left: i64 = sqlx::query_scalar(open).fetch_one(&db).await.unwrap();
    assert_eq!(left, 0);

    // The chosen overlap counts between songs that somebody put together. A song
    // that leaves the queue is not heard, though the device may have it already.
    let wish = "INSERT INTO config(account_id,key,value)
        SELECT id,'crossfade','2' FROM accounts WHERE username='owner'";
    sqlx::query(wish).execute(&db).await.unwrap();
    line_up(&api, &songs, None).await;
    command(&api, &id, start).await;
    player(&api, sounds(songs[0])).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let queue = api.get("/v1/profile/queue?format=operations").await;
    let next = json!({"op_id": Uuid::now_v7(), "op": "replace", "items": [songs[0], songs[2]],
        "index": 0, "expected_revision": queue["revision"]});
    api.request(Method::POST, "/v1/profile/queue/ops", Some(&next), 200)
        .await;
    player(&api, sounds(songs[2])).await;
    let removed: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM playbacks WHERE entity_id=$1)")
            .bind(songs[1])
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(!removed, "the discarded preload still has a playback");
    let flac = eventually("the mixed songs were sent", async || {
        device.with(|state| {
            let (flac, end) = state.streams.last().unwrap();
            (*end == Some(true)).then(|| flac.clone())
        })
    })
    .await;
    // The first song began anew after about a second, and two overlap.
    let (seconds, quietest) = sound(&flac).await;
    assert!((7.5..9.5).contains(&seconds), "{seconds}");
    assert!(quietest.1 > 0.005, "silence in the mix at {quietest:?}");

    // A seek and a pause.
    command(&api, &id, json!({"command": "pause"})).await;
    player(&api, |p| p["paused"] == true && p["state"] == "ready").await;
    let loads = device.with(|state| state.loaded.len());
    command(&api, &id, json!({"command": "seek", "position_ms": 1500})).await;
    player(&api, |p| {
        p["paused"] == true && p["state"] == "ready" && p["position_ms"] == 1500
    })
    .await;
    device.with(|state| {
        assert_eq!(state.loaded.len(), loads + 1);
        assert_eq!(state.loaded.last().unwrap().0["autoplay"], false);
    });

    // A server that starts makes a new stream from the place of the device.
    device.state.lock().unwrap().moved = Some(String::new());
    server.stop().await;
    let server = service.start("serve").await;
    device.state.lock().unwrap().moved = Some(server.url(""));
    let api = Api::login(&service, &server, &owner).await;
    eventually("the new server took the device up", async || {
        device.with(|state| (state.connections >= 3).then_some(()))
    })
    .await;
    let again = player(&api, |p| p["state"] == "ready" && !p["item"].is_null()).await;
    assert_eq!(
        (&again["item"], &again["paused"]),
        (&json!(songs[2]), &json!(true))
    );
    assert_eq!(again["position_ms"], 1500);
    assert!(
        !server.log().contains("could not change the queue"),
        "{}",
        server.log()
    );
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn a_television_that_wakes_up_starts_once_and_at_the_first_press() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_TEST_CAST_STANDIN", "1");
    let (music, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    album(music.path()).await;
    service.cli(&["migrate"]).await;
    let root = music.path().to_str().unwrap();
    service
        .cli(&["library", "add", "songs", "music", root])
        .await;
    service.cli(&["library", "scan", "songs"]).await;
    let songs = titles(&db, "track").await;
    let owner = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "songs"]).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let device = Device::start().await;
    device.state.lock().unwrap().asleep = 2;
    let near = device.report(&server.url(""), "127.0.0.1");
    api.request(Method::PUT, "/v1/players/nearby", Some(&near), 204)
        .await;
    let id = player(&api, |_| true).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let queue = json!({"op_id": Uuid::now_v7(), "op": "replace", "items": songs, "index": 0,
        "expected_revision": api.get("/v1/profile/queue?format=operations").await["revision"]});
    let ops = "/v1/profile/queue/ops";
    api.request(Method::POST, ops, Some(&queue), 200).await;

    // The list says at once what comes, and goes on saying it while the
    // television refuses. A second and a third press start nothing more.
    let start = json!({"command": "start", "position_ms": 0});
    command(&api, &id, start.clone()).await;
    command(&api, &id, start.clone()).await;
    let waits = player(&api, |p| p["state"] == "connecting").await;
    assert_eq!(waits["item"], json!(songs[0]));
    eventually("the television refused once", async || {
        (device.with(|state| state.launches) > 0).then_some(())
    })
    .await;
    command(&api, &id, start.clone()).await;
    command(&api, &id, json!({"command": "volume", "level": 0.25})).await;
    player(&api, |p| {
        assert_ne!(p["state"], "unreachable");
        p["item"] == json!(songs[0]) && p["paused"] == false && p["state"] == "ready"
    })
    .await;
    // What else was pressed meanwhile still counts.
    player(&api, |p| p["volume"] == 0.25).await;
    device.with(|state| {
        assert_eq!((state.launches, state.loaded.len()), (3, 1));
    });

    // Stop while it wakes up ends the start.
    command(&api, &id, json!({"command": "stop"})).await;
    player(&api, |p| p["item"].is_null() && p["state"] == "ready").await;
    device.state.lock().unwrap().asleep = 100;
    command(&api, &id, start).await;
    player(&api, |p| p["state"] == "connecting").await;
    command(&api, &id, json!({"command": "stop"})).await;
    player(&api, |p| p["item"].is_null() && p["state"] == "ready").await;
    assert_eq!(device.with(|state| state.loaded.len()), 1);
    server.stop().await;
}
