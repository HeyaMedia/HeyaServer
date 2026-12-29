//! How fast the way to an app is. Apps ask before they choose a quality.

use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex, MutexGuard},
};

use axum::{
    body::{Body, Bytes},
    http::{HeaderValue, header},
    response::{IntoResponse, Response},
};
use futures_util::stream;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    answer::{Answer, Refusal},
    params::Params,
    session::Caller,
};

const MOST: usize = 10_000_000;
const USUAL: usize = 102_400;

/// Sign-ins that are measuring now.
static BUSY: LazyLock<Mutex<HashSet<Uuid>>> = LazyLock::new(Mutex::default);
fn busy() -> MutexGuard<'static, HashSet<Uuid>> {
    BUSY.lock().unwrap_or_else(|e| e.into_inner())
}

struct Turn(Uuid);
impl Turn {
    fn take(session: Uuid) -> Option<Self> {
        busy().insert(session).then(|| Self(session))
    }
}
impl Drop for Turn {
    fn drop(&mut self) {
        busy().remove(&self.0);
    }
}

/// 64 KB that do not get smaller on the way. They mean nothing.
static BLOCK: LazyLock<Bytes> = LazyLock::new(|| {
    let part = |n: u32| Sha256::digest(n.to_be_bytes());
    (0..2048).flat_map(part).collect::<Vec<u8>>().into()
});

pub(super) async fn read(caller: Caller, params: Params) -> Answer<Response> {
    let size = match params.get("size") {
        Some(size) => size.parse().map_err(|_| Refusal::Invalid("size"))?,
        None => USUAL,
    };
    if !(1..=MOST).contains(&size) {
        return Err(Refusal::Invalid("size"));
    }
    let turn = Turn::take(caller.session).ok_or(Refusal::Unavailable)?;
    // The turn ends with the answer, also when the app goes away.
    let body = Body::from_stream(stream::unfold((size, turn), |(left, turn)| async move {
        let part = BLOCK.slice(..left.min(BLOCK.len()));
        let left = left - part.len();
        (!part.is_empty()).then_some((Ok::<_, std::convert::Infallible>(part), (left, turn)))
    }));
    let headers = [
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        ),
        (
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store, no-transform"),
        ),
        (header::CONTENT_LENGTH, HeaderValue::from(size)),
    ];
    Ok((headers, body).into_response())
}

#[cfg(test)]
#[test]
fn a_sign_in_measures_once_at_a_time() {
    let session = Uuid::from_u128(77);
    let turn = Turn::take(session).unwrap();
    assert!(Turn::take(session).is_none());
    drop(turn);
    assert!(Turn::take(session).is_some());
    assert_eq!(BLOCK.len(), 1 << 16);
}
