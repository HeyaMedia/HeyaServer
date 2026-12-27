//! One port for HTTP and HTTPS. A TLS connection begins with a byte that no
//! HTTP request begins with, so the address without TLS stays as it is, and a
//! router or a cluster has to know one port only.
use std::{
    collections::VecDeque,
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, PoisonError, RwLock},
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    extract::{ConnectInfo, Request, connect_info::Connected},
    middleware::Next,
    response::Response,
    serve::{IncomingStream, Listener},
};
use rustls::{
    ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer},
};
use sqlx::PgPool;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::{AbortHandle, JoinHandle},
    time::timeout,
};
use tokio_rustls::{LazyConfigAcceptor, server::TlsStream};

use super::acme;

/// The first byte of a TLS handshake.
const HANDSHAKE: u8 = 0x16;
/// A browser opens connections ahead of their first request.
const FIRST_BYTE: Duration = Duration::from_secs(60);
const TLS: Duration = Duration::from_secs(10);
/// Connections that have not sent anything or are in their handshake.
const WAITING: usize = 1024;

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

/// Who is at the other end, and whether the connection has TLS.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Visitor {
    address: SocketAddr,
    tls: bool,
}

/// Marks a request that came over TLS to this server itself.
#[derive(Clone, Copy)]
pub(super) struct Tls;

impl Connected<IncomingStream<'_, Door>> for Visitor {
    fn connect_info(stream: IncomingStream<'_, Door>) -> Self {
        *stream.remote_addr()
    }
}

/// Tell the handlers the address in the form that they know.
pub(crate) async fn introduce(mut request: Request, next: Next) -> Response {
    let visitor = request.extensions_mut().remove::<ConnectInfo<Visitor>>();
    if let Some(ConnectInfo(visitor)) = visitor {
        request
            .extensions_mut()
            .insert(ConnectInfo(visitor.address));
        if visitor.tls {
            request.extensions_mut().insert(Tls);
        }
    }
    next.run(request).await
}

pub(crate) struct Door {
    address: SocketAddr,
    ready: mpsc::Receiver<(Stream, Visitor)>,
    accepting: JoinHandle<()>,
}

impl Door {
    pub(crate) fn open(socket: TcpListener, pool: PgPool) -> io::Result<Self> {
        let address = socket.local_addr()?;
        let (send, ready) = mpsc::channel(64);
        let accepting = tokio::spawn(accept(socket, send, pool));
        Ok(Self {
            address,
            ready,
            accepting,
        })
    }
}

impl Drop for Door {
    fn drop(&mut self) {
        self.accepting.abort();
    }
}

impl Listener for Door {
    type Io = Stream;
    type Addr = Visitor;
    async fn accept(&mut self) -> (Stream, Visitor) {
        match self.ready.recv().await {
            Some(next) => next,
            // Only when the server ends.
            None => std::future::pending().await,
        }
    }
    fn local_addr(&self) -> io::Result<Visitor> {
        Ok(Visitor {
            address: self.address,
            tls: false,
        })
    }
}

async fn accept(mut socket: TcpListener, ready: mpsc::Sender<(Stream, Visitor)>, pool: PgPool) {
    let mut waiting = Waiting::default();
    loop {
        // Waits and goes on when the computer has no more files to open.
        let (stream, address) = Listener::accept(&mut socket).await;
        // Send the end of an answer at once, and not when the client has
        // confirmed what came before it.
        if let Err(error) = stream.set_nodelay(true) {
            tracing::debug!(%error, "could not send without a delay");
        }
        let (ready, pool) = (ready.clone(), pool.clone());
        let greeting = tokio::spawn(async move {
            if let Some(stream) = greet(stream, &pool).await {
                let tls = matches!(stream, Stream::Tls(_));
                let _ = ready.send((stream, Visitor { address, tls })).await;
            }
        });
        waiting.add(greeting.abort_handle(), WAITING);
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
    use axum::{Router, middleware, routing::get};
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
    async fn one_port_speaks_both_and_changes_its_certificate() {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = socket.local_addr().unwrap();
        let app = Router::new()
            .route("/", get(seen))
            .layer(middleware::from_fn(introduce));
        let door = Door::open(socket, PgPool::connect_lazy("postgres://nowhere").unwrap()).unwrap();
        tokio::spawn(async move {
            let app = app.into_make_service_with_connect_info::<Visitor>();
            axum::serve(door, app).await.unwrap();
        });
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
}
