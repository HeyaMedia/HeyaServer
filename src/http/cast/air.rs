//! A speaker that takes `AirPlay` 2, for the driver a device as any other: it
//! loads an address and says where it is. The sound is made and timed here.
use std::{
    collections::VecDeque,
    io::Cursor,
    net::SocketAddr,
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use axum::body::Bytes;
use futures_util::StreamExt;
use heya_airplay::{Clock, Closed, FRAMES, RATE, Remote, Sender, Song, Speaker};
use image::{codecs::jpeg::JpegEncoder, imageops::FilterType};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdout, Command},
    sync::mpsc,
    time::{MissedTickBehavior, interval, timeout},
};
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

use super::{
    link::{CONNECTION, DEVICE, MEDIA, Message, RECEIVER},
    stream,
};
use crate::{
    http::files,
    library::{probe, volume::MediaInput},
    outbound,
};

/// The keys of such speakers begin with this. No Chromecast has a colon there.
pub(super) const KEY: &str = "airplay:";
const PEER: &str = "speaker";
/// What a speaker with a screen shows. Only between the driver and this file.
pub(super) const SCREEN: &str = "heya:screen";
pub(super) const JPEG: &str = "image/jpeg";
/// Takes the picture away.
pub(super) const NOTHING: &str = "image/none";
/// Pixels of a cover on such a screen.
const COVER: u32 = 600;
/// Bytes of one packet: left and right, 16 bits each.
const PACKET: usize = FRAMES * 4;
/// Packets that were sent and may not have been heard, about three seconds.
const UNHEARD: usize = 400;
/// The first sound of a title, after a cold disk.
const FIRST: Duration = Duration::from_secs(20);
/// What comes later than this would not be heard any more.
const LATE: Duration = Duration::from_millis(1200);
/// A speaker needs a moment to agree with the clock.
const SETTLE: Duration = Duration::from_millis(2500);
/// Of a speaker that does not say how loud it is.
const QUIET: f32 = 0.3;

/// Where the program `heya-clock` answers. Without it there is no `AirPlay`.
pub(super) fn clock() -> Option<String> {
    let at = std::env::var("HEYA_CLOCK").unwrap_or_default();
    let at = at.trim();
    (!at.is_empty()).then(|| at.to_owned())
}

/// The two ends of a line to the speaker at this address.
pub(super) fn open(
    at: SocketAddr,
    pool: PgPool,
) -> Result<(mpsc::Sender<Message>, mpsc::Receiver<Message>)> {
    ensure!(super::at_home(at.ip()), "not at home");
    ensure!(!outbound::blocked(&at.ip().to_string()), "offline");
    let (out, asked) = mpsc::channel(32);
    let (into, arrived) = mpsc::channel(256);
    let line = Line {
        at,
        pool,
        into,
        session: None,
        media: None,
        count: 0,
    };
    tokio::spawn(async move {
        if let Err(error) = line.hold(asked).await {
            tracing::debug!(%error, "the connection to an AirPlay speaker ended");
        }
    });
    Ok((out, arrived))
}

/// A cover as every speaker with a screen reads it.
pub(super) fn cover(data: &[u8]) -> Option<Vec<u8>> {
    let mut reader = image::ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(128 << 20);
    reader.limits(limits);
    let picture = reader.decode().ok()?;
    let picture = if picture.width().max(picture.height()) > COVER {
        picture.resize(COVER, COVER, FilterType::Triangle)
    } else {
        picture
    };
    let mut out = Vec::new();
    let encoder = JpegEncoder::new_with_quality(&mut out, 85);
    picture.to_rgb8().write_with_encoder(encoder).ok()?;
    Some(out)
}

/// The next thing for the screen.
enum Show {
    Song(Song),
    /// The place of the next frame, at that moment, and the length.
    Place(Duration, Instant, Duration),
    Picture(String, Bytes),
}

/// Speakers answer each of these, and the sound must not wait for that.
async fn screen(remote: Remote, mut asked: mpsc::UnboundedReceiver<Show>) {
    while let Some(show) = asked.recv().await {
        let done = match show {
            Show::Song(song) => remote.song(&song).await,
            Show::Place(at, since, length) => remote.progress(at + since.elapsed(), length).await,
            Show::Picture(kind, bytes) => remote.picture(&kind, &bytes).await,
        };
        if let Err(error) = done {
            tracing::debug!(%error, "an AirPlay speaker did not take what its screen shows");
        }
    }
}

struct Session {
    id: String,
    screen: mpsc::UnboundedSender<Show>,
    song: Song,
    sender: Sender,
    remote: Remote,
    keeper: AbortOnDropHandle<anyhow::Error>,
    volume: f64,
    /// When the speaker has the time.
    settled: Instant,
}

struct Line {
    at: SocketAddr,
    pool: PgPool,
    into: mpsc::Sender<Message>,
    session: Option<Session>,
    media: Option<Media>,
    count: i64,
}

enum Did {
    Sent,
    /// The sound came too late and must begin anew.
    Late,
}

impl Line {
    async fn hold(mut self, mut asked: mpsc::Receiver<Message>) -> Result<()> {
        let mut looks = interval(Duration::from_millis(200));
        looks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let (session, media) = (&mut self.session, &mut self.media);
            let done = tokio::select! {
                biased;
                message = asked.recv() => match message {
                    Some(message) => self.obey(message).await,
                    None => break,
                },
                _ = looks.tick() => self.look(),
                did = async {
                    let Some(session) = session else {
                        return std::future::pending().await;
                    };
                    let play = async {
                        match media {
                            Some(media) if media.plays() => {
                                tokio::time::sleep_until(session.settled.into()).await;
                                media.send(&mut session.sender).await
                            }
                            _ => std::future::pending().await,
                        }
                    };
                    tokio::select! {
                        did = play => did,
                        gone = &mut session.keeper => Err(gone.unwrap_or_else(Into::into)),
                    }
                } => match did {
                    Ok(Did::Sent) => Ok(()),
                    Ok(Did::Late) => self.rest().await,
                    Err(error) => Err(error),
                },
            };
            if let Err(error) = done {
                // Somebody else plays there now, which is no broken line.
                if error.is::<Closed>() {
                    self.say(PEER, CONNECTION, json!({"type": "CLOSE"}));
                }
                return Err(error);
            }
        }
        if let Some(session) = self.session.take() {
            let _ = session.sender.close().await;
        }
        Ok(())
    }

    fn say(&self, peer: &str, space: &str, body: Value) {
        let (peer, space) = (peer.into(), space.into());
        // Whoever does not read them asks again.
        let _ = self.into.try_send(Message { peer, space, body });
    }

    async fn obey(&mut self, message: Message) -> Result<()> {
        let body = message.body;
        let asked = body["requestId"].clone();
        let kind = body["type"].as_str().unwrap_or_default();
        if message.space == RECEIVER {
            match kind {
                "LAUNCH" if self.session.is_none() => match self.launch().await {
                    Ok(session) => self.session = Some(session),
                    Err(error) => {
                        let no = json!({"type": "LAUNCH_ERROR", "requestId": asked,
                            "reason": error.to_string()});
                        self.say(DEVICE, RECEIVER, no);
                        return Ok(());
                    }
                },
                "SET_VOLUME" => {
                    if let Some(session) = &mut self.session
                        && let Some(level) = body["volume"]["level"].as_f64()
                    {
                        session.volume = level;
                        let remote = session.remote.clone();
                        tokio::spawn(async move { remote.volume(level as f32).await });
                    }
                }
                "STOP" => {
                    self.media = None;
                    if let Some(session) = self.session.take() {
                        let _ = session.sender.close().await;
                    }
                }
                _ => {}
            }
            self.say(DEVICE, RECEIVER, self.about(&asked));
        } else if message.space == SCREEN {
            self.show(kind, &body);
        } else if message.space == MEDIA {
            match kind {
                "LOAD" => {
                    if let Err(error) = self.load(&body).await {
                        self.media = None;
                        let no = json!({"type": "LOAD_FAILED", "requestId": asked,
                            "reason": error.to_string()});
                        self.say(PEER, MEDIA, no);
                        return Ok(());
                    }
                }
                "PAUSE" => {
                    self.rest().await?;
                    if let Some(media) = &mut self.media {
                        media.paused = true;
                    }
                }
                "PLAY" => {
                    if let Some(media) = &mut self.media {
                        media.paused = false;
                    }
                }
                "SEEK" => {
                    let to = body["currentTime"].as_f64().unwrap_or_default();
                    self.rest().await?;
                    if let Some(media) = &mut self.media {
                        media.seek(&self.pool, to).await?;
                    }
                }
                "SET_VOLUME" => {
                    if let Some(media) = &mut self.media {
                        let level = body["volume"]["level"].as_f64();
                        media.level = level.unwrap_or(1.0).clamp(0.0, 1.0) as f32;
                    }
                }
                _ => {}
            }
            self.tell(&asked);
        }
        Ok(())
    }

    fn show(&mut self, kind: &str, body: &Value) {
        let Some(session) = &mut self.session else {
            return;
        };
        if kind == "PICTURE" {
            let player = body["player"].as_str().and_then(|id| id.parse().ok());
            if let Some((kind, bytes)) = player.and_then(super::shown) {
                let _ = session.screen.send(Show::Picture(kind, bytes));
            }
            return;
        }
        let text = |name: &str| body[name].as_str().unwrap_or_default().to_owned();
        let song = Song {
            title: text("title"),
            artist: text("artist"),
            album: text("album"),
        };
        if song != session.song {
            session.song = song.clone();
            let _ = session.screen.send(Show::Song(song));
        }
        let seconds = |name: &str| body[name].as_u64().map(|ms| ms as f64 / 1000.0);
        let left = self.left();
        if let Some(media) = &mut self.media
            && let (Some(at), Some(length)) = (seconds("position_ms"), seconds("duration_ms"))
        {
            media.song = Some((media.heard(left) - at, length));
        }
        self.place();
    }

    /// Say where the song stands. A speaker counts from the sound that it gets,
    /// so that is said anew each time that sound begins.
    fn place(&self) {
        let left = self.left();
        let (Some(session), Some(media)) = (&self.session, &self.media) else {
            return;
        };
        if let Some((begins, length)) = media.song
            && media.state(left) == "PLAYING"
        {
            // What is sent next is heard after what was sent before.
            let next = media.heard(left) - begins + left.as_secs_f64();
            let time = |seconds: f64| Duration::from_secs_f64(seconds.max(0.0));
            let place = Show::Place(time(next), Instant::now(), time(length));
            let _ = session.screen.send(place);
        }
    }

    async fn launch(&self) -> Result<Session> {
        let helper = clock().context("no clock")?;
        let mut helpers = tokio::net::lookup_host(&helper).await?;
        let helper = helpers.next().context("the clock has no address")?;
        let clock = Clock::ask(helper, &[self.at.ip()]).await;
        let clock = clock.context("the clock does not answer")?;
        let sender = Sender::connect(Speaker { address: self.at }, clock, "Heya").await?;
        let remote = sender.remote();
        let volume = remote.loudness().await.unwrap_or(QUIET);
        remote.volume(volume).await?;
        let (show, shows) = mpsc::unbounded_channel();
        // It ends with the session.
        tokio::spawn(screen(remote.clone(), shows));
        let own = remote.clone();
        let keeper = tokio::spawn(async move { own.keep(helper).await });
        Ok(Session {
            id: Uuid::new_v4().to_string(),
            screen: show,
            song: Song::default(),
            sender,
            remote,
            keeper: AbortOnDropHandle::new(keeper),
            volume: f64::from(volume),
            settled: Instant::now() + SETTLE,
        })
    }

    async fn load(&mut self, body: &Value) -> Result<()> {
        self.rest().await?;
        self.media = None;
        ensure!(self.session.is_some(), "not connected");
        let about = &body["media"];
        let kind = about["contentType"].as_str().unwrap_or_default();
        ensure!(!kind.starts_with("video/"), "no screen");
        let address = about["contentId"].as_str().context("no address")?;
        let source = Source::from_load(about, address)?;
        let at = body["currentTime"].as_f64().unwrap_or_default();
        self.count += 1;
        let mut media = Media::open(&self.pool, self.count, address.to_owned(), source, at).await?;
        media.paused = body["autoplay"] == false;
        timeout(FIRST, media.fill()).await.context("no sound")??;
        ensure!(!media.ready.is_empty(), "no sound");
        self.media = Some(media);
        Ok(())
    }

    /// Be silent at once, and keep what was not heard for later.
    async fn rest(&mut self) -> Result<()> {
        if let Some(session) = &mut self.session
            && session.sender.left() > Duration::ZERO
        {
            if let Some(media) = &mut self.media {
                media.rewind(session.sender.left());
            }
            session.sender.flush().await?;
        }
        Ok(())
    }

    fn about(&self, asked: &Value) -> Value {
        let apps = self.session.iter().map(|session| {
            json!({"appId": super::driver::APP, "sessionId": session.id, "transportId": PEER})
        });
        let volume = self.session.as_ref().map(|session| session.volume);
        json!({"type": "RECEIVER_STATUS", "requestId": asked,
            "status": {"applications": apps.collect::<Vec<_>>(), "volume": {"level": volume}}})
    }

    /// Say it when the state of what plays has changed.
    fn look(&mut self) -> Result<()> {
        let left = self.left();
        if let Some(media) = &self.media
            && media.state(left) != media.said
        {
            self.tell(&Value::Null);
        }
        Ok(())
    }

    fn left(&self) -> Duration {
        let left = self.session.as_ref().map(|session| session.sender.left());
        left.unwrap_or_default()
    }

    fn tell(&mut self, asked: &Value) {
        let left = self.left();
        let before = self.media.as_ref().map(|media| media.said);
        let status = self.media.as_mut().map(|media| {
            media.said = media.state(left);
            json!({"mediaSessionId": media.id, "playerState": media.said,
                "idleReason": (media.said == "IDLE").then_some("FINISHED"),
                "currentTime": media.heard(left), "media": {"contentId": media.address}})
        });
        let done = self.media.as_ref().is_some_and(|m| m.said == "IDLE");
        if self.media.as_ref().map(|media| media.said) != before {
            self.place();
        }
        let status = status.as_slice();
        let body = json!({"type": "MEDIA_STATUS", "requestId": asked, "status": status});
        self.say(PEER, MEDIA, body);
        // Said once, as others do.
        if done {
            self.media = None;
        }
    }
}

/// Where AirPlay reads its audio from: always local to this server, never an
/// arbitrary network address.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Source {
    Stream(String),
    File(Uuid),
}

impl Source {
    fn from_load(about: &Value, address: &str) -> Result<Self> {
        if let Some((_, name)) = address.split_once(stream::PATH) {
            let name = name.split('?').next().unwrap_or_default();
            if !name.is_empty() {
                return Ok(Self::Stream(name.to_owned()));
            }
        }
        if let Some(file_id) = about["fileId"]
            .as_str()
            .and_then(|id| id.parse::<Uuid>().ok())
        {
            return Ok(Self::File(file_id));
        }
        bail!("airplay reads only local media")
    }
}

/// What is loaded.
struct Media {
    id: i64,
    address: String,
    source: Source,
    decoder: Decoder,
    /// Bytes of a packet that is not whole.
    bytes: Vec<u8>,
    ready: VecDeque<Vec<i16>>,
    sent: VecDeque<Vec<i16>>,
    /// The second at which the decoder began.
    from: f64,
    /// Packets that were sent since, and how many of them before the present
    /// stretch of sound.
    count: u64,
    base: u64,
    level: f32,
    paused: bool,
    ended: bool,
    said: &'static str,
    /// The second at which the song began that sounds, and its length.
    song: Option<(f64, f64)>,
}

struct Decoder {
    _process: Child,
    out: ChildStdout,
    _feed: Option<AbortOnDropHandle<()>>,
    _input: Option<MediaInput>,
}

impl Decoder {
    /// Read a local stream or media file from this second on. AirPlay never
    /// fetches external HTTP or HLS URLs via FFmpeg.
    async fn open(pool: &PgPool, source: &Source, at: f64) -> Result<Self> {
        let mut command = Command::new("ffmpeg");
        command.args(["-nostdin", "-v", "error", "-threads", "1"]);
        let mut input = None;
        match source {
            Source::Stream(_) => {
                command.args(["-probesize", "32", "-analyzeduration", "0", "-f", "flac"]);
                command.args(["-i", "pipe:0"]).stdin(Stdio::piped());
            }
            Source::File(file_id) => {
                let file = files::known(pool, *file_id).await?;
                let opened = files::input(pool, &file)
                    .await
                    .map_err(|_| anyhow::anyhow!("the file cannot be read"))?;
                command.args(["-protocol_whitelist", opened.protocols()]);
                command.args(["-format_whitelist", probe::FORMATS]);
                command
                    .args(["-ss", &format!("{:.3}", at.max(0.0)), "-i"])
                    .arg(&opened);
                command.stdin(Stdio::null());
                input = Some(opened);
            }
        }
        let mut process = command
            .args(["-map", "0:a:0", "-vn", "-ac", "2", "-af"])
            .arg("aresample=osf=s16:dither_method=triangular")
            .args(["-ar", &RATE.to_string(), "-flush_packets", "1"])
            .args(["-f", "s16le", "pipe:1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let out = process.stdout.take().context("no way out")?;
        let feed = match (source, process.stdin.take()) {
            (Source::Stream(name), Some(mut into)) => {
                let mut parts = Box::pin(stream::read(name).context("the stream is gone")?);
                let feed = tokio::spawn(async move {
                    while let Some(Ok(part)) = parts.next().await {
                        if into.write_all(&part).await.is_err() {
                            return;
                        }
                    }
                });
                Some(AbortOnDropHandle::new(feed))
            }
            _ => None,
        };
        Ok(Self {
            _process: process,
            out,
            _feed: feed,
            _input: input,
        })
    }
}

impl Media {
    async fn open(
        pool: &PgPool,
        id: i64,
        address: String,
        source: Source,
        at: f64,
    ) -> Result<Self> {
        let decoder = Decoder::open(pool, &source, at).await?;
        Ok(Self {
            id,
            address,
            source,
            decoder,
            bytes: Vec::new(),
            ready: VecDeque::new(),
            sent: VecDeque::new(),
            from: at,
            count: 0,
            base: 0,
            level: 1.0,
            paused: false,
            ended: false,
            said: "",
            song: None,
        })
    }

    async fn seek(&mut self, pool: &PgPool, to: f64) -> Result<()> {
        let (level, paused, song) = (self.level, self.paused, self.song);
        let source = self.source.clone();
        *self = Self::open(pool, self.id, std::mem::take(&mut self.address), source, to).await?;
        (self.level, self.paused, self.song) = (level, paused, song);
        timeout(FIRST, self.fill()).await.context("no sound")?
    }

    /// Whether there is sound to send.
    fn plays(&self) -> bool {
        !self.paused && !(self.ended && self.ready.is_empty())
    }

    /// Have the next packet ready, unless it was the last one. Whoever stops
    /// waiting loses nothing.
    async fn fill(&mut self) -> Result<()> {
        while self.ready.is_empty() && !self.ended {
            self.bytes.reserve(PACKET * 8);
            if self.decoder.out.read_buf(&mut self.bytes).await? == 0 {
                self.ended = true;
                if !self.bytes.is_empty() {
                    let whole = self.bytes.len().next_multiple_of(PACKET);
                    self.bytes.resize(whole, 0);
                }
            }
            let whole = self.bytes.len() / PACKET * PACKET;
            for packet in self.bytes[..whole].as_chunks::<PACKET>().0 {
                let samples = packet.as_chunks::<2>().0;
                let samples = samples.iter().map(|&sample| i16::from_le_bytes(sample));
                self.ready.push_back(samples.collect());
            }
            self.bytes.drain(..whole);
        }
        Ok(())
    }

    async fn send(&mut self, to: &mut Sender) -> Result<Did> {
        self.fill().await?;
        if to.late() > LATE {
            return Ok(Did::Late);
        }
        let Some(packet) = self.ready.front() else {
            return Ok(Did::Sent);
        };
        if self.level < 1.0 {
            let level = self.level;
            let softer = packet.iter().map(|&s| (f32::from(s) * level) as i16);
            let softer: Vec<_> = softer.collect();
            to.send(&softer).await?;
        } else {
            to.send(packet).await?;
        }
        self.count += 1;
        self.sent.extend(self.ready.pop_front());
        if self.sent.len() > UNHEARD {
            self.sent.pop_front();
        }
        Ok(Did::Sent)
    }

    /// Go back to what was heard last, `left` before the end of what was sent.
    fn rewind(&mut self, left: Duration) {
        let stretch = usize::try_from(self.count - self.base).unwrap_or(usize::MAX);
        let unheard = (left.as_secs_f64() / packets(1)).ceil() as usize;
        for _ in 0..unheard.min(stretch) {
            let Some(packet) = self.sent.pop_back() else {
                break;
            };
            self.ready.push_front(packet);
            self.count -= 1;
        }
        self.base = self.count;
    }

    /// The second that is heard now.
    fn heard(&self, left: Duration) -> f64 {
        let heard = packets(self.count) - left.as_secs_f64();
        self.from + heard.max(packets(self.base))
    }

    fn state(&self, left: Duration) -> &'static str {
        if self.paused {
            "PAUSED"
        } else if self.ended && self.ready.is_empty() && left.is_zero() {
            "IDLE"
        } else if self.heard(left) <= self.from + packets(self.base) {
            "BUFFERING"
        } else {
            "PLAYING"
        }
    }
}

/// The seconds that so many packets last.
fn packets(count: u64) -> f64 {
    (count * FRAMES as u64) as f64 / f64::from(RATE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn airplay_accepts_only_local_streams_or_files() {
        let external = json!({"contentId": "http://169.254.169.254/latest/meta-data"});
        assert!(
            Source::from_load(&external, "http://169.254.169.254/latest/meta-data").is_err(),
            "external HTTP URL must be rejected"
        );
        let hls = json!({"contentId": "https://attacker.example/playlist.m3u8"});
        assert!(
            Source::from_load(&hls, "https://attacker.example/playlist.m3u8").is_err(),
            "external HLS URL must be rejected"
        );

        let stream_url = format!("{}abc123?player=1", stream::PATH);
        assert_eq!(
            Source::from_load(&json!({}), &stream_url).unwrap(),
            Source::Stream("abc123".into())
        );

        let file_id = Uuid::now_v7();
        let local = json!({"fileId": file_id.to_string()});
        assert_eq!(
            Source::from_load(&local, "/v1/playback/1/audio.flac").unwrap(),
            Source::File(file_id)
        );
    }
}
