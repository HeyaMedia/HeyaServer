//! Lightweight process counters. Do not retain request URLs or bearer tokens.
use axum::http::StatusCode;
use std::{
    io,
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, ReadBuf};

static REQUESTS: AtomicU64 = AtomicU64::new(0);
static CLIENT_ERRORS: AtomicU64 = AtomicU64::new(0);
static SERVER_ERRORS: AtomicU64 = AtomicU64::new(0);
static ACTIVE: AtomicU64 = AtomicU64::new(0);
static TRANSFERS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);

#[derive(serde::Serialize, schemars::JsonSchema)]
pub(super) struct Traffic {
    requests: u64,
    client_errors: u64,
    server_errors: u64,
    active_transfers: u64,
    transfers: u64,
    /// File bytes read into HTTP responses since this process started.
    media_bytes_read: u64,
}

pub(super) fn snapshot() -> Traffic {
    Traffic {
        requests: REQUESTS.load(Relaxed),
        client_errors: CLIENT_ERRORS.load(Relaxed),
        server_errors: SERVER_ERRORS.load(Relaxed),
        active_transfers: ACTIVE.load(Relaxed),
        transfers: TRANSFERS.load(Relaxed),
        media_bytes_read: BYTES.load(Relaxed),
    }
}

/// Requests and media bytes since this process started.
pub(super) fn totals() -> (u64, u64) {
    (REQUESTS.load(Relaxed), BYTES.load(Relaxed))
}

pub(super) fn record(status: StatusCode) {
    REQUESTS.fetch_add(1, Relaxed);
    if status.is_client_error() {
        CLIENT_ERRORS.fetch_add(1, Relaxed);
    }
    if status.is_server_error() {
        SERVER_ERRORS.fetch_add(1, Relaxed);
    }
}

// Count only bodies that the transport actually polls. HEAD never starts a transfer.
pub(super) struct Transfer<R> {
    reader: R,
    started: bool,
}

impl<R> Transfer<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            started: false,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for Transfer<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.started {
            self.started = true;
            TRANSFERS.fetch_add(1, Relaxed);
            ACTIVE.fetch_add(1, Relaxed);
        }
        let before = buf.filled().len();
        let result = Pin::new(&mut self.reader).poll_read(cx, buf);
        BYTES.fetch_add((buf.filled().len() - before) as u64, Relaxed);
        result
    }
}
impl<R> Drop for Transfer<R> {
    fn drop(&mut self) {
        if self.started {
            ACTIVE.fetch_sub(1, Relaxed);
        }
    }
}
