//! Steer one device: open a title, follow what the device says about it, and
//! go on to the next one. Songs go to it as one stream, in which the server mixes
//! them. A device that does not take that gets one address for each song.
use std::{
    collections::{HashSet, VecDeque},
    net::SocketAddr,
    time::{Duration, Instant},
};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{
    sync::{broadcast, mpsc},
    time::MissedTickBehavior,
};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use uuid::Uuid;

use super::{
    Device, Repeat, State, Tracks, air, fetch_address,
    inside::{self, Reply},
    link::{DEVICE, Link, MEDIA, Message, RECEIVER},
    pictures, show,
    stream::{self, Song, Stream},
    title::{
        Leveling, Title, film_profile, gain, level, load, load_stream, song_profile,
        stream_profile, tracks,
    },
};
use crate::{
    account,
    http::{
        files, playback,
        players::{self, Command, Signal},
        profile,
    },
    sonic::ends,
};

/// Google's own page for media, which plays any address.
pub(super) const APP: &str = "CC1AD845";
const TICK: Duration = Duration::from_secs(5);
/// How often the driver looks which song of a stream sounds.
const LOOK: Duration = Duration::from_millis(500);
/// How long the device may take for an answer.
const ANSWER: Duration = Duration::from_secs(10);
/// A television wakes up first.
const LAUNCH: Duration = Duration::from_secs(25);
const LOAD: Duration = Duration::from_secs(40);
/// A television that wakes up refuses its page at first, or drops the
/// connection. For so long the driver tries again, with these waits.
const WAKE: Duration = Duration::from_secs(20);
const PAUSES: [u64; 3] = [1, 2, 3];
/// The waits before each new try after the connection was lost.
const TRIES: [u64; 8] = [1, 2, 4, 8, 15, 30, 30, 30];
/// Titles in a row that did not play, after which the driver gives up.
const FAILURES: u32 = 3;
/// Up to here, "previous" is the title before. Later it begins this one again.
const JUST_BEGUN: u64 = 5_000;

/// Why the driver leaves the device.
#[derive(Debug, PartialEq)]
enum End {
    /// Nothing more to play, or somebody pressed stop.
    Done,
    /// Somebody else uses the device, or closed the page there.
    Taken,
    Unreachable,
    /// The server stops. The device plays on.
    Shutdown,
}

/// A title that did not open. The driver can go on with another one.
enum Failed {
    Title(String),
    End(End),
}

impl From<End> for Failed {
    fn from(end: End) -> Self {
        Self::End(end)
    }
}

type Step<T = ()> = Result<T, End>;

/// The page on the device.
struct Page {
    link: Link,
    /// Its ID, to close it.
    session: String,
    transport: String,
    /// The ID of what is loaded.
    media: Option<i64>,
    /// AirPlay has the address and still needs to finish opening it.
    loading: bool,
    /// How loud it plays titles. None: not known after a reconnect.
    level: Option<f64>,
}

struct Driver {
    pool: PgPool,
    stop: CancellationToken,
    account: Uuid,
    id: Uuid,
    device: Device,
    token: String,
    page: Option<Page>,
    air_video: bool,
    title: Option<Title>,
    volume: f64,
    failures: u32,
    ticks: u32,
    /// What the device reads, while songs play.
    stream: Option<Stream>,
    /// Songs in the stream that the device has not come to.
    ahead: VecDeque<Title>,
    /// The song that is on its way into the stream.
    coming: Option<Coming>,
    /// Songs that did not open. The one after them follows.
    broken: HashSet<Uuid>,
    /// The device or the account gets one address for each song.
    single: bool,
    /// The next song that opens stays paused.
    hold: bool,
    /// The ends of the songs that meet next were looked at again.
    learned: bool,
    /// What somebody pressed while a title was on its way to the device.
    later: VecDeque<Command>,
    /// Since when a title is on its way, until the device says that it plays.
    asked: Option<Instant>,
    /// The play whose picture a speaker shows, in which session, and the work
    /// on it.
    screen: Option<(Uuid, String, AbortOnDropHandle<()>)>,
}

struct Coming {
    song: Uuid,
    task: AbortOnDropHandle<Result<Title, Failed>>,
}

/// What played before the server started.
pub(super) struct Before {
    session: String,
    title: Title,
}

pub(super) fn spawn(
    pool: &PgPool,
    stop: &CancellationToken,
    account: Uuid,
    device: Device,
    mut commands: mpsc::Receiver<Command>,
    before: Option<Before>,
) {
    let mut driver = Driver {
        screen: None,
        pool: pool.clone(),
        stop: stop.clone(),
        account,
        id: device.player(account),
        device,
        token: String::new(),
        page: None,
        air_video: false,
        title: None,
        volume: 1.0,
        failures: 0,
        ticks: 0,
        stream: None,
        ahead: VecDeque::new(),
        coming: None,
        broken: HashSet::new(),
        single: false,
        hold: false,
        learned: false,
        later: VecDeque::new(),
        asked: None,
    };
    tokio::spawn(async move {
        let mut before = before;
        loop {
            let since = Instant::now();
            let end = driver.run(&mut commands, before.take()).await;
            let seconds = since.elapsed().as_secs();
            tracing::info!(player = %driver.id, ?end, seconds, "a Chromecast was left");
            if end == End::Shutdown {
                return;
            }
            driver.leave(end).await;
            driver.later.clear();
            // A command that came meanwhile begins again. The lock is held, so
            // none can come after the last look.
            let mut drivers = super::drivers();
            loop {
                match commands.try_recv() {
                    Ok(command @ (Command::Start { .. } | Command::Open { .. })) => {
                        let own = drivers.get(&driver.id);
                        let _ = own.map(|own| own.try_send(command));
                        break;
                    }
                    Ok(_) => {}
                    Err(_) => {
                        drivers.remove(&driver.id);
                        return;
                    }
                }
            }
            drop(drivers);
            // An app may have seen it at another address since.
            if let Some((_, device)) = players::device(driver.id) {
                driver.device = device;
            }
        }
    });
}

/// Take up the devices that played when the server stopped.
pub(super) async fn resume(pool: &PgPool, stop: &CancellationToken) -> sqlx::Result<()> {
    #[derive(sqlx::FromRow)]
    struct Row {
        account_id: Uuid,
        name: Option<String>,
        device_key: String,
        model: String,
        address: String,
        port: i32,
        shows_video: bool,
        app_session: String,
        entity_id: Uuid,
        file_id: Uuid,
        playback_id: Uuid,
        is_video: bool,
        start_ms: i64,
        duration_ms: Option<i64>,
        play_id: Uuid,
        started_at: crate::Timestamp,
        repeats: String,
        audio_track: Option<i32>,
        subtitle_track: Option<i32>,
        stream_ms: Option<i64>,
        dj_mixing: bool,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT s.account_id,s.device_name AS name,c.device_key,c.model,host(c.address) AS address,
                c.port,c.shows_video,c.app_session,c.entity_id,c.file_id,
                c.playback_id,c.is_video,c.start_ms,c.duration_ms,c.play_id,c.started_at,
                c.repeats,c.audio_track,c.subtitle_track,c.stream_ms,c.dj_mixing
         FROM cast_playbacks c JOIN account_sessions s ON s.id=c.session_id
         JOIN accounts a ON a.id=s.account_id
         WHERE s.revoked_at IS NULL AND s.expires_at>now() AND NOT a.disabled",
    )
    .fetch_all(pool)
    .await?;
    for row in rows {
        let Ok(ip) = row.address.parse() else {
            continue;
        };
        let tracks = row.is_video.then_some(Tracks {
            file_id: row.file_id,
            audio_track: row.audio_track,
            subtitle_track: row.subtitle_track,
        });
        let device = Device {
            key: row.device_key,
            name: row.name.unwrap_or_default(),
            model: row.model,
            video: row.shows_video,
            state: State::Connecting,
            repeat: Repeat::named(&row.repeats),
            dj: row.dj_mixing,
            tracks,
            address: SocketAddr::new(ip, u16::try_from(row.port).unwrap_or_default()),
            seen: Default::default(),
        };
        let mut title = Title::known(row.is_video, row.entity_id, row.file_id, row.playback_id);
        title.start_ms = u64::try_from(row.start_ms).unwrap_or_default();
        title.duration_ms = row.duration_ms.and_then(|ms| u64::try_from(ms).ok());
        (title.play, title.started) = (row.play_id, row.started_at);
        title.tracks = tracks;
        title.stream_ms = row.stream_ms;
        let before = Before {
            session: row.app_session,
            title,
        };
        let (send, commands) = mpsc::channel(32);
        super::drivers().insert(device.player(row.account_id), send);
        spawn(pool, stop, row.account_id, device, commands, Some(before));
    }
    Ok(())
}

impl Driver {
    async fn run(&mut self, commands: &mut mpsc::Receiver<Command>, before: Option<Before>) -> End {
        let stop = self.stop.clone();
        let work = async {
            match before {
                Some(before) => self.take_up(before).await?,
                None => {
                    let Some(command) = commands.recv().await else {
                        return Err(End::Done);
                    };
                    self.meanwhile(commands, command, true).await?;
                }
            }
            self.steer(commands).await
        };
        tokio::select! {
            () = stop.cancelled() => End::Shutdown,
            end = work => match end {
                Ok(()) => End::Done,
                Err(end) => end,
            },
        }
    }

    /// Bring a title to the device, and keep what somebody presses until it is
    /// there. Stop counts at once. The same start again is no second one.
    async fn meanwhile(
        &mut self,
        commands: &mut mpsc::Receiver<Command>,
        command: Command,
        first: bool,
    ) -> Step {
        let mut pressed = Vec::new();
        {
            let work = async {
                match first {
                    true => self.begin(command).await,
                    false => self.obey(command).await,
                }
            };
            tokio::pin!(work);
            loop {
                tokio::select! {
                    done = &mut work => {
                        done?;
                        break;
                    }
                    command = commands.recv() => match command {
                        Some(Command::Stop {}) | None => return Err(End::Done),
                        Some(command) => pressed.push(command),
                    },
                }
            }
        }
        for command in pressed {
            if !self.has(&command).await {
                self.later.push_back(command);
            }
        }
        Ok(())
    }

    /// Whether a start asks for the title that the device has just got.
    async fn has(&self, command: &Command) -> bool {
        let Some(title) = &self.title else {
            return false;
        };
        match command {
            Command::Start { .. } => {
                let queued = profile::queued_song(&self.pool, self.account).await;
                let queued = queued.ok().flatten();
                !title.film && queued.is_some_and(|(song, _)| song == title.item)
            }
            Command::Open { item, file_id, .. } => {
                title.item == *item && file_id.is_none_or(|file| file == title.file)
            }
            _ => false,
        }
    }

    /// What the list of players says about this device.
    fn say(&self, state: State, opens: Option<(Uuid, u64)>) {
        players::device_is(self.account, self.id, &self.device, state, opens);
    }

    /// The sign-in of the device. Its token is new each time and stays in
    /// memory. A sign-in that somebody ended comes back only with a new start.
    async fn sign_in(&mut self, anew: bool) -> Step {
        self.token = account::token();
        let row = sqlx::query(
            "INSERT INTO account_sessions AS s (id,token_hash,account_id,device_name,expires_at)
             SELECT $1,$2,a.id,$4,now()+interval '30 days' FROM accounts a
             WHERE a.id=$3 AND NOT a.disabled
             ON CONFLICT (id) DO UPDATE SET token_hash=excluded.token_hash,
                 device_name=excluded.device_name,revoked_at=NULL,
                 last_seen_at=greatest(s.last_seen_at,now()),
                 created_at=CASE WHEN $5 THEN now() ELSE s.created_at END,
                 expires_at=excluded.expires_at
             WHERE $5 OR s.revoked_at IS NULL",
        )
        .bind(self.id)
        .bind(account::digest(&self.token))
        .bind(self.account)
        .bind(&self.device.name)
        .bind(anew)
        .execute(&self.pool)
        .await;
        match row {
            Ok(done) if done.rows_affected() == 1 => {}
            Ok(_) => return Err(End::Done),
            Err(error) => {
                tracing::warn!(%error, "could not sign a Chromecast in");
                return Err(End::Done);
            }
        }
        Ok(())
    }

    async fn ask(&self, method: Method, path: &str, body: Value) -> Reply {
        inside::ask(&self.pool, &self.token, method, path, Some(body)).await
    }

    async fn begin(&mut self, command: Command) -> Step {
        let film = matches!(command, Command::Open { .. });
        if !self.can_play(film) {
            return Err(End::Done);
        }
        self.air_video = self.device.air() && film;
        tracing::info!(player = %self.id, film, "a cast device was asked to play");
        self.failures = 0;
        self.broken.clear();
        self.single = self.limited().await;
        match command {
            Command::Start {
                position_ms,
                repeat,
                dj_mixing,
            } => {
                let queued = profile::queued_song(&self.pool, self.account).await;
                let Some((song, waits)) = queued.ok().flatten() else {
                    return Err(End::Done);
                };
                self.device.repeat = repeat.unwrap_or(self.device.repeat);
                self.device.dj = dj_mixing.unwrap_or(self.device.dj);
                let at = position_ms.unwrap_or(u64::try_from(waits).unwrap_or_default());
                self.say(State::Connecting, Some((song, at)));
                self.sign_in(true).await?;
                self.connect().await?;
                match self.songs_from(song, at).await {
                    Err(End::Unreachable) => {
                        self.connect().await?;
                        self.songs_from(song, at).await
                    }
                    end => end,
                }
            }
            Command::Open {
                item,
                position_ms,
                file_id,
                audio_track,
                subtitle_track,
            } => {
                self.say(State::Connecting, Some((item, position_ms.unwrap_or(0))));
                self.sign_in(true).await?;
                self.connect().await?;
                let picked = (file_id, audio_track, subtitle_track);
                match self.open_film(item, position_ms, picked).await {
                    // A Chromecast that wakes up may drop the first connection.
                    Err(End::Unreachable) if !self.air_video => {
                        self.connect().await?;
                        self.open_film(item, position_ms, picked).await
                    }
                    end => end,
                }
            }
            _ => Err(End::Done),
        }
    }

    fn can_play(&self, film: bool) -> bool {
        if film {
            self.device.video
        } else {
            !self.device.air() || air::clock().is_some()
        }
    }

    async fn switch_cast_mode(&mut self, film: bool) -> Step {
        let air_video = self.device.air() && film;
        if air_video != self.air_video {
            self.leave(End::Done).await;
            self.air_video = air_video;
            self.connect().await?;
        }
        Ok(())
    }

    /// Whether the account gets smaller copies of its songs. Those are files, so
    /// each one goes to the device as it is. AirPlay decodes locally anyway.
    async fn limited(&self) -> bool {
        if self.device.air() {
            return false;
        }
        sqlx::query_scalar("SELECT max_music_kbps IS NOT NULL FROM accounts WHERE id=$1")
            .bind(self.account)
            .fetch_one(&self.pool)
            .await
            .unwrap_or(true)
    }

    /// Whether an address that a device plays is one of this driver.
    fn ours(&self, address: &str) -> bool {
        address.contains(stream::PATH) && address.contains(&self.id.to_string())
            || self
                .title
                .as_ref()
                .is_some_and(|title| title.is_at(address))
    }

    /// Reach the device and open the page on it, again and again while it may
    /// be waking up.
    async fn connect(&mut self) -> Step {
        self.page = None;
        let since = Instant::now();
        for tries in 1.. {
            let error = match self.open_page().await {
                Ok(()) => {
                    let ms = since.elapsed().as_millis() as u64;
                    tracing::info!(player = %self.id, tries, ms, "a cast device opened its page");
                    return Ok(());
                }
                Err(error) => error,
            };
            let ms = since.elapsed().as_millis() as u64;
            tracing::info!(player = %self.id, tries, ms, %error, "could not reach a cast device");
            if self.air_video || since.elapsed() >= WAKE {
                break;
            }
            let wait = PAUSES[(tries - 1).min(PAUSES.len() - 1)];
            tokio::time::sleep(Duration::from_secs(wait)).await;
            // An app may have seen it at another address since.
            if let Some((_, device)) = players::device(self.id) {
                self.device.address = device.address;
            }
        }
        Err(End::Unreachable)
    }

    async fn open_page(&mut self) -> anyhow::Result<()> {
        let found = async {
            let mut link = if self.air_video {
                Link::air_video(&self.device)?
            } else {
                Link::to(&self.device, &self.pool).await?
            };
            let status = |body: &Value| body["type"] == "RECEIVER_STATUS";
            let ask = json!({"type": "GET_STATUS"});
            let answer = link.answer((DEVICE, RECEIVER), ask, ANSWER, status);
            let mut answer = answer.await?;
            if page_on(&answer).is_none() {
                let launch = json!({"type": "LAUNCH", "appId": APP});
                let opened = |body: &Value| status(body) && page_on(body).is_some();
                let opened = link.answer((DEVICE, RECEIVER), launch, LAUNCH, opened);
                answer = opened.await?;
            }
            let (session, transport) = page_on(&answer).unwrap_or_default();
            link.greet(&transport).await?;
            anyhow::Ok((link, session, transport, volume_in(&answer)))
        };
        let (link, session, transport, volume) = found.await?;
        self.volume = volume.unwrap_or(self.volume);
        self.page = Some(Page {
            link,
            session,
            transport,
            media: None,
            loading: false,
            level: None,
        });
        Ok(())
    }

    /// Find the page again with what played there.
    async fn rejoin(&mut self, session: &str) -> Step {
        if self.air_video {
            return Err(End::Unreachable);
        }
        let Some(at) = self
            .title
            .as_ref()
            .map(|title| (title.item, title.now_ms()))
        else {
            return Err(End::Done);
        };
        self.page = None;
        self.say(State::Connecting, Some(at));
        for wait in TRIES {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            // A speaker group moves to another of its devices, and an app may
            // have seen that.
            if let Some((_, device)) = players::device(self.id) {
                self.device.address = device.address;
            }
            if self.device.air() {
                // Nothing is left there. It begins anew where it was.
                if self.open_page().await.is_err() {
                    continue;
                }
                self.say(State::Ready, None);
                let title = self.title.as_ref();
                if self.stream.is_none() && title.is_some_and(|t| t.stream_ms.is_some()) {
                    return self.stream_again(&Value::Null).await;
                }
                return self.restart(at.1).await;
            }
            let Ok(mut link) = Link::to(&self.device, &self.pool).await else {
                continue;
            };
            let status = json!({"type": "GET_STATUS"});
            let known = |body: &Value| body["type"] == "RECEIVER_STATUS";
            let answer = link.answer((DEVICE, RECEIVER), status.clone(), ANSWER, known);
            let Ok(answer) = answer.await else {
                continue;
            };
            let Some((_, transport)) = page_on(&answer).filter(|page| page.0 == session) else {
                return Err(End::Taken);
            };
            if link.greet(&transport).await.is_err() {
                continue;
            }
            let playing = |body: &Value| body["type"] == "MEDIA_STATUS";
            let media = link.answer((&transport, MEDIA), status, ANSWER, playing);
            let Ok(media) = media.await else {
                continue;
            };
            self.volume = volume_in(&answer).unwrap_or(self.volume);
            let on = &media["status"][0];
            let address = on["media"]["contentId"].as_str().unwrap_or_default();
            // While nobody was connected it can have ended by itself.
            let ours = self.ours(address);
            if !ours
                && on["playerState"]
                    .as_str()
                    .is_some_and(|state| state != "IDLE")
            {
                return Err(End::Taken);
            }
            self.page = Some(Page {
                link,
                session: session.to_owned(),
                transport,
                media: on["mediaSessionId"].as_i64(),
                loading: false,
                level: None,
            });
            if self.stream.is_none() && self.title.as_ref().is_some_and(|t| t.stream_ms.is_some()) {
                return self.stream_again(on).await;
            }
            self.say(State::Ready, None);
            if on.is_null() && self.stream.is_some() {
                self.look().await?;
                let at = self.title.as_ref().map_or(0, Title::now_ms);
                return self.restart(at).await;
            }
            if on.is_null() || !ours {
                return self.go_on().await;
            }
            return self.status(&media).await;
        }
        Err(End::Unreachable)
    }

    /// The stream ended with the server that made it. A new one goes on where
    /// the device is, or was.
    async fn stream_again(&mut self, on: &Value) -> Step {
        let title = self.title.as_mut().ok_or(End::Done)?;
        let (song, play, started) = (title.item, title.play, title.started);
        let since = (Utc::now() - started).to_std().unwrap_or_default();
        let state = on["playerState"].as_str().unwrap_or("IDLE");
        let at = if state == "IDLE" {
            // After a longer rest nobody expects the music to begin by itself.
            let length = Duration::from_millis(title.duration_ms.unwrap_or_default());
            if since > length + Duration::from_secs(60) {
                return Err(End::Done);
            }
            let queued = profile::queued_song(&self.pool, self.account).await;
            let queued = queued.ok().flatten().filter(|queued| queued.0 == song);
            queued.map_or(0, |(_, ms)| u64::try_from(ms).unwrap_or_default())
        } else {
            let place = on["currentTime"].as_f64().unwrap_or_default() * 1000.0;
            let at = place as i64 - title.stream_ms.unwrap_or_default();
            u64::try_from(at).unwrap_or_default()
        };
        title.heard(at, false, state == "PAUSED");
        title.listened = since.min(Duration::from_millis(at));
        self.hold = title.paused;
        self.single = self.limited().await;
        if title_ended(self.title.as_ref(), at) {
            return self.go_on().await;
        }
        self.songs_from(song, at).await?;
        // It is still the same play in the history.
        if let Some(title) = self.title.as_mut().filter(|title| title.item == song) {
            (title.play, title.started) = (play, started);
        }
        self.remember().await;
        Ok(())
    }

    async fn take_up(&mut self, before: Before) -> Step {
        if self.device.air() && before.title.film {
            return Err(End::Done);
        }
        self.title = Some(before.title);
        self.sign_in(false).await?;
        self.rejoin(&before.session).await?;
        // The history says how much was heard before: at most up to here.
        if let Some(title) = &mut self.title {
            let since = (Utc::now() - title.started).to_std().unwrap_or_default();
            title.listened = since.min(Duration::from_millis(title.position_ms));
        }
        Ok(())
    }

    async fn steer(&mut self, commands: &mut mpsc::Receiver<Command>) -> Step {
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut looks = tokio::time::interval(LOOK);
        looks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut signals = players::subscribe();
        loop {
            let result = if let Some(command) = self.later.pop_front() {
                self.meanwhile(commands, command, false).await
            } else {
                let page = self.page.as_mut().ok_or(End::Unreachable)?;
                tokio::select! {
                    command = commands.recv() => match command {
                        Some(command) => self.meanwhile(commands, command, false).await,
                        None => return Err(End::Done),
                    },
                    message = page.link.next() => match message {
                        Some(message) => self.hear(message).await,
                        None => Err(End::Unreachable),
                    },
                    _ = ticks.tick() => self.tick().await,
                    _ = looks.tick() => self.look().await,
                    signal = signals.recv() => match signal {
                        Ok(Signal::Queue { account }) if account == self.account => {
                            self.check_next().await
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => self.check_next().await,
                        _ => Ok(()),
                    },
                }
            };
            match result {
                Err(End::Unreachable) => {
                    let session = self.page.take().map(|page| page.session);
                    self.rejoin(&session.ok_or(End::Unreachable)?).await?;
                }
                result => result?,
            }
        }
    }

    async fn tick(&mut self) -> Step {
        self.ticks += 1;
        if let Some(page) = &mut self.page {
            let status = json!({"type": "GET_STATUS"});
            let asked = page.link.ask(&page.transport, MEDIA, status).await;
            asked.map_err(|_| End::Unreachable)?;
        }
        // Players report every 15 seconds.
        if self.ticks.is_multiple_of(3) && !self.page.as_ref().is_some_and(|page| page.loading) {
            self.report().await?;
            self.keep_place(false).await;
        }
        Ok(())
    }

    /// Tell the page about what is loaded there.
    async fn media(&mut self, mut body: Value) -> Step {
        let page = self.page.as_mut().ok_or(End::Unreachable)?;
        let Some(media) = page.media else {
            return Ok(());
        };
        body["mediaSessionId"] = media.into();
        let asked = page.link.ask(&page.transport, MEDIA, body).await;
        asked.map(drop).map_err(|_| End::Unreachable)
    }

    async fn obey(&mut self, command: Command) -> Step {
        match command {
            Command::Play {} => self.pause(false).await,
            Command::Pause {} => self.pause(true).await,
            Command::Seek { position_ms } => {
                let start = self.title.as_ref().map_or(0, |title| title.start_ms);
                self.seek(position_ms.saturating_sub(start)).await
            }
            Command::Volume { level } => {
                if self.air_video {
                    return Ok(());
                }
                self.volume = f64::from(level);
                let page = self.page.as_mut().ok_or(End::Unreachable)?;
                let body = json!({"type": "SET_VOLUME", "volume": {"level": level}});
                let asked = page.link.ask(DEVICE, RECEIVER, body).await;
                asked.map_err(|_| End::Unreachable)?;
                self.report().await
            }
            Command::Next {} => {
                self.failures = 0;
                self.next(false).await
            }
            Command::Previous {} => self.previous().await,
            Command::Select { item } => {
                if !self.can_play(false) {
                    return Ok(());
                }
                self.switch_cast_mode(false).await?;
                self.failures = 0;
                self.songs_from(item, 0).await
            }
            Command::Start {
                position_ms,
                repeat,
                dj_mixing,
            } => {
                let queued = profile::queued_song(&self.pool, self.account).await;
                let Some((song, waits)) = queued.ok().flatten() else {
                    return Ok(());
                };
                if !self.can_play(false) {
                    return Ok(());
                }
                self.switch_cast_mode(false).await?;
                self.device.repeat = repeat.unwrap_or(self.device.repeat);
                self.device.dj = dj_mixing.unwrap_or(self.device.dj);
                self.failures = 0;
                let waits = u64::try_from(waits).unwrap_or_default();
                self.songs_from(song, position_ms.unwrap_or(waits)).await
            }
            Command::Open {
                item,
                position_ms,
                file_id,
                audio_track,
                subtitle_track,
            } => {
                if !self.can_play(true) {
                    return Ok(());
                }
                self.switch_cast_mode(true).await?;
                self.failures = 0;
                let picked = (file_id, audio_track, subtitle_track);
                self.open_film(item, position_ms, picked).await
            }
            Command::Tracks {
                audio_track,
                subtitle_track,
            } => self.switch(audio_track, subtitle_track).await,
            Command::Repeat { repeat } => {
                self.device.repeat = repeat;
                self.say(State::Ready, None);
                self.remember().await;
                self.check_next().await
            }
            Command::Mixing { dj_mixing } => {
                self.device.dj = dj_mixing;
                if let Some(stream) = &self.stream {
                    stream.mix_like_a_dj(dj_mixing);
                }
                self.say(State::Ready, None);
                self.remember().await;
                Ok(())
            }
            Command::Stop {} => Err(End::Done),
        }
    }

    async fn pause(&mut self, pause: bool) -> Step {
        if let Some(title) = &mut self.title {
            title.pause = Some(pause);
        }
        let kind = if pause { "PAUSE" } else { "PLAY" };
        self.media(json!({ "type": kind })).await
    }

    /// Other tracks of this film. The page cannot change them itself, so it
    /// loads the film again at its place.
    async fn switch(&mut self, audio: Option<i32>, subtitle: Option<i32>) -> Step {
        let Some(title) = self.title.as_ref().filter(|title| title.film) else {
            return Ok(());
        };
        // The device may not have answered yet that it stopped or went on.
        let paused = title.pause.unwrap_or(title.paused);
        let file = title.file;
        let path = format!("/v1/play/{}/tracks", title.playback);
        let body = json!({"audio_track": audio, "subtitle_track": subtitle,
            "part_position_ms": title.now_ms()});
        let mut answer = match self.ask(Method::POST, &path, body).await.json() {
            Ok(answer) => answer,
            Err((status, code)) => {
                tracing::info!(%status, code, "a Chromecast could not change the tracks");
                return Ok(());
            }
        };
        let replacement = answer["replacement"].take();
        if replacement.is_null() {
            let now = Some(tracks(file, &answer));
            if let Some(title) = &mut self.title {
                title.tracks = now;
            }
            self.device.tracks = now;
            self.say(State::Ready, None);
            self.remember().await;
            return Ok(());
        }
        self.opened_film(replacement, None, paused).await
    }

    async fn previous(&mut self) -> Step {
        let Some(title) = &self.title else {
            return Ok(());
        };
        let (film, playback, item) = (title.film, title.playback, title.item);
        if title.now_ms() > JUST_BEGUN {
            return self.seek(0).await;
        }
        if film {
            let path = format!("/v1/play/{playback}/previous");
            let answer = self.ask(Method::POST, &path, json!({})).await.json();
            return match answer {
                Ok(answer) => self.opened_film(answer, None, false).await,
                Err(_) => self.seek(0).await,
            };
        }
        let previous = match self.order(item).await {
            Some(order) => id(&order["previous_id"]),
            None => self.title.as_ref().and_then(|title| title.previous),
        };
        match previous {
            Some(song) => self.songs_from(song, 0).await,
            None => self.seek(0).await,
        }
    }

    async fn hear(&mut self, message: Message) -> Step {
        let page = self.page.as_ref().ok_or(End::Unreachable)?;
        match message.body["type"].as_str() {
            Some("RECEIVER_STATUS") => {
                if page_on(&message.body).is_none_or(|(session, _)| session != page.session) {
                    return Err(End::Taken);
                }
                if let Some(volume) = volume_in(&message.body)
                    && (volume - self.volume).abs() > 0.001
                {
                    self.volume = volume;
                    self.report().await?;
                }
                Ok(())
            }
            Some("MEDIA_STATUS") => self.status(&message.body).await,
            // The page closed its side.
            Some("CLOSE") if message.peer == page.transport => Err(End::Taken),
            _ => Ok(()),
        }
    }

    async fn status(&mut self, body: &Value) -> Step {
        let Some(on) = body["status"].as_array().and_then(|all| all.first()) else {
            return Ok(());
        };
        let page = self.page.as_mut().ok_or(End::Unreachable)?;
        let state = on["playerState"].as_str().unwrap_or_default();
        if on["mediaSessionId"].as_i64() != page.media {
            let other = on["media"]["contentId"].as_str();
            let taken = other.is_some_and(|address| !self.ours(address)) && state != "IDLE";
            return if taken { Err(End::Taken) } else { Ok(()) };
        }
        if page.loading && state == "BUFFERING" {
            return Ok(());
        }
        let opened = std::mem::take(&mut page.loading);
        let place = on["currentTime"].as_f64();
        let mut place = place.map(|s| (s.max(0.0) * 1000.0) as u64);
        if let Some(stream) = &self.stream {
            // A page that rests may name any place.
            if let Some(place) = place.filter(|_| state != "IDLE") {
                stream.heard(place, state == "PLAYING");
            }
            place = self.follow().await?;
        }
        let Some(title) = &mut self.title else {
            return Ok(());
        };
        let place = place.unwrap_or_else(|| title.now_ms());
        let before = (title.sounds, title.paused, title.now_ms());
        title.heard(place, state == "PLAYING", state == "PAUSED");
        if state == "PLAYING"
            && let Some(asked) = self.asked.take()
        {
            let ms = asked.elapsed().as_millis() as u64;
            tracing::info!(player = %self.id, ms, "a Chromecast plays");
        }
        if title.pause == Some(title.paused) {
            title.pause = None;
        }
        if state == "IDLE" {
            return match on["idleReason"].as_str() {
                // The stream broke off, which the page takes for its end.
                Some("FINISHED") if self.stream.as_ref().is_some_and(|s| !s.whole()) => {
                    self.failed_here().await
                }
                Some("FINISHED") => {
                    while !self.ahead.is_empty() {
                        self.advance(0).await?;
                    }
                    self.go_on().await
                }
                Some("ERROR") if self.air_video => Err(End::Done),
                Some("ERROR") => self.failed_here().await,
                Some("CANCELLED") => Err(End::Done),
                _ => Ok(()),
            };
        }
        let title = self.title.as_ref().ok_or(End::Done)?;
        let now = (title.sounds, title.paused);
        if opened || (before.0, before.1) != now || before.2.abs_diff(place) > 2_000 {
            self.report().await?;
            if title_rests(now) {
                self.keep_place(false).await;
            }
        }
        if opened {
            self.remember().await;
            self.say(State::Ready, None);
        }
        Ok(())
    }

    /// The title has ended.
    async fn go_on(&mut self) -> Step {
        self.failures = 0;
        self.keep_place(true).await;
        self.next(true).await
    }

    /// The device could not go on: with a new ticket it can after a long
    /// pause. Otherwise the next title is tried.
    async fn failed_here(&mut self) -> Step {
        let title = self.title.as_mut().ok_or(End::Done)?;
        let (film, item, at) = (title.film, title.item, title.now_ms() + title.start_ms);
        let first = !std::mem::replace(&mut title.again, true);
        if self.stream.is_some() {
            if first {
                return self.restart(at).await;
            }
            tracing::info!("a Chromecast does not take a stream, so it gets single songs");
            self.single = true;
            return self.songs_from(item, at).await;
        }
        if first {
            if film {
                // The same file with the same tracks.
                let own = title.tracks;
                let picked = (
                    own.map(|own| own.file_id),
                    own.and_then(|own| own.audio_track),
                    own.map(|own| own.subtitle_track.unwrap_or(-1)),
                );
                self.open_film(item, Some(at), picked).await?;
            } else {
                self.songs_from(item, at).await?;
            }
            if let Some(title) = self.title.as_mut().filter(|title| title.item == item) {
                title.again = true;
            }
            return Ok(());
        }
        self.failures += 1;
        if film || self.failures >= FAILURES {
            return Err(End::Done);
        }
        self.next(true).await
    }

    async fn next(&mut self, automatic: bool) -> Step {
        let title = self.title.as_ref().ok_or(End::Done)?;
        if title.film {
            let path = format!("/v1/play/{}/next", title.playback);
            let body = json!({ "automatic": automatic });
            return match self.ask(Method::POST, &path, body).await.json() {
                Ok(answer) => self.opened_film(answer, None, false).await,
                // Nothing follows, or the person wants to be asked first.
                Err(_) if automatic => Err(End::Done),
                Err(_) => Ok(()),
            };
        }
        let known = title.next;
        // The queue may have changed since this song began.
        let next = match self.next_of(title.item).await {
            Some(next) => next,
            None => known,
        };
        match next {
            Some(song) => self.songs_from(song, 0).await,
            None if automatic => Err(End::Done),
            None => Ok(()),
        }
    }

    /// The place of a song in the queue as it is now.
    async fn order(&self, song: Uuid) -> Option<Value> {
        let body = json!({"item": song, "intent": "start", "context": "queue",
            "repeat": self.device.repeat});
        let path = "/v1/play/audio/order";
        self.ask(Method::POST, path, body).await.json().ok()
    }

    /// The song that follows this one now, without those that did not open. The
    /// outer None: the queue does not say.
    async fn next_of(&self, song: Uuid) -> Option<Option<Uuid>> {
        let mut song = song;
        for _ in 0..=self.broken.len() {
            let next = id(&self.order(song).await?["next_id"]);
            match next.filter(|next| self.broken.contains(next)) {
                Some(broken) => song = broken,
                None => return Some(next),
            }
        }
        Some(None)
    }

    /// Go to a place in what plays.
    async fn seek(&mut self, to: u64) -> Step {
        if self.stream.is_some() {
            return self.restart(to).await;
        }
        let to = to as f64 / 1000.0;
        self.media(json!({"type": "SEEK", "currentTime": to})).await
    }

    /// A new stream from this place of the present song on: what the device has
    /// of the old one does not count any more.
    async fn restart(&mut self, at: u64) -> Step {
        let title = self.title.as_ref().ok_or(End::Done)?;
        // The device may not have answered yet that it stopped or went on.
        let (item, paused) = (title.item, title.pause.unwrap_or(title.paused));
        let at = title.duration_ms.map_or(at, |end| at.min(end));
        if title.song.is_none() || title_ended(Some(title), at) {
            self.hold = paused;
            return self.songs_from(item, at).await;
        }
        self.forget_ahead().await;
        let title = self.title.as_mut().ok_or(End::Done)?;
        title.heard(at, false, paused);
        let song = title.song.clone();
        let new = match song {
            Some(song) => new_stream(&self.pool, &song, at, self.device.dj).await,
            None => return Ok(()),
        };
        let (stream, key) = match new {
            Ok(new) => new,
            Err(error) => {
                tracing::info!(%error, "a song for a Chromecast could not be read again");
                return self.next(true).await;
            }
        };
        (title.key, title.stream_ms) = (key, Some(-i64::try_from(at).unwrap_or_default()));
        let shown = title.shown.clone();
        // The old one ends when the page has the new one.
        let old = self.stream.replace(stream);
        let put = self.put(&shown, None).await;
        drop(old);
        match put {
            Ok(()) => Ok(()),
            Err(Failed::End(end)) => Err(end),
            Err(Failed::Title(why)) => {
                tracing::info!(why, "a Chromecast did not take a stream");
                self.single = true;
                self.hold = paused;
                self.songs_from(item, at).await
            }
        }
    }

    /// Songs that were only prepared.
    async fn forget_ahead(&mut self) {
        if let Some(coming) = self.coming.take() {
            coming.task.abort();
            // The preload may have finished between the last look and the abort.
            if let Ok(Ok(title)) = coming.task.await {
                self.end_playback(title.playback).await;
            }
        }
        for title in std::mem::take(&mut self.ahead) {
            self.end_playback(title.playback).await;
        }
    }

    async fn end_playback(&self, playback: Uuid) {
        let path = format!("/v1/playback/{playback}");
        self.ask(Method::DELETE, &path, json!({})).await;
    }

    /// Look which song of the stream the device plays, and what follows.
    async fn look(&mut self) -> Step {
        if self.stream.is_none() {
            return Ok(());
        }
        self.follow().await?;
        self.learn().await;
        self.prepare_next().await
    }

    /// Go on to the song that the device plays now. Its place in that.
    async fn follow(&mut self) -> Step<Option<u64>> {
        let Some((key, ms, begins)) = self.stream.as_ref().and_then(Stream::now) else {
            return Ok(None);
        };
        while self.ahead.iter().any(|title| title.key == key) {
            self.advance(ms).await?;
        }
        let title = self.title.as_mut().filter(|title| title.key == key);
        Ok(title.map(|title| {
            title.stream_ms = Some(begins);
            ms
        }))
    }

    /// The next song of the stream is the present one now.
    async fn advance(&mut self, at: u64) -> Step {
        let Some(mut title) = self.ahead.pop_front() else {
            return Ok(());
        };
        self.failures = 0;
        self.keep_place(true).await;
        let before = self
            .title
            .as_ref()
            .map(|title| (title.sounds, title.paused, title.pause));
        self.close_playback().await;
        let (sounds, paused, pause) = before.unwrap_or_default();
        title.pause = pause;
        title.started = Utc::now();
        title.heard(at, sounds, paused);
        let now = self.stream.as_ref().and_then(Stream::now);
        title.stream_ms = now.filter(|now| now.0 == title.key).map(|now| now.2);
        let (item, near_end) = (title.item, title.near_end);
        self.title = Some(title);
        self.select(item).await;
        self.report().await?;
        self.remember().await;
        if near_end {
            self.extend(item).await;
        }
        Ok(())
    }

    /// Bring the next song into the stream, once the mix has come to the last
    /// one there.
    async fn prepare_next(&mut self) -> Step {
        if let Some(coming) = self.coming.take_if(|coming| coming.task.is_finished()) {
            match coming.task.await {
                Ok(Ok(title)) => {
                    self.ahead.push_back(title);
                    self.learned = false;
                }
                Ok(Err(Failed::End(end))) => return Err(end),
                failed => {
                    if let Ok(Err(Failed::Title(why))) = failed {
                        tracing::info!(song = %coming.song, why, "a Chromecast skips a song");
                    }
                    self.failures += 1;
                    self.broken.insert(coming.song);
                }
            }
        }
        let (Some(stream), None) = (&self.stream, &self.coming) else {
            return Ok(());
        };
        let Some(last) = self.ahead.back().or(self.title.as_ref()) else {
            return Ok(());
        };
        if !stream.wants_more(last.key) {
            return Ok(());
        }
        let next = match self.next_of(last.item).await {
            Some(next) => next,
            None => last.next,
        };
        let next = next.filter(|_| self.failures < FAILURES);
        let Some(song) = next else {
            stream.settle(Some(last.key));
            return Ok(());
        };
        let (pool, queue) = (self.pool.clone(), stream.queue());
        let ask = Wish {
            pool: self.pool.clone(),
            token: self.token.clone(),
            account: self.account,
            repeat: self.device.repeat,
            ahead: true,
        };
        let task = tokio::spawn(async move {
            let (mut title, _) = ask.song(song).await?;
            let own = title.song.as_ref();
            // Something else than a song gets an address of its own.
            let own = own.ok_or_else(|| Failed::Title("no song".into()))?;
            let key = queue.load(&pool, own).await;
            title.key = key.map_err(|error| Failed::Title(error.to_string()))?;
            Ok(title)
        });
        let task = AbortOnDropHandle::new(task);
        self.coming = Some(Coming { song, task });
        Ok(())
    }

    /// The ends of a new song are measured when it is asked for. Read them again
    /// shortly before they count.
    async fn learn(&mut self) {
        let Some(stream) = &self.stream else {
            return;
        };
        if self.learned || self.ahead.is_empty() || !stream.near_change() {
            return;
        }
        self.learned = true;
        for title in self.title.iter().chain(&self.ahead) {
            let missing = title
                .song
                .as_ref()
                .is_some_and(|song| song.meta.ramp.is_none() || song.meta.beats.is_none());
            if missing
                && let Ok(mut known) = ends::known(&self.pool, &[title.file]).await
                && let Some(ends) = known.remove(&title.file)
            {
                stream.learn(title.key, &ends);
            }
        }
    }

    /// The queue or the repeat changed. The stream follows, also when the device
    /// has already got a song that no longer comes next.
    async fn check_next(&mut self) -> Step {
        if self.stream.is_none() {
            return Ok(());
        }
        let songs: Vec<_> = self.title.iter().chain(&self.ahead).collect();
        let songs: Vec<_> = songs.iter().map(|song| (song.item, song.key)).collect();
        for pair in songs.windows(2) {
            let ((song, _), (waits, key)) = (pair[0], pair[1]);
            if self
                .next_of(song)
                .await
                .is_none_or(|next| next == Some(waits))
            {
                continue;
            }
            let sounds = self.stream.as_ref().is_some_and(|stream| {
                stream.has(key) || {
                    stream.drop_next();
                    stream.has(key)
                }
            });
            if sounds {
                let at = self.title.as_ref().map_or(0, Title::now_ms);
                return self.restart(at).await;
            }
            if let Some(title) = self.ahead.pop_back() {
                self.end_playback(title.playback).await;
            }
            break;
        }
        if let Some(coming) = &self.coming
            && let Some(last) = self.ahead.back().or(self.title.as_ref())
            && let Some(next) = self.next_of(last.item).await
            && next != Some(coming.song)
        {
            // The mixer can already be sending this song before prepare_next
            // collects the task. Clearing the waiting deck then leaves a song
            // playing whose key the driver no longer knows.
            let at = self.title.as_ref().map_or(0, Title::now_ms);
            return self.restart(at).await;
        }
        if let Some(stream) = &self.stream {
            stream.settle(None);
        }
        self.prepare_next().await
    }

    /// Play this song of the queue, or the first one after it that plays.
    async fn songs_from(&mut self, song: Uuid, at: u64) -> Step {
        let (mut song, mut at) = (song, at);
        loop {
            match self.open_song(song, at).await {
                Ok(()) => return Ok(()),
                Err(Failed::End(end)) => return Err(end),
                Err(Failed::Title(why)) => {
                    tracing::info!(%song, why, "a Chromecast could not play a song");
                    self.failures += 1;
                    let next = self.order(song).await;
                    let next = next.and_then(|order| id(&order["next_id"]));
                    // Repeating a song that does not play leads nowhere.
                    let next = next.filter(|next| *next != song);
                    match next.filter(|_| self.failures < FAILURES) {
                        Some(next) => (song, at) = (next, 0),
                        None => return Err(End::Done),
                    }
                }
            }
        }
    }

    async fn open_song(&mut self, song: Uuid, at: u64) -> Result<(), Failed> {
        let paused = std::mem::take(&mut self.hold);
        let ask = Wish {
            pool: self.pool.clone(),
            token: self.token.clone(),
            account: self.account,
            repeat: self.device.repeat,
            ahead: false,
        };
        if !self.single {
            let (mut title, answer) = ask.song(song).await?;
            let Some(own) = title.song.clone() else {
                self.end_playback(title.playback).await;
                return self.open_alone(&ask, song, at, paused).await;
            };
            title.position_ms = title.duration_ms.map_or(at, |end| at.min(end));
            title.paused = paused;
            let at = title.position_ms;
            let new = new_stream(&self.pool, &own, at, self.device.dj).await;
            let (stream, key) = match new {
                Ok(new) => new,
                Err(error) => {
                    self.end_playback(title.playback).await;
                    return Err(Failed::Title(error.to_string()));
                }
            };
            (title.key, title.stream_ms) = (key, Some(-i64::try_from(at).unwrap_or_default()));
            let near_end = title.near_end;
            self.select(song).await;
            match self.load(title, &answer, Some(stream)).await {
                Ok(()) => {
                    if near_end {
                        self.extend(song).await;
                    }
                    return Ok(());
                }
                Err(Failed::End(end)) => return Err(end.into()),
                Err(Failed::Title(why)) => {
                    tracing::info!(why, "a Chromecast did not take a stream");
                    self.single = true;
                }
            }
        }
        self.open_alone(&ask, song, at, paused).await
    }

    /// Give the page the address of this one song.
    async fn open_alone(
        &mut self,
        ask: &Wish,
        song: Uuid,
        at: u64,
        paused: bool,
    ) -> Result<(), Failed> {
        let answer = ask.answer(song, song_profile()).await?;
        let mut title = Title::song(&answer).ok_or_else(|| Failed::Title("answer".into()))?;
        title.position_ms = title.duration_ms.map_or(at, |end| at.min(end));
        title.paused = paused;
        if let Some(leveling) = wishes(&self.pool, self.account).await.0 {
            title.level = level(&answer["loudness"], &leveling);
        }
        let near_end = title.near_end;
        self.select(song).await;
        self.load(title, &answer, None).await?;
        if near_end {
            self.extend(song).await;
        }
        Ok(())
    }

    /// The queue shows this song as its current one everywhere.
    async fn select(&self, song: Uuid) {
        let select = json!({"op_id": Uuid::now_v7(), "op": "select", "item": song});
        self.queue(select).await;
    }

    /// A long list comes in pages, and a radio adds songs. In every other queue
    /// there is nothing to add.
    async fn extend(&self, song: Uuid) {
        let Some(order) = self.order(song).await else {
            return;
        };
        for more in ["continue_queue", "extend_music"] {
            let mut change = json!({"op_id": Uuid::now_v7(), "op": more,
                "expected_revision": order["context"]["revision"], "expected_current": song});
            if more == "extend_music" {
                change["source"] = "continue".into();
            }
            if self.queue(change).await {
                break;
            }
        }
    }

    /// Change the queue of the account. Whether that did something.
    async fn queue(&self, change: Value) -> bool {
        let path = "/v1/profile/queue/ops";
        match self.ask(Method::POST, path, change).await.json() {
            Ok(_) => true,
            Err((StatusCode::CONFLICT, _)) => false,
            Err((status, code)) => {
                tracing::warn!(%status, code, "a Chromecast could not change the queue");
                false
            }
        }
    }

    async fn open_film(
        &mut self,
        item: Uuid,
        at: Option<u64>,
        (file, audio, subtitle): (Option<Uuid>, Option<i32>, Option<i32>),
    ) -> Step {
        let intent = if at.is_some() { "start" } else { "resume" };
        let mut profile = film_profile(&self.device.model);
        if self.air_video {
            profile = film_profile("");
            profile["audio_codecs"] = json!(["aac"]);
        }
        let body = json!({"item": item, "intent": intent, "file_id": file,
            "audio_track": audio, "subtitle_track": subtitle, "profile": profile});
        match self.ask(Method::POST, "/v1/play", body).await.json() {
            Ok(answer) => self.opened_film(answer, at, false).await,
            Err((status, code)) => {
                tracing::info!(%status, code, "a Chromecast could not play a film");
                Err(End::Done)
            }
        }
    }

    async fn opened_film(&mut self, answer: Value, at: Option<u64>, paused: bool) -> Step {
        let mut title = Title::film(&answer).ok_or(End::Done)?;
        title.paused = paused;
        if let Some(at) = at {
            title.position_ms = at.saturating_sub(title.start_ms);
        }
        match self.load(title, &answer, None).await {
            Ok(()) => Ok(()),
            Err(Failed::End(end)) => Err(end),
            Err(Failed::Title(why)) => {
                tracing::info!(why, "a Chromecast could not play a film");
                Err(End::Done)
            }
        }
    }

    /// Give the page a title, in place of the one before. With a stream the page
    /// reads that.
    async fn load(
        &mut self,
        title: Title,
        answer: &Value,
        stream: Option<Stream>,
    ) -> Result<(), Failed> {
        self.keep_place(false).await;
        self.forget_ahead().await;
        self.close_playback().await;
        let place = title.position_ms + title.start_ms;
        self.device.tracks = title.tracks;
        self.say(State::Connecting, Some((title.item, place)));
        let picture = self.picture(&answer["item"]).await;
        // The old one ends when the page has the new one.
        let old = std::mem::replace(&mut self.stream, stream);
        self.title = Some(title);
        let done = self.put(answer, picture).await;
        drop(old);
        done
    }

    /// Load the present title on the page and wait until it has it.
    async fn put(&mut self, answer: &Value, picture: Option<String>) -> Result<(), Failed> {
        let local_air = self.device.air() && !self.air_video;
        let base = if local_air {
            String::new()
        } else {
            fetch_address(&self.pool)
                .await
                .ok()
                .flatten()
                .ok_or_else(|| Failed::Title("no server address".into()))?
        };
        let title = self.title.as_mut().ok_or(End::Done)?;
        let (level, paused) = (title.level, title.paused);
        let mut body = if let Some(stream) = &self.stream {
            let address = format!("{base}{}?player={}", stream.path(), self.id);
            if title.shown.is_null() {
                title.shown = json!({"item": answer["item"], "picture": picture});
            }
            let picture = title.shown["picture"].as_str();
            let picture = (!local_air)
                .then_some(picture)
                .flatten()
                .map(|path| format!("{base}{path}"));
            load_stream(title, answer, &address, picture)
        } else {
            load(
                title,
                answer,
                &base,
                (!local_air).then_some(picture).flatten(),
            )
        };
        if self.air_video {
            let part = answer["part_index"].as_u64().unwrap_or_default() as usize;
            let duration = answer["parts"][part]["duration_ms"]
                .as_u64()
                .or_else(|| {
                    title
                        .duration_ms
                        .map(|ms| ms.saturating_sub(title.start_ms))
                })
                .map(|ms| ms as f64 / 1000.0);
            body["media"]["duration"] = json!(duration);
        }
        if local_air && self.stream.is_none() {
            body["media"]["fileId"] = title.file.to_string().into();
        }
        let address = body["media"]["contentId"].clone();
        let since = Instant::now();
        self.asked = (!paused).then_some(since);
        let page = self.page.as_mut().ok_or(End::Unreachable)?;
        page.media = None;
        let loaded = |body: &Value| {
            let on = &body["status"][0];
            body["type"] == "MEDIA_STATUS" && on["media"]["contentId"] == address
        };
        let to = (page.transport.as_str(), MEDIA);
        let status = match page.link.answer(to, body, LOAD, loaded).await {
            Ok(status) => status,
            Err(error) if error.to_string() == "not connected" => {
                return Err(End::Unreachable.into());
            }
            Err(error) => return Err(Failed::Title(error.to_string())),
        };
        page.media = status["status"][0]["mediaSessionId"].as_i64();
        let ms = since.elapsed().as_millis() as u64;
        tracing::info!(player = %self.id, ms, "a Chromecast loaded a title");
        if self.air_video {
            page.loading = true;
            return Ok(());
        }
        // A page may begin each title at full volume, so a quiet one is told
        // each time.
        if level < 1.0 || page.level != Some(1.0) {
            page.level = Some(level);
            let quiet = json!({"type": "SET_VOLUME", "volume": {"level": level}});
            self.media(quiet).await?;
        }
        self.remember().await;
        if let Some(title) = &mut self.title {
            title.heard(title.position_ms, !paused, paused);
        }
        // Whatever it says about the state is read as any other word of it.
        if let Some(page) = &mut self.page {
            page.link.put_back(status);
        }
        // Ready only with the true state: until here the list says paused.
        self.report().await?;
        self.say(State::Ready, None);
        Ok(())
    }

    /// Keep what plays, to find it again after a restart.
    async fn remember(&self) {
        let (Some(page), Some(title)) = (&self.page, &self.title) else {
            return;
        };
        let ms = |value: u64| i64::try_from(value).unwrap_or_default();
        let kept = sqlx::query(
            "INSERT INTO cast_playbacks(session_id,device_key,model,address,port,shows_video,
                 server_url,app_session,entity_id,file_id,playback_id,is_video,start_ms,
                 duration_ms,play_id,started_at,repeats,audio_track,subtitle_track,stream_ms,
                 dj_mixing)
             VALUES($1,$2,$3,$4::inet,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,
                 $20,$21)
             ON CONFLICT (session_id) DO UPDATE SET (device_key,model,address,port,shows_video,
                 server_url,app_session,entity_id,file_id,playback_id,is_video,start_ms,
                 duration_ms,play_id,started_at,repeats,audio_track,subtitle_track,stream_ms,
                 dj_mixing)=(excluded.device_key,excluded.model,
                 excluded.address,excluded.port,excluded.shows_video,excluded.server_url,
                 excluded.app_session,excluded.entity_id,excluded.file_id,excluded.playback_id,
                 excluded.is_video,excluded.start_ms,excluded.duration_ms,excluded.play_id,
                 excluded.started_at,excluded.repeats,excluded.audio_track,
                 excluded.subtitle_track,excluded.stream_ms,excluded.dj_mixing)",
        )
        .bind(self.id)
        .bind(&self.device.key)
        .bind(&self.device.model)
        .bind(self.device.address.ip().to_string())
        .bind(i32::from(self.device.address.port()))
        .bind(self.device.video)
        .bind("")
        .bind(&page.session)
        .bind(title.item)
        .bind(title.file)
        .bind(title.playback)
        .bind(title.film)
        .bind(ms(title.start_ms))
        .bind(title.duration_ms.map(ms))
        .bind(title.play)
        .bind(title.started)
        .bind(self.device.repeat.name())
        .bind(title.tracks.and_then(|tracks| tracks.audio_track))
        .bind(title.tracks.and_then(|tracks| tracks.subtitle_track))
        .bind(title.stream_ms)
        .bind(self.device.dj)
        .execute(&self.pool)
        .await;
        if let Err(error) = kept {
            tracing::warn!(%error, "could not keep what a Chromecast plays");
        }
    }

    /// The cover or poster, at an address for this device.
    async fn picture(&self, item: &Value) -> Option<String> {
        let path = cover(&self.pool, &self.token, item).await?;
        let read = inside::ask(&self.pool, &self.token, Method::GET, &path, None);
        let reply = read.await;
        (reply.status.is_success() && reply.kind.starts_with("image/"))
            .then(|| show(self.id, &reply.kind, reply.bytes))?
    }

    /// Tell a speaker with a screen which song sounds, and where it stands. The
    /// song changes inside a stream, of which the speaker knows nothing.
    async fn show_song(&mut self) {
        let (true, Some(page), Some(title)) = (self.device.air(), &self.page, &self.title) else {
            return;
        };
        if title.about.is_null() || !title.sounds {
            return;
        }
        let (to, about) = (&page.transport, &title.about);
        let song = json!({"type": "SONG", "title": about["title"], "artist": about["creator"],
            "album": about["parent_title"], "position_ms": title.now_ms(),
            "duration_ms": title.duration_ms});
        page.link.says(to, air::SCREEN, song).await;
        let shows = self.screen.as_ref();
        if shows.is_some_and(|(of, on, _)| *of == title.play && *on == page.session) {
            return;
        }
        let (pool, token, player) = (self.pool.clone(), self.token.clone(), self.id);
        let about = about.clone();
        let ready = json!({"type": "PICTURE", "player": player});
        let ready = page.link.says(to, air::SCREEN, ready);
        let work = tokio::spawn(async move {
            let small = async {
                let path = cover(&pool, &token, &about).await?;
                let reply = inside::ask(&pool, &token, Method::GET, &path, None).await;
                let made = tokio::task::spawn_blocking(move || air::cover(&reply.bytes));
                made.await.ok()?
            };
            // The cover of the song before must not stay.
            let (kind, bytes) = match small.await {
                Some(small) => (air::JPEG, small),
                None => (air::NOTHING, Vec::new()),
            };
            if show(player, kind, bytes.into()).is_some() {
                ready.await;
            }
        });
        let work = AbortOnDropHandle::new(work);
        self.screen = Some((title.play, page.session.clone(), work));
    }

    /// Report as every player does.
    async fn report(&mut self) -> Step {
        self.show_song().await;
        let Some(title) = &self.title else {
            return Ok(());
        };
        let end = title.duration_ms;
        let place = title.now_ms() + title.start_ms;
        let body = json!({"item": title.item, "duration_ms": end,
            "position_ms": end.map_or(place, |end| place.min(end)),
            "paused": title.paused, "volume": self.volume.clamp(0.0, 1.0)});
        let reply = self.ask(Method::PUT, "/v1/players/current", body).await;
        // Somebody ended the sign-in of the device.
        if reply.status == StatusCode::UNAUTHORIZED {
            return Err(End::Done);
        }
        // The server reads the songs of a stream itself. Without this sign their
        // playbacks would look unused, and nobody could end them.
        if self.stream.is_some() {
            for (at, song) in self.title.iter().chain(&self.ahead).enumerate() {
                let read = playback::still_read(&self.pool, song.playback, &song.ticket);
                if at == 0 && matches!(read.await, Ok(false)) {
                    return Err(End::Done);
                }
            }
        }
        Ok(())
    }

    /// Save the place of a film, or the play of a song.
    async fn keep_place(&self, ended: bool) {
        let Some(title) = &self.title else {
            return;
        };
        let now = Utc::now();
        let place = match title.duration_ms.filter(|_| ended) {
            Some(end) => end.saturating_sub(title.start_ms),
            None => title.now_ms(),
        };
        let reply = if title.film {
            let path = format!("/v1/items/{}/progress", title.item);
            let body = json!({"position": place, "unit": "ms", "finished": ended,
                "observed_at": now, "file_id": title.file, "playback_id": title.playback});
            self.ask(Method::PUT, &path, body).await
        } else {
            let heard = if title.sounds {
                title.listened + title.at.elapsed()
            } else {
                title.listened
            };
            let listen = json!({"id": title.play, "item_id": title.item, "file_id": title.file,
                "started_at": title.started, "observed_at": now, "position_ms": place,
                "listened_ms": heard.as_millis() as u64, "finished": ended});
            let body = json!({ "listens": [listen] });
            self.ask(Method::PUT, "/v1/listens", body).await
        };
        if !reply.status.is_success() {
            tracing::debug!(status = %reply.status, "a Chromecast could not save its place");
        }
    }

    async fn close_playback(&mut self) {
        if let Some(title) = self.title.take() {
            self.end_playback(title.playback).await;
        }
    }

    async fn leave(&mut self, end: End) {
        self.keep_place(false).await;
        self.forget_ahead().await;
        self.close_playback().await;
        if end == End::Done
            && let Some(page) = &mut self.page
        {
            let body = json!({"type": "STOP", "sessionId": page.session});
            let closed = |body: &Value| body["type"] == "RECEIVER_STATUS";
            let to = (DEVICE, RECEIVER);
            let _ = page.link.answer(to, body, ANSWER, closed).await;
        }
        (self.page, self.stream) = (None, None);
        pictures().remove(&self.id);
        let gone = sqlx::query("DELETE FROM cast_playbacks WHERE session_id=$1");
        if let Err(error) = gone.bind(self.id).execute(&self.pool).await {
            tracing::warn!(%error, "could not forget what a Chromecast played");
        }
        let idle = json!({"volume": self.volume.clamp(0.0, 1.0)});
        self.ask(Method::PUT, "/v1/players/current", idle).await;
        (self.device.repeat, self.device.tracks) = (Repeat::Off, None);
        self.device.dj = false;
        players::device_rests(self.account, self.id);
        self.say(
            match end {
                End::Unreachable => State::Unreachable,
                _ => State::Ready,
            },
            None,
        );
    }
}

/// Who asks for a song, and how.
struct Wish {
    pool: PgPool,
    token: String,
    account: Uuid,
    repeat: Repeat,
    /// Another one still plays.
    ahead: bool,
}

impl Wish {
    async fn answer(&self, song: Uuid, profile: Value) -> Result<Value, Failed> {
        let body = json!({"item": song, "intent": "start", "context": "queue",
            "repeat": self.repeat, "preload": self.ahead, "profile": profile});
        let path = "/v1/play/audio";
        let answer = inside::ask(&self.pool, &self.token, Method::POST, path, Some(body));
        answer.await.json().map_err(refusal)
    }

    /// A song for a stream, with all that the mixer needs of it.
    async fn song(&self, song: Uuid) -> Result<(Title, Value), Failed> {
        let answer = self.answer(song, stream_profile()).await?;
        let mut title = Title::song(&answer).ok_or_else(|| Failed::Title("answer".into()))?;
        if !answer["chapter"].is_null() {
            return Ok((title, answer));
        }
        let (leveling, crossfade) = wishes(&self.pool, self.account).await;
        let failed = |error: sqlx::Error| Failed::Title(error.to_string());
        let file = files::known(&self.pool, title.file).await.map_err(failed)?;
        let known = ends::known(&self.pool, &[title.file]).await;
        let known = known.map_err(failed)?.remove(&title.file);
        let known = known.unwrap_or_default();
        let time = |ms: &Value| ms.as_u64().and_then(|ms| u32::try_from(ms).ok());
        let source = &answer["quality"]["source"];
        let gain = leveling.and_then(|leveling| gain(&answer["loudness"], &leveling));
        title.song = Some(Song {
            file,
            sample_rate: time(&source["sample_rate"]).unwrap_or_default(),
            mono: source["channels"] == 1,
            crossfade,
            meta: heya_audio::types::TrackMeta {
                duration_ms: title.duration_ms.unwrap_or_default(),
                album: answer["item"]["parent_id"]
                    .as_str()
                    .unwrap_or_default()
                    .into(),
                album_playback: answer["item"]["album_playback"] == true,
                gain_db: gain.map(|db| db as f32),
                ramp: known.ramp(),
                beats: known.mixing_beats(),
                audible_start_ms: time(&answer["audible"]["start_ms"]),
                audible_end_ms: time(&answer["audible"]["end_ms"]),
                ..Default::default()
            },
        });
        Ok((title, answer))
    }
}

/// How the account wants its songs leveled, if at all, and the seconds that they
/// overlap. 0 is MixRamp.
async fn wishes(pool: &PgPool, account: Uuid) -> (Option<Leveling>, f64) {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT key,value FROM config WHERE account_id=$1
         AND key IN ('normalize','loudness_mode','loudness_target','crossfade')",
    )
    .bind(account)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let of = |key: &str| {
        let row = rows.iter().find(|row| row.0 == key);
        row.map(|row| row.1.as_str())
    };
    let number = |key: &str| of(key).and_then(|value| value.parse().ok());
    let leveling = (of("normalize") != Some("false")).then(|| Leveling {
        mode: of("loudness_mode").unwrap_or("auto").into(),
        target: number("loudness_target").unwrap_or(-18.0),
    });
    (leveling, number("crossfade").unwrap_or_default())
}

async fn new_stream(
    pool: &PgPool,
    song: &Song,
    at: u64,
    dj: bool,
) -> anyhow::Result<(Stream, u64)> {
    let stream = Stream::start(song.sample_rate, dj)?;
    let key = stream.play(pool, song, at).await?;
    Ok((stream, key))
}

/// Where the server has the cover or poster of an item. A song without one has
/// that of its album.
async fn cover(pool: &PgPool, token: &str, item: &Value) -> Option<String> {
    let own = |item: &Value| {
        let slots = ["cover", "poster", "still", "backdrop"];
        let path = slots.iter().find_map(|slot| item["artwork"][slot].as_str());
        path.map(str::to_owned)
    };
    if let Some(path) = own(item) {
        return Some(path);
    }
    let album = item["parent_id"].as_str()?;
    let path = format!("/v1/items/{album}");
    let album = inside::ask(pool, token, Method::GET, &path, None).await;
    own(&album.json().ok()?["item"])
}

/// Whether nothing of a song is left from this place on.
fn title_ended(title: Option<&Title>, at: u64) -> bool {
    let end = title.and_then(|title| title.duration_ms);
    end.is_some_and(|end| end > 0 && at + 500 >= end)
}

fn id(value: &Value) -> Option<Uuid> {
    value.as_str()?.parse().ok()
}

fn refusal((status, code): (StatusCode, String)) -> Failed {
    if status == StatusCode::UNAUTHORIZED {
        return Failed::End(End::Done);
    }
    Failed::Title(format!("{status} {code}"))
}

fn title_rests((sounds, paused): (bool, bool)) -> bool {
    !sounds && paused
}

/// The page of Google that is open on the device: its ID and its address.
fn page_on(status: &Value) -> Option<(String, String)> {
    let apps = status["status"]["applications"].as_array()?;
    let app = apps.iter().find(|app| app["appId"] == APP)?;
    Some((
        app["sessionId"].as_str()?.to_owned(),
        app["transportId"].as_str()?.to_owned(),
    ))
}

fn volume_in(status: &Value) -> Option<f64> {
    status["status"]["volume"]["level"].as_f64()
}
