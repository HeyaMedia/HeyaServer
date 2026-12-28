//! Sign in on a television with a code. The app shows six digits, and somebody
//! who is signed in to Heya types them and allows the device.
//!
//! The codes live in memory: after a restart an app asks for a new one.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode},
};
use rand_core::{OsRng, RngCore};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    answer::{Answer, Refusal, time},
    near,
    params::Params,
    session::{self, Device},
};
use crate::{
    account::{self, App},
    http::{
        ApiError,
        client::{SignedIn, hidden},
        network::Asked,
    },
};

/// How long a code can be typed, and used after that.
const LIFE: Duration = Duration::from_secs(5 * 60);
/// Anybody can ask for a code, so there are only so many.
const MOST: usize = 64;
const MOST_OF_ADDRESS: usize = 8;
/// Wrong codes of one account within [`LIFE`].
const GUESSES: u32 = 10;

/// Who allowed a device.
#[derive(Clone, Copy)]
struct Allowed {
    account: Uuid,
    session: Uuid,
}

struct Open {
    code: String,
    /// The digest of the secret by which the app asks. Only the app has it.
    secret: Vec<u8>,
    device: Device,
    address: Option<String>,
    /// Whether it asks from a home network.
    home: bool,
    at: Instant,
    added: crate::Timestamp,
    allowed: Option<Allowed>,
}

impl Open {
    /// What the app reads about its own code.
    fn told(&self, secret: &str) -> Value {
        let text = |part: &Option<String>| part.clone().unwrap_or_default();
        json!({
            "Authenticated": self.allowed.is_some(),
            "Secret": secret,
            "Code": self.code,
            "DeviceId": text(&self.device.id),
            "DeviceName": text(&self.device.device),
            "AppName": text(&self.device.client),
            "AppVersion": text(&self.device.version),
            "DateAdded": time(self.added),
        })
    }
}

#[derive(Default)]
struct Codes {
    open: Vec<Open>,
    /// Wrong codes by account, since the first of them.
    wrong: HashMap<Uuid, (u32, Instant)>,
}

static CODES: LazyLock<Mutex<Codes>> = LazyLock::new(Mutex::default);

fn codes() -> MutexGuard<'static, Codes> {
    let mut codes = CODES.lock().unwrap_or_else(PoisonError::into_inner);
    codes.open.retain(|open| open.at.elapsed() < LIFE);
    codes.wrong.retain(|_, (_, since)| since.elapsed() < LIFE);
    codes
}

enum Unfound {
    Wrong,
    TooMany,
}

impl From<Unfound> for ApiError {
    fn from(why: Unfound) -> Self {
        match why {
            Unfound::Wrong => hidden(),
            Unfound::TooMany => Self::new(StatusCode::TOO_MANY_REQUESTS, "too_many_attempts"),
        }
    }
}

impl Codes {
    /// Keep a new code. The oldest one of the same address makes room.
    fn add(
        &mut self,
        device: Device,
        address: Option<String>,
        home: bool,
        secret: &str,
    ) -> Option<&Open> {
        let mut same = self.open.iter().filter(|open| open.address == address);
        if same.clone().count() >= MOST_OF_ADDRESS {
            let oldest = same.next()?.secret.clone();
            self.open.retain(|open| open.secret != oldest);
        }
        if self.open.len() >= MOST {
            // Evict the oldest unapproved code so strangers cannot deny Quick
            // Connect to legitimate televisions.
            if let Some(oldest) = self.open.iter().position(|open| open.allowed.is_none()) {
                self.open.remove(oldest);
            } else {
                return None;
            }
        }
        let code = loop {
            let mut bytes = [0; 4];
            OsRng.fill_bytes(&mut bytes);
            let code = format!("{:06}", u32::from_le_bytes(bytes) % 1_000_000);
            if self.open.iter().all(|open| open.code != code) {
                break code;
            }
        };
        self.open.push(Open {
            code,
            secret: account::digest(secret),
            device,
            address,
            home,
            at: Instant::now(),
            added: chrono::Utc::now(),
            allowed: None,
        });
        self.open.last()
    }

    fn of_secret(&self, secret: &str) -> Option<usize> {
        let secret = account::digest(secret);
        self.open.iter().position(|open| open.secret == secret)
    }

    /// The code that an account typed and nobody has allowed yet.
    fn typed(&mut self, account: Uuid, code: &str) -> Result<&mut Open, Unfound> {
        let (wrong, _) = self.wrong.entry(account).or_insert((0, Instant::now()));
        if *wrong >= GUESSES {
            return Err(Unfound::TooMany);
        }
        let found = self
            .open
            .iter_mut()
            .find(|open| open.allowed.is_none() && open.code == code);
        if found.is_none() {
            *wrong += 1;
        }
        found.ok_or(Unfound::Wrong)
    }
}

pub(super) async fn enabled() -> Json<bool> {
    Json(true)
}

/// A new code for an app that is not signed in.
pub(super) async fn start(Asked(client): Asked, headers: HeaderMap) -> Answer<Json<Value>> {
    let device = Device::sent(&headers).ok_or(Refusal::Invalid("Authorization"))?;
    let address = client.address.map(|ip| ip.to_string());
    let secret = account::token();
    let mut codes = codes();
    let open = codes
        .add(device, address, client.home, &secret)
        .ok_or(Refusal::Unavailable)?;
    Ok(Json(open.told(&secret)))
}

/// Apps ask this every few seconds until the device is allowed.
pub(super) async fn state(request: Request) -> Answer<Json<Value>> {
    let params = Params::read(request.uri().query().unwrap_or_default());
    let secret = params.get("secret").ok_or(Refusal::Invalid("secret"))?;
    let codes = codes();
    let at = codes.of_secret(secret).ok_or(Refusal::Missing)?;
    Ok(Json(codes.open[at].told(secret)))
}

#[derive(Deserialize)]
struct Proof {
    #[serde(rename = "Secret", alias = "secret")]
    secret: String,
}

/// The sign-in itself. A code works once.
pub(super) async fn sign_in(place: near::Place, State(pool): State<PgPool>, body: Bytes) -> Answer {
    let Proof { secret } =
        serde_json::from_slice(&body).map_err(|_| Refusal::Invalid("request"))?;
    let (allowed, device) = {
        let mut codes = codes();
        let at = codes.of_secret(&secret).ok_or(Refusal::SignedOut)?;
        let allowed = codes.open[at].allowed.ok_or(Refusal::SignedOut)?;
        (allowed, codes.open.swap_remove(at).device)
    };
    let token = account::admit(
        &pool,
        allowed.account,
        allowed.session,
        App::Jellyfin,
        device.label(),
    )
    .await?
    .ok_or(Refusal::SignedOut)?;
    session::welcome(&pool, place, token).await
}

#[derive(Deserialize, JsonSchema)]
pub(in crate::http) struct Typed {
    /// The six digits that the device shows.
    code: String,
}

/// A device that waits to be allowed.
#[derive(Serialize, JsonSchema)]
pub(in crate::http) struct WaitingDevice {
    code: String,
    /// The app's name, as the device says it.
    app: Option<String>,
    /// The device's name, as the device says it.
    device: Option<String>,
    /// Where the device asks from.
    address: Option<String>,
    /// Whether that is a home network of the server.
    home: bool,
    /// The code ends then.
    expires_at: crate::Timestamp,
}

pub(in crate::http) async fn look(
    SignedIn(session): SignedIn,
    Path(Typed { code }): Path<Typed>,
) -> Result<Json<WaitingDevice>, ApiError> {
    let mut codes = codes();
    let open = codes.typed(session.user, &code)?;
    Ok(Json(WaitingDevice {
        code,
        app: open.device.client.clone(),
        device: open.device.device.clone(),
        address: open.address.clone(),
        home: open.home,
        expires_at: open.added + LIFE,
    }))
}

pub(in crate::http) async fn allow(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(Typed { code }): Path<Typed>,
) -> Result<StatusCode, ApiError> {
    codes().typed(session.user, &code)?.allowed = Some(Allowed {
        account: session.user,
        session: session.id,
    });
    let mut conn = pool.acquire().await?;
    crate::db::audit(
        &mut conn,
        Some(session.user),
        "account.device_allowed",
        session.user,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(codes: &mut Codes, address: &str, secret: &str) -> String {
        let open = codes.add(Device::default(), Some(address.into()), true, secret);
        open.unwrap().code.clone()
    }

    #[test]
    fn a_code_can_be_typed_until_it_is_allowed() {
        let mut codes = Codes::default();
        let code = add(&mut codes, "192.0.2.1", "one");
        assert!(code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()));
        let [account, session] = [1, 2].map(Uuid::from_u128);
        codes.typed(account, &code).ok().unwrap().allowed = Some(Allowed { account, session });
        assert!(matches!(codes.typed(account, &code), Err(Unfound::Wrong)));
        assert!(codes.of_secret("one").is_some() && codes.of_secret(&code).is_none());
    }

    #[test]
    fn guesses_and_codes_are_limited() {
        let mut codes = Codes::default();
        let code = add(&mut codes, "192.0.2.1", "one");
        let [guesser, other] = [1, 2].map(Uuid::from_u128);
        for _ in 0..GUESSES {
            assert!(matches!(codes.typed(guesser, "no"), Err(Unfound::Wrong)));
        }
        assert!(matches!(codes.typed(guesser, &code), Err(Unfound::TooMany)));
        assert!(codes.typed(other, &code).is_ok());

        // One address replaces its own oldest code and no other's.
        for n in 0..MOST_OF_ADDRESS {
            add(&mut codes, "192.0.2.2", &format!("two {n}"));
        }
        add(&mut codes, "192.0.2.2", "two more");
        assert_eq!(codes.open.len(), 1 + MOST_OF_ADDRESS);
        assert!(codes.of_secret("two 0").is_none() && codes.of_secret("one").is_some());
        for n in codes.open.len()..MOST {
            add(&mut codes, &format!("198.51.100.{n}"), &format!("many {n}"));
        }
        // Filling the pool with unapproved codes evicts the oldest unapproved
        // code so strangers cannot lock out a legitimate television.
        let fresh = codes.add(Device::default(), Some("203.0.113.1".into()), false, "last");
        assert!(fresh.is_some());
        assert!(codes.of_secret("one").is_none());
        assert!(codes.of_secret("last").is_some());
        assert_eq!(codes.open.len(), MOST);
        // Only if every slot is actively approved is a new code refused.
        for open in &mut codes.open {
            open.allowed = Some(Allowed {
                account: other,
                session: other,
            });
        }
        assert!(
            codes
                .add(
                    Device::default(),
                    Some("203.0.113.2".into()),
                    false,
                    "blocked"
                )
                .is_none()
        );
    }
}
