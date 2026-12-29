//! Pictures for apps that never say who asks for one.
//!
//! Jellyfin gives pictures to anybody who knows the ID of a title, so some apps
//! send neither a token nor the tag of the picture. Heya gives them one when a
//! sign-in of these apps, which still lives, was used from the same network
//! address within the last hour. Several accounts can share an address, and nobody
//! can say which of them asks. So all of them must be allowed to see the title.
//!
//! This is only kept in memory. An app asks for lists with its token before it
//! shows their pictures, so after a start the server knows it again at once.

use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{LazyLock, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use axum::{extract::FromRequestParts, http::request::Parts};
use sqlx::PgPool;

use super::{
    answer::{Answer, Refusal},
    session::Caller,
};
use crate::http::sign_in::Peer;

const KEPT: Duration = Duration::from_secs(60 * 60);
const ADDRESSES: usize = 4096;

/// The digests of the sign-ins at one address, and when each was used last.
type SignIns = HashMap<Vec<u8>, Instant>;

static SEEN: LazyLock<Mutex<HashMap<String, SignIns>>> = LazyLock::new(Mutex::default);

fn seen() -> MutexGuard<'static, HashMap<String, SignIns>> {
    SEEN.lock().unwrap_or_else(|error| error.into_inner())
}

fn note(seen: &mut HashMap<String, SignIns>, place: String, digest: &[u8], now: Instant) {
    let fresh = |at: &Instant| now.saturating_duration_since(*at) < KEPT;
    if seen.len() >= ADDRESSES && !seen.contains_key(&place) {
        seen.retain(|_, here| here.values().any(fresh));
        if seen.len() >= ADDRESSES {
            return;
        }
    }
    let here = seen.entry(place).or_default();
    here.retain(|_, at| fresh(at));
    here.insert(digest.to_vec(), now);
}

/// Where a request comes from, when that is known.
pub(super) struct Place(Option<String>);

impl<S: Sync> FromRequestParts<S> for Place {
    type Rejection = Infallible;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        Ok(Self(Peer::place(parts)))
    }
}

impl Place {
    /// An app signed in here, or showed the token of this sign-in.
    pub(super) fn heard(self, digest: &[u8]) {
        if let Some(place) = self.0 {
            note(&mut seen(), place, digest, Instant::now());
        }
    }
}

/// An app showed the token of this sign-in.
pub(super) fn heard(parts: &Parts, digest: &[u8]) {
    Place(Peer::place(parts)).heard(digest);
}

/// One living sign-in of each account that uses an app at the address of this
/// request. Never an empty list.
pub(super) async fn callers(pool: &PgPool, parts: &Parts) -> Answer<Vec<Caller>> {
    let place = Peer::place(parts).ok_or(Refusal::SignedOut)?;
    let digests: Vec<Vec<u8>> = seen()
        .get(&place)
        .into_iter()
        .flatten()
        .filter(|(_, at)| at.elapsed() < KEPT)
        .map(|(digest, _)| digest.clone())
        .collect();
    if digests.is_empty() {
        return Err(Refusal::SignedOut);
    }
    let has_age_limited: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT FROM account_sessions s
             JOIN accounts a ON a.id=s.account_id
             WHERE s.token_hash=ANY($1) AND s.app='jellyfin' AND a.max_age IS NOT NULL
         )",
    )
    .bind(&digests)
    .fetch_one(pool)
    .await?;
    if has_age_limited {
        return Err(Refusal::SignedOut);
    }
    let living: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT DISTINCT ON (account_id) token_hash FROM account_sessions
         WHERE token_hash=ANY($1) AND app='jellyfin' AND revoked_at IS NULL AND expires_at>now()
         ORDER BY account_id",
    )
    .bind(digests)
    .fetch_all(pool)
    .await?;
    let mut callers = Vec::new();
    for digest in living {
        match Caller::with_digest(pool, digest).await {
            Ok(caller) => {
                if caller.rights.age.max_age.is_some() {
                    return Err(Refusal::SignedOut);
                }
                callers.push(caller);
            }
            // The account was disabled.
            Err(Refusal::SignedOut) => {}
            Err(other) => return Err(other),
        }
    }
    if callers.is_empty() {
        return Err(Refusal::SignedOut);
    }
    Ok(callers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sign_in_counts_at_its_address_for_sixty_minutes_renewed_by_use() {
        assert_eq!(KEPT, Duration::from_secs(60 * 60));
        let mut seen = HashMap::new();
        let start = Instant::now();
        note(&mut seen, "a".into(), &[1], start);
        note(&mut seen, "b".into(), &[2], start);
        assert_eq!((seen["a"].len(), seen["b"].len()), (1, 1));
        note(&mut seen, "a".into(), &[3], start + KEPT / 2);
        assert_eq!(seen["a"].len(), 2);
        // Renewing [3] keeps it alive while [1] expires after 60 minutes.
        note(&mut seen, "a".into(), &[3], start + KEPT);
        assert_eq!(seen["a"].keys().collect::<Vec<_>>(), [&vec![3]]);
    }

    #[test]
    fn many_addresses_do_not_use_up_the_memory() {
        let mut seen = HashMap::new();
        let start = Instant::now();
        for number in 0..ADDRESSES + 5 {
            note(&mut seen, number.to_string(), &[1], start);
        }
        assert_eq!(seen.len(), ADDRESSES);
        note(&mut seen, "later".into(), &[1], start + KEPT);
        assert_eq!(seen.len(), 1);
    }
}
