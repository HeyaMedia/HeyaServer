//! Whether this server can be reached from the internet. heya.media tells the
//! public address and tries one port there. While that check runs, and only
//! then, this server answers its question with a proof.
use std::{
    net::{IpAddr, Ipv4Addr},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    Json,
    extract::Query,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use rand_core::{OsRng, RngCore};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use super::{ApiError, Problem, client::hidden};

const SERVICE: &str = "https://heya.media/v1/reach";
/// How long the server answers for one check.
const OPEN: Duration = Duration::from_secs(15);
/// The service waits 5 s for the port, and changes may take 10 s here.
const WAIT: Duration = Duration::from_secs(9);

type Secret = [u8; 32];
static CHECK: Mutex<Option<(Secret, Instant)>> = Mutex::new(None);

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/server/reach",
        get_with(answer, |op| {
            op.id("serverReach")
                .tag("Service")
                .summary("Answer the check of a port from outside")
                .description("For heya.media, and only while an administrator checks a port. At any other time it is `not_found`.")
                .response::<200, String>()
                .response::<400, Json<Problem>>()
                .response::<404, Json<Problem>>()
        }),
    )
}

/// What heya.media says about this server.
#[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub(super) struct Reach {
    /// The public IPv4 address. Null when heya.media cannot tell.
    address: Option<IpAddr>,
    /// Whether this server answered at the port. Null means that nobody can
    /// tell from there.
    open: Option<bool>,
    /// heya.media asked from the same public address. Then `open` shows that
    /// the router forwards the port, and not that others get through.
    same_address: Option<bool>,
    /// Whether the own domain has the public address. Null when it was not
    /// asked for. Behind the proxy of Cloudflare it is false.
    #[serde(default)]
    leads_here: Option<bool>,
    /// Whether this server answered over HTTPS with a valid certificate for the
    /// own domain. Null when that was not asked for, or nobody can tell.
    #[serde(default)]
    secure: Option<bool>,
}

/// Ends the check when it goes, also when the request is given up.
struct Check(Secret);
impl Check {
    fn start(now: Instant) -> Option<Self> {
        let mut check = CHECK.lock().unwrap_or_else(PoisonError::into_inner);
        if check.is_some_and(|(_, since)| now.duration_since(since) < OPEN) {
            return None;
        }
        let mut secret = [0; 32];
        OsRng.fill_bytes(&mut secret);
        *check = Some((secret, now));
        Some(Self(secret))
    }
}
impl Drop for Check {
    fn drop(&mut self) {
        let mut check = CHECK.lock().unwrap_or_else(PoisonError::into_inner);
        if check.is_some_and(|(secret, _)| secret == self.0) {
            *check = None;
        }
    }
}

/// The ports that heya.media tries.
fn may_try(port: u16) -> bool {
    matches!(port, 80 | 443 | 1024..)
}

async fn ask(question: &serde_json::Value) -> reqwest::Result<reqwest::Response> {
    let service = std::env::var("HEYA_TEST_REACH_URL").unwrap_or_else(|_| SERVICE.into());
    // A proxy would show its own address, and routers forward IPv4 ports.
    crate::outbound::direct()
        .local_address(IpAddr::from(Ipv4Addr::UNSPECIFIED))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(WAIT)
        .build()?
        .post(service)
        .json(question)
        .send()
        .await
}

/// The public IPv4 address of this server, as heya.media sees it.
pub(super) async fn public_address() -> reqwest::Result<Option<IpAddr>> {
    let answer = ask(&serde_json::json!({})).await?.error_for_status()?;
    Ok(answer.json::<Reach>().await?.address)
}

/// Ask heya.media for the public address and to try `port` there, and the
/// domain too when there is one.
pub(super) async fn check(port: u16, domain: Option<String>) -> Result<Reach, ApiError> {
    if !may_try(port) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_port"));
    }
    if crate::outbound::offline() {
        return Err(ApiError::new(StatusCode::CONFLICT, "offline"));
    }
    let running = || ApiError::new(StatusCode::CONFLICT, "check_running");
    let check = Check::start(Instant::now()).ok_or_else(running)?;
    let failed = |error: reqwest::Error| {
        // Without the address of the service, which is in every message.
        tracing::warn!(error = %error.without_url(), "could not check a port from outside");
        ApiError::new(StatusCode::BAD_GATEWAY, "check_unavailable")
    };
    let mut question = serde_json::json!({ "port": port, "secret": hex::encode(check.0) });
    if let Some(domain) = domain {
        question["name"] = domain.into();
    }
    let answer = ask(&question).await.map_err(failed)?;
    if answer.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_requests",
        ));
    }
    let answer = answer.error_for_status().map_err(failed)?;
    answer.json().await.map_err(failed)
}

#[derive(Deserialize, JsonSchema)]
struct Question {
    /// 32 bytes as 64 lower-case hex digits.
    challenge: String,
}

async fn answer(Query(question): Query<Question>) -> Result<Response, ApiError> {
    let check = *CHECK.lock().unwrap_or_else(PoisonError::into_inner);
    let (secret, _) = check
        .filter(|(_, since)| since.elapsed() < OPEN)
        .ok_or_else(hidden)?;
    let proof = proof(&secret, &question.challenge)
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid_input"))?;
    // A cache must not answer the next check.
    Ok(([(header::CACHE_CONTROL, "no-store")], proof).into_response())
}

fn proof(secret: &Secret, challenge: &str) -> Option<String> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(challenge, &mut bytes).ok()?;
    let mut hash = Sha256::new();
    hash.update(b"heya-reach-v1");
    hash.update(secret);
    hash.update(bytes);
    Some(hex::encode(hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_proof_is_the_one_that_the_service_expects() {
        let mut hash = Sha256::new();
        hash.update([b"heya-reach-v1".as_slice(), &[0xab; 32], &[0x0f; 32]].concat());
        let expected = hex::encode(hash.finalize());
        assert_eq!(proof(&[0xab; 32], &"0f".repeat(32)), Some(expected));
        for wrong in ["", "0f", &"0f".repeat(33), &"xx".repeat(32)] {
            assert_eq!(proof(&[0; 32], wrong), None);
        }
    }

    #[test]
    fn one_check_runs_at_a_time_and_ends_by_itself() {
        let now = Instant::now();
        let first = Check::start(now).unwrap();
        assert!(Check::start(now).is_none());
        let later = Check::start(now + OPEN).unwrap();
        // The end of a late one leaves the new one alone.
        drop(first);
        assert!(CHECK.lock().unwrap().is_some());
        drop(later);
        assert!(CHECK.lock().unwrap().is_none());
    }

    #[test]
    fn ports_of_other_services_are_not_tried() {
        for port in [80, 443, 1024, 3070, 65535] {
            assert!(may_try(port));
        }
        for port in [0, 22, 25, 1023] {
            assert!(!may_try(port));
        }
    }
}
