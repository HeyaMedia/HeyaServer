//! One performance by a live model, over a WebSocket. It is made for talking
//! with a person, so it hears silence while it speaks, and it speaks as slowly
//! as one listens. It is paid by the second, from the start to the end.
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use reqwest::Upgraded;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep_until, timeout, timeout_at};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use tokio_util::sync::CancellationToken;

use super::{
    Settings, Task, Tokens, Trouble, count, provider, settle, sound,
    voices::{self, sent},
};

/// Until the session has begun, and until it says something.
const START: Duration = Duration::from_secs(15);
/// More than any break takes. It is counted before the session, and taken off
/// afterwards as far as it was not used.
const LONGEST: Duration = Duration::from_secs(55);
const MOST_MS: i64 = 60_000;
/// Nothing says that the voice has finished. After the whole script a short
/// silence is enough, and otherwise it may only be a long pause.
const FINISHED: Duration = Duration::from_millis(1_300);
const PAUSE: Duration = Duration::from_millis(3_500);
const CLOSING: Duration = Duration::from_secs(2);
/// It hears a tenth of a second of silence at a time.
const HEARS: Duration = Duration::from_millis(100);
const MOST_MESSAGE: usize = 4 << 20;

pub(super) struct Part<'a> {
    pub(super) voice: &'a str,
    pub(super) instructions: &'a str,
    /// What to say now, with its directions.
    pub(super) script: &'a str,
}

#[derive(Debug, Default)]
pub(super) struct Performed {
    /// What it says that it said, with sounds such as `[laugh]`.
    pub(super) heard: String,
    pub(super) samples: Vec<i16>,
}

/// Perform a script. `whole` tells whether all of it was heard. When the future
/// is dropped, the session ends at once, and only its time so far is paid.
pub(super) async fn perform(
    pool: &PgPool,
    settings: &Settings,
    part: Part<'_>,
    whole: impl Fn(&str) -> bool + Send + 'static,
) -> Result<(Performed, i64), Trouble> {
    settings.ready()?;
    let model = settings.model(Task::Host);
    let start = json!({"type": "session.start", "session": {
        "model": model.id,
        "instructions": part.instructions,
        "audio": {"format": {"type": "audio/pcm", "rate": sound::RATE},
            "output": {"voice": sent(part.voice)}},
        "input": [{"type": "message", "role": "developer", "content": [{"type": "input_text",
            "text": format!("Perform this script now, once, from the first word to the last. \
                Speak only the words, not the directions in brackets. Then stay silent.\n\n{}",
                part.script)}]}],
    }});
    let failed = |error: sqlx::Error| {
        tracing::error!(%error, "could not count what an AI request costs");
        Trouble::Failed
    };
    let time = |ms| Tokens {
        ms,
        ..Tokens::default()
    };
    let counted = count(pool, settings, Task::Host, &model, time(MOST_MS))
        .await
        .map_err(failed)?
        .ok_or(Trouble::LimitReached)?;
    let gone = CancellationToken::new();
    let _guard = gone.clone().drop_guard();
    let (pool, settings, voice) = (pool.clone(), settings.clone(), part.voice.to_owned());
    let work = tokio::spawn(async move {
        let mut session = Session::default();
        let ended = tokio::select! {
            biased;
            () = gone.cancelled() => Err(Trouble::Failed),
            ended = session.run(&settings, &start, whole) => ended,
        };
        let used = time(session.close().await);
        settle(&pool, &counted, &model, used)
            .await
            .map_err(failed)?;
        let refused = session.refused.take();
        match (ended, refused) {
            // Of a wrong name it only says that the access is denied. It does
            // not say that of a voice that it has.
            (Err(Trouble::KeyRefused), Some(said)) if !voices::has(&model, &voice) => {
                voices::refuse(&settings, &model.id, &voice, &said);
                Err(Trouble::VoiceRefused)
            }
            (Err(Trouble::VoiceRefused), said) => {
                voices::refuse(&settings, &model.id, &voice, &said.unwrap_or_default());
                Err(Trouble::VoiceRefused)
            }
            (Err(trouble), _) => Err(trouble),
            (Ok(()), _) => {
                voices::accept(&settings, &model.id, &voice);
                Ok((session.performed, model.cost(used)))
            }
        }
    });
    work.await.unwrap_or(Err(Trouble::Failed))
}

type Socket = WebSocketStream<Upgraded>;

#[derive(Default)]
struct Session {
    socket: Option<Socket>,
    began: Option<Instant>,
    /// The seconds that the provider counted, once it said so.
    seconds: Option<i64>,
    ended: bool,
    performed: Performed,
    /// When there was something to hear.
    first: Option<Instant>,
    last: Option<Instant>,
    /// What the provider said when it did not let the session begin.
    refused: Option<String>,
}

impl Session {
    async fn run(
        &mut self,
        settings: &Settings,
        start: &Value,
        whole: impl Fn(&str) -> bool,
    ) -> Result<(), Trouble> {
        let until = Instant::now() + START;
        let opened = timeout_at(until, provider::socket(settings, "live/sessions"));
        let config = WebSocketConfig::default()
            .max_message_size(Some(MOST_MESSAGE))
            .max_frame_size(Some(MOST_MESSAGE));
        let stream = opened.await.map_err(|_| Trouble::Unreachable)??;
        let socket = WebSocketStream::from_raw_socket(
            stream,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            Some(config),
        )
        .await;
        self.socket = Some(socket);
        self.send(start).await?;
        while self.began.is_none() {
            let event = timeout_at(until, self.next())
                .await
                .map_err(|_| Trouble::Unreachable)??;
            self.hear(settings, &event)?;
        }
        let began = Instant::now();
        let silence = json!({"type": "session.input_audio.append",
            "audio": STANDARD.encode(vec![0_u8; sound::RATE as usize / 10 * 2])});
        let mut hears = interval(HEARS);
        hears.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            let end = match (self.first, self.last) {
                (Some(_), Some(last)) if whole(&self.performed.heard) => last + FINISHED,
                (Some(_), Some(last)) => last + PAUSE,
                _ => began + START,
            };
            let end = end.min(began + LONGEST);
            tokio::select! {
                event = self.next() => {
                    let event = event?;
                    self.hear(settings, &event)?;
                }
                _ = hears.tick() => self.send(&silence).await?,
                () = sleep_until(end) => break,
            }
        }
        if self.first.is_none() {
            return Err(Trouble::Failed);
        }
        // It did not stop by itself.
        if began.elapsed() >= LONGEST {
            return Err(Trouble::Failed);
        }
        Ok(())
    }

    async fn send(&mut self, event: &Value) -> Result<(), Trouble> {
        let socket = self.socket.as_mut().ok_or(Trouble::Unreachable)?;
        let message = Message::text(event.to_string());
        socket.send(message).await.map_err(|_| Trouble::Unreachable)
    }

    async fn next(&mut self) -> Result<Value, Trouble> {
        let socket = self.socket.as_mut().ok_or(Trouble::Unreachable)?;
        loop {
            let text = match socket.next().await {
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Close(_)) | Err(_)) | None => return Err(Trouble::Unreachable),
                Some(Ok(_)) => continue,
            };
            return serde_json::from_str(&text).map_err(|_| Trouble::Failed);
        }
    }

    fn hear(&mut self, settings: &Settings, event: &Value) -> Result<(), Trouble> {
        self.seconds = event["usage"]["seconds"].as_i64().or(self.seconds);
        match event["type"].as_str().unwrap_or_default() {
            "session.started" => self.began = Some(Instant::now()),
            "session.output_audio.delta" => {
                let bytes = event["delta"]
                    .as_str()
                    .and_then(|delta| STANDARD.decode(delta).ok())
                    .ok_or(Trouble::Failed)?;
                let samples = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|two| i16::from_le_bytes([two[0], two[1]]));
                let before = self.performed.samples.len();
                self.performed.samples.extend(samples);
                if sound::audible(&self.performed.samples[before..]) {
                    let now = Instant::now();
                    self.first.get_or_insert(now);
                    self.last = Some(now);
                }
            }
            "session.output_transcript.delta" => {
                self.performed
                    .heard
                    .push_str(event["delta"].as_str().unwrap_or_default());
            }
            "session.closed" => {
                self.ended = true;
                return Err(match event["reason"].as_str() {
                    Some("content") => Trouble::Declined,
                    _ => Trouble::Unreachable,
                });
            }
            "error" => {
                let error = &event["error"];
                let trouble = provider::broken(settings, error);
                if self.began.is_none() {
                    self.refused = error["message"].as_str().map(str::to_owned);
                }
                return Err(trouble);
            }
            _ => {}
        }
        Ok(())
    }

    /// Hang up, and return how long it lasted.
    async fn close(&mut self) -> i64 {
        let Some(began) = self.began else {
            return 0;
        };
        let lasted = i64::try_from(began.elapsed().as_millis()).unwrap_or(MOST_MS);
        if !self.ended && self.send(&json!({"type": "session.close"})).await.is_ok() {
            let _ = timeout(CLOSING, async {
                while let Ok(event) = self.next().await {
                    self.seconds = event["usage"]["seconds"].as_i64().or(self.seconds);
                    if event["type"] == "session.closed" {
                        break;
                    }
                }
            })
            .await;
        }
        // It counts whole seconds, and may round. The longer one is safe.
        lasted.max(self.seconds.unwrap_or_default().saturating_mul(1_000))
    }
}
