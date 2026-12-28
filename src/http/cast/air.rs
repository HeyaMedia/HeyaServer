//! A speaker that takes `AirPlay` 2, for the driver a device as any other: it
//! loads an address and says where it is. The sound is made and timed here.
use std::{
    collections::VecDeque,
    net::SocketAddr,
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use heya_airplay::{Clock, Closed, FRAMES, RATE, Remote, Sender, Speaker};
use serde_json::{Value, json};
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
use crate::outbound;

/// The keys of such speakers begin with this. No Chromecast has a colon there.
pub(super) const KEY: &str = "airplay:";
const PEER: &str = "speaker";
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
pub(super) fn open(at: SocketAddr) -> Result<(mpsc::Sender<Message>, mpsc::Receiver<Message>)> {
    ensure!(!outbound::blocked(&at.ip().to_string()), "offline");
    let (out, asked) = mpsc::channel(32);
    let (into, arrived) = mpsc::channel(256);
    let line = Line {
        at,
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

struct Session {
    id: String,
    sender: Sender,
    remote: Remote,
    keeper: AbortOnDropHandle<anyhow::Error>,
    volume: f64,
    /// When the speaker has the time.
    settled: Instant,
}

struct Line {
    at: SocketAddr,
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
                        media.seek(to).await?;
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
        let own = remote.clone();
        let keeper = tokio::spawn(async move { own.keep(helper).await });
        Ok(Session {
            id: Uuid::new_v4().to_string(),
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
        let at = body["currentTime"].as_f64().unwrap_or_default();
        self.count += 1;
        let mut media = Media::open(self.count, address.to_owned(), at)?;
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
        let status = self.media.as_mut().map(|media| {
            media.said = media.state(left);
            json!({"mediaSessionId": media.id, "playerState": media.said,
                "idleReason": (media.said == "IDLE").then_some("FINISHED"),
                "currentTime": media.heard(left), "media": {"contentId": media.address}})
        });
        let done = self.media.as_ref().is_some_and(|m| m.said == "IDLE");
        let status = status.as_slice();
        let body = json!({"type": "MEDIA_STATUS", "requestId": asked, "status": status});
        self.say(PEER, MEDIA, body);
        // Said once, as others do.
        if done {
            self.media = None;
        }
    }
}

/// What is loaded.
struct Media {
    id: i64,
    address: String,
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
}

struct Decoder {
    _process: Child,
    out: ChildStdout,
    _feed: Option<AbortOnDropHandle<()>>,
}

impl Decoder {
    /// Read the address from this second on. A stream of this server does not
    /// go over the network, and always begins at its start.
    fn open(address: &str, at: f64) -> Result<Self> {
        let own = address.split_once(stream::PATH);
        let own = own.map(|(_, name)| name.split('?').next().unwrap_or_default());
        let mut command = Command::new("ffmpeg");
        command.args(["-nostdin", "-v", "error", "-threads", "1"]);
        if own.is_some() {
            command.args(["-probesize", "32", "-analyzeduration", "0", "-f", "flac"]);
            command.args(["-i", "pipe:0"]).stdin(Stdio::piped());
        } else {
            command.args(["-protocol_whitelist", "http,https,tcp,tls,crypto,hls"]);
            command.args(["-ss", &format!("{at:.3}"), "-i", address]);
            command.stdin(Stdio::null());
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
        let feed = match (own, process.stdin.take()) {
            (Some(name), Some(mut into)) => {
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
        })
    }
}

impl Media {
    fn open(id: i64, address: String, at: f64) -> Result<Self> {
        let decoder = Decoder::open(&address, at)?;
        Ok(Self {
            id,
            address,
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
        })
    }

    async fn seek(&mut self, to: f64) -> Result<()> {
        let (level, paused) = (self.level, self.paused);
        *self = Self::open(self.id, std::mem::take(&mut self.address), to)?;
        (self.level, self.paused) = (level, paused);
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
            for packet in self.bytes[..whole].chunks_exact(PACKET) {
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
