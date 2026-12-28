//! URL playback on an AirPlay receiver that accepts the HTTP video protocol.
use std::{
    io::Cursor,
    net::SocketAddr,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use reqwest::{Client, Method, Url, redirect::Policy};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    at_home,
    driver::APP,
    link::{DEVICE, MEDIA, Message, RECEIVER},
};
use crate::outbound;

const PEER: &str = "airplay-video";
const VIDEO_AND_HLS: u64 = 0x11;
const MAX_REPLY: usize = 128 * 1024;
const LOAD_TIME: Duration = Duration::from_secs(30);

pub(super) fn open(at: SocketAddr) -> Result<(mpsc::Sender<Message>, mpsc::Receiver<Message>)> {
    ensure!(
        at_home(at.ip()) && !outbound::blocked(&at.ip().to_string()),
        "receiver is unavailable"
    );
    let (out, mut requests) = mpsc::channel(32);
    let (into, arrived) = mpsc::channel(256);
    let mut line = Line {
        client: outbound::direct()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(5))
            .build()?,
        base: format!("http://{at}"),
        session: Uuid::new_v4().to_string(),
        launched: false,
        number: 0,
        video: None,
    };
    tokio::spawn(async move {
        while let Some(request) = requests.recv().await {
            match line.obey(request).await {
                Ok(Some(reply)) => {
                    if into.send(reply).await.is_err() {
                        break;
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::debug!(%error, "the AirPlay video connection ended");
                    return;
                }
            }
        }
        if line.video.is_some() {
            let _ = line.post("/stop", None).await;
        }
    });
    Ok((out, arrived))
}

struct Line {
    client: Client,
    base: String,
    session: String,
    launched: bool,
    number: i64,
    video: Option<Video>,
}

struct Video {
    number: i64,
    address: String,
    position: f64,
    duration: f64,
    loaded: Instant,
    pending: Option<Start>,
}

struct Start {
    seek: Option<f64>,
    paused: bool,
}

impl Line {
    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
    ) -> Result<reqwest::Response> {
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.base))
            .header("X-Apple-Session-ID", &self.session)
            .header(reqwest::header::USER_AGENT, "Heya");
        if let Some(body) = body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "text/parameters")
                .body(body);
        }
        let reply = request.send().await?;
        ensure!(
            reply.status().is_success(),
            "AirPlay receiver returned {}",
            reply.status()
        );
        Ok(reply)
    }

    async fn post(&self, path: &str, body: Option<String>) -> Result<()> {
        self.request(Method::POST, path, body).await?;
        Ok(())
    }

    async fn plist(&self, path: &str) -> Result<plist::Value> {
        let mut reply = self.request(Method::GET, path, None).await?;
        let mut bytes = Vec::new();
        while let Some(chunk) = reply.chunk().await? {
            ensure!(
                chunk.len() <= MAX_REPLY - bytes.len(),
                "AirPlay reply is too large"
            );
            bytes.extend_from_slice(&chunk);
        }
        plist::Value::from_reader(Cursor::new(bytes)).context("invalid AirPlay property list")
    }

    async fn launch(&mut self) -> Result<()> {
        let info = self.plist("/server-info").await?;
        let info = info
            .as_dictionary()
            .context("missing AirPlay capabilities")?;
        let integer = |key| {
            info.get(key)
                .and_then(plist::Value::as_unsigned_integer)
                .unwrap_or_default()
        };
        ensure!(
            integer("features") & VIDEO_AND_HLS == VIDEO_AND_HLS,
            "receiver did not offer AirPlay video and HLS"
        );
        ensure!(
            (integer("statusFlags") | integer("flags")) & 0x288 == 0,
            "receiver requires authorization"
        );
        self.launched = true;
        Ok(())
    }

    async fn load(&mut self, body: &Value) -> Result<()> {
        ensure!(self.launched, "receiver is unavailable");
        let media = &body["media"];
        let address = media["contentId"]
            .as_str()
            .context("missing video address")?;
        let url = Url::parse(address)?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none(),
            "invalid video address"
        );
        let position = time(body["currentTime"].as_f64());
        let duration = time(media["duration"].as_f64());
        let part = if duration > 0.0 {
            (position / duration).clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.post(
            "/play",
            Some(format!(
                "Content-Location: {url}\r\nStart-Position: {part}\r\n"
            )),
        )
        .await?;
        self.number += 1;
        self.video = Some(Video {
            number: self.number,
            address: address.to_owned(),
            position,
            duration,
            loaded: Instant::now(),
            pending: Some(Start {
                seek: (position > 0.0).then_some(position),
                paused: body["autoplay"] == false,
            }),
        });
        Ok(())
    }

    async fn control(&mut self, kind: &str, value: &Value) -> Result<()> {
        let Some(video) = &mut self.video else {
            return Ok(());
        };
        if kind == "SEEK" {
            let position = time(value.as_f64());
            if let Some(start) = &mut video.pending {
                start.seek = Some(position);
            } else {
                self.post(&format!("/scrub?position={position}"), None)
                    .await?;
            }
        } else {
            let paused = kind == "PAUSE";
            if let Some(start) = &mut video.pending {
                start.paused = paused;
            } else {
                let rate = u8::from(!paused);
                self.post(&format!("/rate?value={rate}"), None).await?;
            }
        }
        Ok(())
    }

    async fn playback(&mut self) -> Result<Option<Value>> {
        let Some(mut video) = self.video.take() else {
            return Ok(None);
        };
        let answer = self.plist("/playback-info").await?;
        let info = answer
            .as_dictionary()
            .context("invalid AirPlay playback info")?;
        let number = |name| {
            info.get(name).and_then(|v| {
                v.as_real()
                    .or_else(|| v.as_unsigned_integer().map(|n| n as f64))
            })
        };
        let ready = info
            .get("readyToPlay")
            .and_then(plist::Value::as_boolean)
            .unwrap_or(false);
        let position = number("position");
        if let Some(position) = position {
            video.position = time(Some(position));
        }
        if let Some(duration) = number("duration") {
            video.duration = time(Some(duration));
        }
        let (state, reason) = if ready {
            let rate = if let Some(start) = video.pending.take() {
                if start.paused {
                    self.post("/rate?value=0", None).await?;
                }
                if let Some(position) = start.seek {
                    self.post(&format!("/scrub?position={position}"), None)
                        .await?;
                    video.position = position;
                }
                if start.paused {
                    0.0
                } else {
                    number("rate").unwrap_or(1.0)
                }
            } else {
                number("rate").unwrap_or_default()
            };
            (if rate > 0.0 { "PLAYING" } else { "PAUSED" }, None)
        } else if video.pending.is_some() {
            if video.loaded.elapsed() < LOAD_TIME {
                ("BUFFERING", None)
            } else {
                self.post("/stop", None).await?;
                ("IDLE", Some("ERROR"))
            }
        } else if position.is_some() {
            ("BUFFERING", None)
        } else if video.duration > 0.0 && video.position + 2.0 >= video.duration {
            ("IDLE", Some("FINISHED"))
        } else {
            ("IDLE", Some("CANCELLED"))
        };
        let status = video.status(state, reason);
        if state != "IDLE" {
            self.video = Some(video);
        }
        Ok(Some(status))
    }

    async fn obey(&mut self, request: Message) -> Result<Option<Message>> {
        let body = request.body;
        let id = &body["requestId"];
        let kind = body["type"].as_str().unwrap_or_default();
        let reply = |peer: &str, body| {
            Some(Message {
                peer: peer.into(),
                space: request.space.clone(),
                body,
            })
        };
        if request.space == RECEIVER {
            match kind {
                "LAUNCH" if !self.launched => {
                    if let Err(error) = self.launch().await {
                        let reason = error.to_string();
                        let body = json!({"type":"LAUNCH_ERROR","requestId":id,"reason":reason});
                        return Ok(reply(DEVICE, body));
                    }
                }
                "STOP" => {
                    if self.video.take().is_some() {
                        self.post("/stop", None).await?;
                    }
                    self.launched = false;
                }
                _ => {}
            }
            let applications = self
                .launched
                .then(|| json!({"appId":APP,"sessionId":self.session,"transportId":PEER}));
            let status = json!({"applications":applications.as_slice()});
            let body = json!({"type":"RECEIVER_STATUS","requestId":id,"status":status});
            return Ok(reply(DEVICE, body));
        }
        if request.space != MEDIA {
            return Ok(None);
        }
        let status = match kind {
            "LOAD" => {
                if let Err(error) = self.load(&body).await {
                    self.video = None;
                    let reason = error.to_string();
                    let body = json!({"type":"LOAD_FAILED","requestId":id,"reason":reason});
                    return Ok(reply(PEER, body));
                }
                self.video
                    .as_ref()
                    .map(|video| video.status("BUFFERING", None))
            }
            "PLAY" | "PAUSE" | "SEEK" => {
                self.control(kind, &body["currentTime"]).await?;
                self.playback().await?
            }
            "GET_STATUS" => self.playback().await?,
            _ => return Ok(None),
        };
        let body = json!({"type":"MEDIA_STATUS","requestId":id,"status":status.as_slice()});
        Ok(reply(PEER, body))
    }
}

impl Video {
    fn status(&self, state: &str, reason: Option<&str>) -> Value {
        json!({"mediaSessionId":self.number,"playerState":state,"idleReason":reason,
            "currentTime":self.position,"media":{"contentId":self.address}})
    }
}

fn time(value: Option<f64>) -> f64 {
    value
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or_default()
}
