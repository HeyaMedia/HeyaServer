//! The connection to a Chromecast: TLS on a port of the device, and messages
//! with JSON inside. A task holds the socket, so the connection stays alive
//! while the driver waits for something else.
use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use rustls::{
    ClientConfig, DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::CryptoProvider,
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::mpsc,
    time::{interval, timeout},
};
use tokio_rustls::{TlsConnector, client::TlsStream};

use super::{Device, air};
use crate::outbound;

pub(super) const CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
const HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
pub(super) const RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
pub(super) const MEDIA: &str = "urn:x-cast:com.google.cast.media";
/// The device itself, next to the app that it runs.
pub(super) const DEVICE: &str = "receiver-0";
const US: &str = "sender-heya";
/// The device sends less than 64 KiB in one message.
const MOST: usize = 1 << 20;
const PATIENCE: Duration = Duration::from_secs(8);
/// Without a word for so long, the device is gone.
const SILENT: Duration = Duration::from_secs(17);

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Message {
    /// Who sent it, or who gets it.
    pub(super) peer: String,
    pub(super) space: String,
    pub(super) body: Value,
}

impl Message {
    fn is(&self, kind: &str) -> bool {
        self.body["type"] == kind
    }

    /// The length, and the fields of Google's `CastMessage` as protobuf.
    fn encode(&self) -> Vec<u8> {
        fn number(into: &mut Vec<u8>, mut value: usize) {
            while value >= 0x80 {
                into.push(value as u8 | 0x80);
                value >>= 7;
            }
            into.push(value as u8);
        }
        let body = self.body.to_string();
        // Version 0 of the protocol.
        let mut out = vec![0, 0, 0, 0, 0x08, 0];
        for (tag, text) in [(0x12, US), (0x1a, &self.peer), (0x22, &self.space)] {
            out.push(tag);
            number(&mut out, text.len());
            out.extend(text.as_bytes());
        }
        // The content is text.
        out.extend([0x28, 0, 0x32]);
        number(&mut out, body.len());
        out.extend(body.as_bytes());
        let length = (out.len() - 4) as u32;
        out[..4].copy_from_slice(&length.to_be_bytes());
        out
    }

    /// Without text, such as a message of the device's own check, it is None.
    fn decode(bytes: &[u8]) -> Result<Option<Self>> {
        fn number(bytes: &mut &[u8]) -> Result<usize> {
            let mut value = 0usize;
            for shift in (0..35).step_by(7) {
                let (&first, rest) = bytes.split_first().context("a number is cut off")?;
                *bytes = rest;
                value |= usize::from(first & 0x7f) << shift;
                if first < 0x80 {
                    return Ok(value);
                }
            }
            bail!("a number is too long")
        }
        let mut left = bytes;
        let (mut peer, mut space, mut body) = (String::new(), String::new(), None);
        while !left.is_empty() {
            let tag = number(&mut left)?;
            match tag & 7 {
                0 => drop(number(&mut left)?),
                2 => {
                    let length = number(&mut left)?;
                    ensure!(length <= left.len(), "a field is cut off");
                    let (field, rest) = left.split_at(length);
                    left = rest;
                    match tag >> 3 {
                        2 => peer = String::from_utf8_lossy(field).into_owned(),
                        4 => space = String::from_utf8_lossy(field).into_owned(),
                        6 => body = serde_json::from_slice(field).ok(),
                        _ => {}
                    }
                }
                _ => bail!("an unknown kind of field"),
            }
        }
        Ok(body.map(|body| Self { peer, space, body }))
    }
}

/// Take the first whole message out of what has arrived.
fn take(arrived: &mut Vec<u8>) -> Result<Option<Vec<u8>>> {
    let Some(length) = arrived.first_chunk::<4>() else {
        return Ok(None);
    };
    let length = u32::from_be_bytes(*length) as usize;
    ensure!(length <= MOST, "a message is too long");
    if arrived.len() < 4 + length {
        return Ok(None);
    }
    let rest = arrived.split_off(4 + length);
    let mut message = std::mem::replace(arrived, rest);
    Ok(Some(message.split_off(4)))
}

/// A Chromecast signs its own certificate, so there is nothing to check. What
/// it gets is a ticket for one title, and the device is one at home.
#[derive(Debug)]
struct Itself(Arc<CryptoProvider>);

impl ServerCertVerifier for Itself {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

pub(super) struct Link {
    out: mpsc::Sender<Message>,
    arrived: mpsc::Receiver<Message>,
    /// What arrived while the driver waited for an answer.
    waiting: VecDeque<Message>,
    number: i64,
}

impl Link {
    pub(super) async fn open(at: SocketAddr) -> Result<Self> {
        ensure!(super::at_home(at.ip()), "not at home");
        ensure!(!outbound::blocked(&at.ip().to_string()), "offline");
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Itself(provider)))
            .with_no_client_auth();
        let stream = timeout(PATIENCE, async {
            let socket = TcpStream::connect(at).await?;
            socket.set_nodelay(true)?;
            let name = ServerName::IpAddress(at.ip().into());
            TlsConnector::from(Arc::new(config))
                .connect(name, socket)
                .await
        })
        .await
        .context("the device does not answer")??;
        let (out, to_send) = mpsc::channel(32);
        let (into, arrived) = mpsc::channel(256);
        tokio::spawn(async move {
            if let Err(error) = hold(stream, to_send, into).await {
                tracing::debug!(%error, "the connection to a Chromecast ended");
            }
        });
        let mut link = Self {
            out,
            arrived,
            waiting: VecDeque::new(),
            number: 0,
        };
        link.greet(DEVICE).await?;
        Ok(link)
    }

    /// The line to a device of either kind.
    pub(super) async fn to(device: &Device, pool: &PgPool) -> Result<Self> {
        if !device.air() {
            return Self::open(device.address).await;
        }
        let (out, arrived) = air::open(device.address, pool.clone())?;
        Ok(Self {
            out,
            arrived,
            waiting: VecDeque::new(),
            number: 0,
        })
    }

    pub(super) fn air_video(device: &Device) -> Result<Self> {
        let (out, arrived) = super::air_video::open(device.address)?;
        Ok(Self {
            out,
            arrived,
            waiting: VecDeque::new(),
            number: 0,
        })
    }

    /// Needed once before anything else is sent there.
    pub(super) async fn greet(&mut self, peer: &str) -> Result<()> {
        let body = json!({"type": "CONNECT", "origin": {}});
        self.send(peer, CONNECTION, body).await
    }

    async fn send(&self, peer: &str, space: &str, body: Value) -> Result<()> {
        let message = Message {
            peer: peer.into(),
            space: space.into(),
            body,
        };
        self.out.send(message).await.ok().context("not connected")
    }

    /// Say something that needs no answer, also from another task.
    pub(super) fn says(
        &self,
        peer: &str,
        space: &str,
        body: Value,
    ) -> impl Future<Output = ()> + Send + 'static {
        let (peer, space, out) = (peer.into(), space.into(), self.out.clone());
        async move {
            let _ = out.send(Message { peer, space, body }).await;
        }
    }

    /// Ask without waiting. The answer arrives as any other message, and its
    /// `requestId` is this number.
    pub(super) async fn ask(&mut self, peer: &str, space: &str, mut body: Value) -> Result<i64> {
        self.number += 1;
        body["requestId"] = self.number.into();
        self.send(peer, space, body).await?;
        Ok(self.number)
    }

    /// Ask, and wait for the answer that has this shape or that says no.
    pub(super) async fn answer(
        &mut self,
        (peer, space): (&str, &str),
        body: Value,
        patience: Duration,
        right: impl Fn(&Value) -> bool,
    ) -> Result<Value> {
        let number = self.ask(peer, space, body).await?;
        timeout(patience, async {
            loop {
                let message = self.arrived.recv().await.context("not connected")?;
                let own = message.body["requestId"] == number;
                if right(&message.body) {
                    return Ok(message.body);
                }
                let no = ["LAUNCH_ERROR", "LOAD_FAILED", "LOAD_CANCELLED"];
                let no = no.iter().any(|kind| message.is(kind)) || message.is("INVALID_REQUEST");
                let (kind, reason) = (&message.body["type"], &message.body["reason"]);
                ensure!(!(own && no), "the device refused: {kind} {reason}");
                self.waiting.push_back(message);
            }
        })
        .await
        .context("no answer")?
    }

    /// Read an answer about the media once more with the next messages. What
    /// the device said about the media before it is about an older title, and
    /// would look as if somebody else played something there.
    pub(super) fn put_back(&mut self, body: Value) {
        self.waiting.retain(|message| message.space != MEDIA);
        self.waiting.push_front(Message {
            peer: String::new(),
            space: MEDIA.into(),
            body,
        });
    }

    /// The next message. None when the connection ended.
    pub(super) async fn next(&mut self) -> Option<Message> {
        match self.waiting.pop_front() {
            Some(message) => Some(message),
            None => self.arrived.recv().await,
        }
    }
}

async fn hold(
    mut stream: TlsStream<TcpStream>,
    mut to_send: mpsc::Receiver<Message>,
    into: mpsc::Sender<Message>,
) -> Result<()> {
    let beat = |kind: &str| Message {
        peer: DEVICE.into(),
        space: HEARTBEAT.into(),
        body: json!({ "type": kind }),
    };
    let mut bytes = Vec::new();
    let mut heard = Instant::now();
    let mut ticks = interval(Duration::from_secs(5));
    loop {
        let send = tokio::select! {
            read = stream.read_buf(&mut bytes) => {
                ensure!(read? > 0, "the device closed it");
                heard = Instant::now();
                let mut answer = None;
                while let Some(message) = take(&mut bytes)? {
                    let Some(message) = Message::decode(&message)? else { continue };
                    if message.space != HEARTBEAT {
                        into.try_send(message).ok().context("nobody reads the messages")?;
                    } else if message.is("PING") {
                        answer = Some(beat("PONG"));
                    }
                }
                answer
            }
            message = to_send.recv() => match message {
                Some(message) => Some(message),
                None => return Ok(stream.shutdown().await?),
            },
            _ = ticks.tick() => {
                ensure!(heard.elapsed() < SILENT, "the device is silent");
                Some(beat("PING"))
            }
        };
        if let Some(message) = send {
            timeout(PATIENCE, async {
                stream.write_all(&message.encode()).await?;
                stream.flush().await
            })
            .await??;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_the_same_after_the_way() {
        let message = Message {
            peer: DEVICE.into(),
            space: MEDIA.into(),
            body: json!({"type": "LOAD", "title": "é".repeat(200)}),
        };
        let mut bytes = message.encode();
        let whole = bytes.len();
        bytes.extend(message.encode());
        let first = take(&mut bytes).unwrap().unwrap();
        assert_eq!((first.len() + 4, bytes.len()), (whole, whole));
        let read = Message::decode(&first).unwrap().unwrap();
        // Read back, the peer is the one that sent it.
        assert_eq!((read.peer.as_str(), read.space.as_str()), (US, MEDIA));
        assert_eq!(read.body, message.body);
        // The rest waits until it is whole.
        bytes.pop();
        assert!(take(&mut bytes).unwrap().is_none());
    }

    #[test]
    fn nonsense_ends_the_connection_and_never_the_server() {
        assert!(take(&mut vec![0xff; 8]).is_err());
        for bytes in [&[0x12, 0x7f, 1][..], &[0x13], &[0x12], &[0xff; 9]] {
            assert!(Message::decode(bytes).is_err(), "{bytes:?}");
        }
        // Bytes instead of text belong to a part that Heya does not use.
        assert_eq!(Message::decode(&[0x3a, 1, 9]).unwrap(), None);
    }
}
