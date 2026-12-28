//! One port for HTTP and HTTPS. A TLS connection begins with a byte that no
//! HTTP request begins with, so the address without TLS stays as it is, and a
//! router or a cluster has to know one port only.
use std::{
    collections::{HashMap, VecDeque},
    io,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::{Arc, Mutex, PoisonError, RwLock},
    task::{Context, Poll},
    time::Duration,
};

use axum::{Router, body::Body, extract::ConnectInfo, serve::Listener};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use rustls::{
    ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer},
};
use sqlx::PgPool;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    task::AbortHandle,
    time::timeout,
};
use tokio_rustls::{LazyConfigAcceptor, server::TlsStream};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tower::ServiceExt;
use tower_http::timeout::TimeoutBody;

use super::acme;

/// The first byte of a TLS handshake.
const HANDSHAKE: u8 = 0x16;
/// A browser opens connections ahead of their first request.
const FIRST_BYTE: Duration = Duration::from_secs(60);
const TLS: Duration = Duration::from_secs(10);
/// A quiet connection costs as much as half a request, so both end after this.
const NEXT_REQUEST: Duration = Duration::from_secs(75);
/// A body that stands still. A slow one that goes on is fine.
const BODY: Duration = Duration::from_secs(30);
/// Connections that have not sent anything or are in their handshake.
const WAITING: usize = 1024;
/// Active HTTP/HTTPS connections across the server, and per address (IPv6 /64).
/// Generous so a busy household behind one NAT with many devices and a TV never
/// reaches it.
const MAX_TALKING: usize = 2048;
const MAX_PER_ADDRESS: usize = 256;

fn peer_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) >> 64 << 64)),
        v4 => v4,
    }
}

struct ActiveLimits {
    total: Semaphore,
    per_address: Mutex<HashMap<IpAddr, usize>>,
    max_per_address: usize,
}

impl ActiveLimits {
    fn new(total: usize, max_per_address: usize) -> Arc<Self> {
        Arc::new(Self {
            total: Semaphore::new(total),
            per_address: Mutex::new(HashMap::new()),
            max_per_address,
        })
    }

    fn admit(self: &Arc<Self>, ip: IpAddr) -> Option<ActivePermit> {
        let total = self.total.try_acquire().ok()?;
        let key = peer_key(ip);
        let mut map = self
            .per_address
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let count = map.entry(key).or_default();
        if *count >= self.max_per_address {
            return None;
        }
        *count += 1;
        drop(map);
        std::mem::forget(total);
        Some(ActivePermit {
            limits: Arc::clone(self),
            key,
        })
    }
}

struct ActivePermit {
    limits: Arc<ActiveLimits>,
    key: IpAddr,
}

impl Drop for ActivePermit {
    fn drop(&mut self) {
        let mut map = self
            .limits
            .per_address
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = map.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                map.remove(&self.key);
            }
        }
        drop(map);
        self.limits.total.add_permits(1);
    }
}

static CONFIG: RwLock<Option<Arc<ServerConfig>>> = RwLock::new(None);

/// Check that the key fits the certificate, and make them ready.
pub(super) fn config(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<ServerConfig, rustls::Error> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, key)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// Speak HTTPS with this from the next connection on, or no more.
pub(super) fn use_config(config: Option<ServerConfig>) {
    *CONFIG.write().unwrap_or_else(PoisonError::into_inner) = config.map(Arc::new);
}

/// The server has a certificate that it can use.
pub(super) fn has_tls() -> bool {
    CONFIG
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .is_some()
}

/// Marks a request that came over TLS to this server itself.
#[derive(Clone, Copy)]
pub(super) struct Tls;

/// Answer requests at this port until `stop`, and then finish the ones under way.
pub(crate) async fn serve(socket: TcpListener, pool: PgPool, app: Router, stop: CancellationToken) {
    let patience = Patience {
        next: NEXT_REQUEST,
        body: BODY,
    };
    accept(socket, pool, app.with_state(()), stop, patience).await;
}

/// How long a client may say nothing.
#[derive(Clone, Copy)]
struct Patience {
    /// Between two requests, and until the head of the next one is complete.
    next: Duration,
    /// Between two parts of what it sends after the head.
    body: Duration,
}

async fn accept(
    mut socket: TcpListener,
    pool: PgPool,
    app: Router,
    stop: CancellationToken,
    patience: Patience,
) {
    let mut waiting = Waiting::default();
    let talking = TaskTracker::new();
    let limits = ActiveLimits::new(MAX_TALKING, MAX_PER_ADDRESS);
    loop {
        // Waits and goes on when the computer has no more files to open.
        let (stream, address) = tokio::select! {
            () = stop.cancelled() => break,
            next = Listener::accept(&mut socket) => next,
        };
        // Send the end of an answer at once, and not when the client has
        // confirmed what came before it.
        if let Err(error) = stream.set_nodelay(true) {
            tracing::debug!(%error, "could not send without a delay");
        }
        let (pool, app, stop) = (pool.clone(), app.clone(), stop.clone());
        let (talking, limits) = (talking.clone(), Arc::clone(&limits));
        let greeting = tokio::spawn(async move {
            if let Some(stream) = greet(stream, &pool).await {
                if let Some(permit) = limits.admit(address.ip()) {
                    talking.spawn(async move {
                        let _permit = permit;
                        talk(stream, address, app, stop, patience).await;
                    });
                } else {
                    tracing::debug!("refused connection over active limit");
                }
            }
        });
        waiting.add(greeting.abort_handle(), WAITING);
    }
    drop(socket);
    talking.close();
    talking.wait().await;
}

/// Answer the requests of one connection.
async fn talk(
    stream: Stream,
    address: SocketAddr,
    app: Router,
    stop: CancellationToken,
    patience: Patience,
) {
    let tls = matches!(stream, Stream::Tls(_));
    let service = service_fn(move |request: axum::http::Request<Incoming>| {
        let mut request = request.map(|body| Body::new(TimeoutBody::new(patience.body, body)));
        request.extensions_mut().insert(ConnectInfo(address));
        if tls {
            request.extensions_mut().insert(Tls);
        }
        app.clone().oneshot(request)
    });
    let talk = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(patience.next)
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
    let mut talk = std::pin::pin!(talk);
    let done = tokio::select! {
        done = talk.as_mut() => done,
        () = stop.cancelled() => {
            talk.as_mut().graceful_shutdown();
            talk.await
        }
    };
    if let Err(error) = done {
        tracing::debug!(%error, "a connection broke off");
    }
}

/// Connections that have not said what they want, oldest first.
#[derive(Default)]
struct Waiting(VecDeque<AbortHandle>);

impl Waiting {
    /// When there are too many, the oldest goes. Silent ones then keep nobody
    /// out, since a real client speaks at once.
    fn add(&mut self, new: AbortHandle, most: usize) {
        if self.0.len() >= most {
            self.0.retain(|greeting| !greeting.is_finished());
        }
        if self.0.len() >= most
            && let Some(oldest) = self.0.pop_front()
        {
            oldest.abort();
        }
        self.0.push_back(new);
    }
}

/// Look at the first byte, and make the handshake if it asks for one.
async fn greet(stream: TcpStream, pool: &PgPool) -> Option<Stream> {
    let mut first = [0];
    let read = timeout(FIRST_BYTE, stream.peek(&mut first)).await.ok()?;
    if read.ok()? == 0 {
        return None;
    }
    if first[0] != HANDSHAKE {
        return Some(Stream::Plain(stream));
    }
    match timeout(TLS, handshake(stream, pool)).await {
        Ok(Ok(stream)) => stream.map(|stream| Stream::Tls(Box::new(stream))),
        Ok(Err(error)) => {
            tracing::debug!(%error, "no TLS connection");
            None
        }
        Err(_) => None,
    }
}

/// Nothing when there is no certificate for this client. A check of the
/// certificate authority gets its answer in the handshake, and ends there.
async fn handshake(stream: TcpStream, pool: &PgPool) -> io::Result<Option<TlsStream<TcpStream>>> {
    let start = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream).await?;
    if let Some(proof) = acme::answer(pool, &start.client_hello()).await {
        if let Some(proof) = proof {
            let mut stream = start.into_stream(Arc::new(proof)).await?;
            stream.shutdown().await?;
        }
        return Ok(None);
    }
    let config = CONFIG
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    match config {
        Some(config) => start.into_stream(config).await.map(Some),
        None => Ok(None),
    }
}

pub(crate) enum Stream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

macro_rules! either {
    ($self:ident, $stream:ident => $what:expr) => {
        match $self.get_mut() {
            Stream::Plain($stream) => {
                let $stream = Pin::new($stream);
                $what
            }
            Stream::Tls($stream) => {
                let $stream = Pin::new(&mut **$stream);
                $what
            }
        }
    };
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        either!(self, stream => stream.poll_read(cx, buffer))
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        either!(self, stream => stream.poll_write(cx, bytes))
    }
    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        either!(self, stream => stream.poll_write_vectored(cx, bytes))
    }
    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Plain(stream) => stream.is_write_vectored(),
            Self::Tls(stream) => stream.is_write_vectored(),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        either!(self, stream => stream.poll_flush(cx))
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        either!(self, stream => stream.poll_shutdown(cx))
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        extract::Request,
        routing::{get, post},
    };
    use tokio::io::AsyncReadExt;

    use super::*;

    async fn seen(ConnectInfo(address): ConnectInfo<SocketAddr>, request: Request) -> String {
        let tls = request.extensions().get::<Tls>().is_some();
        format!("{} {tls}", address.ip())
    }

    fn certificate(name: &str) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
        let made = rcgen::generate_simple_self_signed([name.to_owned()]).unwrap();
        let key = made.signing_key.serialize_der().try_into().unwrap();
        (made.cert.der().clone(), key)
    }

    #[tokio::test]
    async fn silent_connections_make_room_for_new_ones() {
        let mut waiting = Waiting::default();
        let silent: Vec<_> = (0..3)
            .map(|_| tokio::spawn(std::future::pending::<()>()))
            .collect();
        for one in &silent {
            waiting.add(one.abort_handle(), 2);
        }
        let mut silent = silent.into_iter();
        assert!(silent.next().unwrap().await.unwrap_err().is_cancelled());
        assert!(silent.all(|one| !one.is_finished()));
        assert_eq!(waiting.0.len(), 2);
    }

    #[tokio::test]
    async fn half_a_request_ends_and_a_slow_answer_does_not() {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = socket.local_addr().unwrap();
        let slow = || async {
            let parts = futures_util::stream::unfold(0, |n| async move {
                tokio::time::sleep(Duration::from_millis(150)).await;
                (n < 8).then_some((Ok::<_, io::Error>("part "), n + 1))
            });
            Body::from_stream(parts)
        };
        let app = Router::new()
            .route("/slow", get(slow))
            .route(
                "/push",
                get(|socket: axum::extract::WebSocketUpgrade| async {
                    socket.on_upgrade(|mut socket| async move {
                        tokio::time::sleep(Duration::from_millis(1200)).await;
                        let _ = socket.send("news".into()).await;
                    })
                }),
            )
            .route("/send", post(|body: String| async { body }));
        let pool = PgPool::connect_lazy("postgres://nowhere").unwrap();
        let stop = CancellationToken::new();
        let patience = Patience {
            next: Duration::from_millis(500),
            body: Duration::from_millis(500),
        };
        let serving = tokio::spawn(accept(socket, pool, app, stop.clone(), patience));
        let say = async |parts: &[&str]| {
            let mut stream = TcpStream::connect(at).await.unwrap();
            for part in parts {
                stream.write_all(part.as_bytes()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let mut answer = Vec::new();
            let read = stream.read_to_end(&mut answer);
            let _ = timeout(Duration::from_secs(5), read).await.expect("held");
            String::from_utf8_lossy(&answer).into_owned()
        };
        let head = "POST /send HTTP/1.1\r\nhost: a\r\ncontent-length: 4\r\n\r\n";
        let push = "GET /push HTTP/1.1\r\nhost: a\r\nconnection: upgrade\r\n\
            upgrade: websocket\r\nsec-websocket-version: 13\r\n\
            sec-websocket-key: AAAAAAAAAAAAAAAAAAAAAA==\r\n\r\n";
        let (stops, goes_on, pushes) = ([head, "a"], [head, "a", "b", "c", "d"], [push]);
        let (half, still, going, slow, pushed) = tokio::join!(
            say(&["GET /slow HTTP/1.1\r\nhost:"]),
            say(&stops),
            // Longer than the limit in all, but never still for so long.
            say(&goes_on),
            say(&["GET /slow HTTP/1.1\r\nhost: a\r\n\r\n"]),
            say(&pushes),
        );
        assert!(!half.contains("200 OK"), "{half}");
        assert!(still.contains("400 Bad Request"), "{still}");
        assert!(going.ends_with("abcd"), "{going}");
        assert!(pushed.contains("101 Switching"), "{pushed}");
        assert!(pushed.contains("news"), "{pushed}");
        assert_eq!(slow.matches("part ").count(), 8, "{slow}");
        stop.cancel();
        timeout(Duration::from_secs(5), serving)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn one_port_speaks_both_and_changes_its_certificate() {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = socket.local_addr().unwrap();
        let app = Router::new().route("/", get(seen));
        let pool = PgPool::connect_lazy("postgres://nowhere").unwrap();
        tokio::spawn(serve(socket, pool, app, CancellationToken::new()));
        let ask = async |scheme: &str, trusted: Option<&CertificateDer<'static>>| {
            let mut client = reqwest::Client::builder()
                .no_proxy()
                .resolve("heya.test", at);
            if let Some(der) = trusted {
                let der = reqwest::Certificate::from_der(der).unwrap();
                client = client.tls_certs_only([der]);
            }
            let url = format!("{scheme}://heya.test:{}/", at.port());
            client.build().unwrap().get(url).send().await?.text().await
        };

        // A connection that says nothing holds nobody up.
        let _silent = TcpStream::connect(at).await.unwrap();
        assert_eq!(ask("http", None).await.unwrap(), "127.0.0.1 false");
        let (first, key) = certificate("heya.test");
        assert!(ask("https", Some(&first)).await.is_err());

        use_config(Some(config(vec![first.clone()], key).unwrap()));
        assert_eq!(ask("https", Some(&first)).await.unwrap(), "127.0.0.1 true");
        assert_eq!(ask("http", None).await.unwrap(), "127.0.0.1 false");

        let (second, key) = certificate("heya.test");
        use_config(Some(config(vec![second.clone()], key).unwrap()));
        assert_eq!(ask("https", Some(&second)).await.unwrap(), "127.0.0.1 true");
        assert!(ask("https", Some(&first)).await.is_err());

        // A broken handshake ends that connection only.
        let mut broken = TcpStream::connect(at).await.unwrap();
        broken.write_all(&[HANDSHAKE, 9, 9, 9, 9, 9]).await.unwrap();
        let _ = broken.read_to_end(&mut Vec::new()).await;
        assert_eq!(ask("http", None).await.unwrap(), "127.0.0.1 false");
    }

    #[test]
    fn active_connection_limits_allow_home_bursts_and_cap_strangers() {
        let limits = ActiveLimits::new(MAX_TALKING, MAX_PER_ADDRESS);
        let home: IpAddr = "192.168.1.50".parse().unwrap();
        let other: IpAddr = "198.51.100.7".parse().unwrap();
        let mut held = Vec::new();
        for _ in 0..MAX_PER_ADDRESS {
            held.push(limits.admit(home).expect("within per-address limit"));
        }
        assert!(limits.admit(home).is_none(), "per-address cap enforced");
        // Another address is unaffected.
        let permit = limits.admit(other).expect("other address still allowed");
        drop(held.pop());
        assert!(limits.admit(home).is_some(), "slot freed on drop");
        drop(permit);
        drop(held);
    }
}
