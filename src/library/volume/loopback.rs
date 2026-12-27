//! FFmpeg and FFprobe read network files from a private HTTP server on
//! 127.0.0.1. Each lease names one checked file under a random token that
//! stops working when the lease drops. No session or credential is involved,
//! and the public API router never serves these routes.
use std::{
    collections::HashMap,
    net::Ipv4Addr,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::StreamExt;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use tokio::sync::{OnceCell, Semaphore};

use super::{Error, Volume, outage, range};

const CONNECTIONS: usize = 32;
const NAME: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'.')
    .remove(b'-')
    .remove(b'_')
    .remove(b'~');

struct Server {
    origin: String,
    grants: Mutex<HashMap<String, Weak<Grant>>>,
    slots: Semaphore,
}

static SERVER: OnceCell<Server> = OnceCell::const_new();

struct Grant {
    token: String,
    volume: Volume,
    path: PathBuf,
    stamp: String,
    /// The storage went away while something read the file.
    lost: AtomicBool,
    /// Any read failed, so a program may have seen only a part.
    failed: AtomicBool,
    /// Bytes were handed out, or the storage said why there are none.
    answered: AtomicBool,
    /// The whole file, once something read it ahead.
    held: OnceLock<Bytes>,
}

impl Drop for Grant {
    fn drop(&mut self) {
        if let Some(server) = SERVER.get() {
            server.grants.lock().unwrap().remove(&self.token);
        }
    }
}

/// Keeps one file's URL valid. The token is removed with the last clone.
#[derive(Clone)]
pub(crate) struct Lease {
    url: Arc<str>,
    grant: Arc<Grant>,
}

impl Lease {
    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    /// Whether what a program says about this file can be believed: the
    /// storage did not go away, and the file was reached at all.
    pub(super) fn read(&self) -> bool {
        !self.grant.lost.load(Relaxed) && self.grant.answered.load(Relaxed)
    }

    /// The file itself, for a reader within Heya. It must still be this version.
    pub(super) async fn file(&self) -> Result<super::File, Error> {
        let file = self
            .grant
            .volume
            .handy(&self.grant.path, &self.grant.stamp)
            .await?;
        self.grant.answered.store(true, Relaxed);
        Ok(file)
    }

    /// Read the whole file into memory. Programs then read it from there, however
    /// often they open it. It is one pass over the disk.
    pub(super) async fn hold(&self) -> Result<(), Error> {
        if self.grant.held.get().is_some() {
            return Ok(());
        }
        let file = self.file().await?;
        let size = file.size();
        let mut bytes = Vec::with_capacity(size as usize);
        let mut stream = file.stream(0, size).await?;
        while let Some(chunk) = stream.next().await {
            bytes.extend_from_slice(&chunk?);
        }
        if bytes.len() as u64 != size {
            return Err(Error::Changed);
        }
        let _ = self.grant.held.set(bytes.into());
        Ok(())
    }

    pub(super) fn failed(&self) -> bool {
        self.grant.failed.load(Relaxed)
    }
}

async fn server() -> Result<&'static Server, Error> {
    SERVER
        .get_or_try_init(|| async {
            let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            listener.set_nonblocking(true)?;
            let origin = format!("http://{}", listener.local_addr()?);
            let routes = Router::new().route("/{token}/{name}", get(serve));
            let served = async move {
                let served = async {
                    let listener = tokio::net::TcpListener::from_std(listener)?;
                    axum::serve(listener, routes).await
                };
                if let Err(error) = served.await {
                    tracing::error!(%error, "media loopback stopped");
                }
            };
            #[cfg(not(test))]
            tokio::spawn(served);
            // Each test has a runtime of its own, and the server outlives them.
            #[cfg(test)]
            std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(served)
            });
            Ok(Server {
                origin,
                grants: Mutex::default(),
                slots: Semaphore::new(CONNECTIONS),
            })
        })
        .await
}

pub(super) async fn lease(volume: Volume, path: PathBuf, stamp: String) -> Result<Lease, Error> {
    let server = server().await?;
    let token = crate::account::token();
    // Keep the extension so FFmpeg can pick a demuxer without probing.
    let name = path.file_name().map_or_else(String::new, |name| {
        utf8_percent_encode(&name.to_string_lossy(), NAME).to_string()
    });
    let url = format!("{}/{token}/{name}", server.origin).into();
    let grant = Arc::new(Grant {
        token: token.clone(),
        volume,
        path,
        stamp,
        lost: AtomicBool::new(false),
        failed: AtomicBool::new(false),
        answered: AtomicBool::new(false),
        held: OnceLock::new(),
    });
    let mut grants = server.grants.lock().unwrap();
    grants.retain(|_, grant| grant.strong_count() > 0);
    grants.insert(token, Arc::downgrade(&grant));
    Ok(Lease { url, grant })
}

async fn serve(
    extract::Path((token, _)): extract::Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(server) = SERVER.get() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let grant = server
        .grants
        .lock()
        .unwrap()
        .get(&token)
        .and_then(Weak::upgrade);
    let Some(grant) = grant else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(slot) = server.slots.acquire().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let held = grant.held.get().cloned();
    let file = match held {
        Some(_) => None,
        None => match grant.volume.handy(&grant.path, &grant.stamp).await {
            Ok(file) => Some(file),
            Err(error) => {
                grant.failed.store(true, Relaxed);
                if matches!(error, Error::Unreachable(_)) {
                    grant.lost.store(true, Relaxed);
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                grant.answered.store(true, Relaxed);
                return StatusCode::NOT_FOUND.into_response();
            }
        },
    };
    let size = match (&file, &held) {
        (Some(file), _) => file.size(),
        (None, held) => held.as_ref().map_or(0, |bytes| bytes.len() as u64),
    };
    // An empty file is broken, and no byte will ever say so.
    if size == 0 {
        grant.answered.store(true, Relaxed);
    }
    let mut response = Response::builder().header(header::ACCEPT_RANGES, "bytes");
    let (start, len) = match headers.get(header::RANGE) {
        Some(value) => {
            let Some((start, end)) = value.to_str().ok().and_then(|v| range(v, size)) else {
                return (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_RANGE, format!("bytes */{size}"))],
                )
                    .into_response();
            };
            response = response
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
            (start, end - start + 1)
        }
        None => (0, size),
    };
    let stream = match (file, held) {
        (Some(file), _) => file.cached_stream(start, len).await,
        // `range` kept both within the size.
        (None, held) => {
            let part = held.map_or_else(Bytes::new, |bytes| {
                bytes.slice(start as usize..(start + len) as usize)
            });
            Ok(futures_util::stream::iter([Ok(part)]).boxed())
        }
    };
    let Ok(stream) = stream else {
        grant.failed.store(true, Relaxed);
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    // Hold the slot and the grant until the transfer ends.
    let body = stream.map(move |chunk| {
        let _ = &slot;
        match &chunk {
            Ok(bytes) if !bytes.is_empty() => grant.answered.store(true, Relaxed),
            Ok(_) => {}
            Err(error) => {
                grant.failed.store(true, Relaxed);
                if outage(error.kind()) {
                    grant.lost.store(true, Relaxed);
                }
            }
        }
        chunk
    });
    response
        .header(header::CONTENT_LENGTH, len)
        .body(Body::from_stream(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
