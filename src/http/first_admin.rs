//! The first administrator, made from a browser. Open only while no account
//! exists, and only with the code that this process printed when it started.

use std::{
    collections::VecDeque,
    sync::{LazyLock, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use aide::axum::{ApiRouter, routing::get_with};
use axum::{Json, extract::State, http::StatusCode};
use rand_core::{OsRng, RngCore};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use super::{ApiError, Problem};
use crate::account;

/// Crockford base 32: no letters that pass for digits.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// 16 characters of 5 bits each are 80 bits.
const LENGTH: usize = 16;
const TRIES: usize = 5;
const WINDOW: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Setup {
    /// The digest of the code. The code itself is only in the log.
    code: Option<[u8; 32]>,
    tries: VecDeque<Instant>,
}

impl Setup {
    /// A new code, as it is shown.
    fn issue(&mut self) -> String {
        let mut random = [0; LENGTH];
        OsRng.fill_bytes(&mut random);
        let code: String = random
            .iter()
            .map(|byte| char::from(ALPHABET[usize::from(byte % 32)]))
            .collect();
        self.code = Some(digest(&code));
        let groups: Vec<_> = (0..LENGTH).step_by(4).map(|at| &code[at..at + 4]).collect();
        groups.join("-")
    }

    /// Whether the code is right. The right one always works, so that nobody
    /// can lock the owner out. `None` for a wrong one after too many wrong
    /// tries in one minute.
    fn check(&mut self, typed: &str, now: Instant) -> Option<bool> {
        while self
            .tries
            .front()
            .is_some_and(|at| now.duration_since(*at) >= WINDOW)
        {
            self.tries.pop_front();
        }
        let typed = digest(typed);
        // Every byte is compared, however early the first difference is.
        let right = self.code.is_some_and(|code| {
            std::hint::black_box(
                code.iter()
                    .zip(typed)
                    .fold(0, |differences, (a, b)| differences | (a ^ b)),
            ) == 0
        });
        if right {
            return Some(true);
        }
        if self.tries.len() >= TRIES {
            return None;
        }
        self.tries.push_back(now);
        Some(false)
    }
}

/// The digest of a code as a person may type it.
fn digest(code: &str) -> [u8; 32] {
    let code: String = code
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .map(|c| match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        })
        .collect();
    Sha256::digest(code).into()
}

static SETUP: LazyLock<Mutex<Setup>> = LazyLock::new(Mutex::default);

fn setup() -> MutexGuard<'static, Setup> {
    SETUP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

async fn populated(pool: impl sqlx::PgExecutor<'_>) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT FROM accounts)")
        .fetch_one(pool)
        .await
}

/// Print the code of this start, while no account exists.
pub(crate) async fn announce(pool: &PgPool) -> anyhow::Result<()> {
    if !populated(pool).await? {
        let code = setup().issue();
        // The owner reads the code here. It must not be kept where the API reads lines.
        tracing::warn!(
            target: crate::journal::TERMINAL_ONLY,
            "No account exists. Create the first administrator in the app with this one-time code: {code}"
        );
    }
    Ok(())
}

fn gone() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found")
}

#[derive(Serialize, JsonSchema)]
struct SetupState {
    /// Always true. The address answers 404 once an account exists.
    needed: bool,
}

async fn state(State(pool): State<PgPool>) -> Result<Json<SetupState>, ApiError> {
    if populated(&pool).await? {
        return Err(gone());
    }
    Ok(Json(SetupState { needed: true }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FirstAdministrator {
    /// The one-time code from the server log. Dashes and case do not count.
    code: String,
    username: String,
    password: String,
}

async fn create(
    State(pool): State<PgPool>,
    Json(input): Json<FirstAdministrator>,
) -> Result<StatusCode, ApiError> {
    if populated(&pool).await? {
        return Err(gone());
    }
    match setup().check(&input.code, Instant::now()) {
        None => {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_attempts",
            ));
        }
        Some(false) => return Err(ApiError::new(StatusCode::FORBIDDEN, "wrong_code")),
        Some(true) => {}
    }
    let name = input.username;
    if !account::valid_username(&name) || account::validate_new_password(&input.password).is_err() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_input"));
    }
    let password = input.password;
    let hash = tokio::task::spawn_blocking(move || account::hash(&password))
        .await
        .map_err(ApiError::unavailable)?
        .map_err(ApiError::unavailable)?;

    let mut tx = pool.begin().await?;
    // Two requests, or one and `heya setup`, must not both see no account.
    sqlx::query("LOCK TABLE accounts IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    if populated(&mut *tx).await? {
        return Err(gone());
    }
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(username,password_hash,is_admin) VALUES ($1,$2,true) RETURNING id",
    )
    .bind(name)
    .bind(hash)
    .fetch_one(&mut *tx)
    .await?;
    crate::rights::set_all_libraries(&mut tx, id, true).await?;
    crate::library::markers::online::start_enabled(&mut tx).await?;
    crate::db::audit(&mut tx, Some(id), "account.first_administrator", id).await?;
    tx.commit().await?;
    setup().code = None;
    Ok(StatusCode::CREATED)
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/setup",
        get_with(state, |op| {
            op.id("setupState")
                .tag("Sessions")
                .summary("Whether the first administrator has to be created")
                .response::<200, Json<SetupState>>()
                .response::<404, Json<Problem>>()
        })
        .post_with(create, |op| {
            op.id("createFirstAdministrator")
                .tag("Sessions")
                .summary("Create the first administrator with the code from the server log")
                .response::<201, ()>()
                .response::<400, Json<Problem>>()
                .response::<403, Json<Problem>>()
                .response::<404, Json<Problem>>()
                .response::<429, Json<Problem>>()
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn right_code_always_works_and_wrong_ones_are_limited() {
        let mut setup = Setup::default();
        let code = setup.issue();
        let now = Instant::now();
        for _ in 0..TRIES {
            assert_eq!(setup.check("wrong", now), Some(false));
        }
        assert_eq!(setup.check("wrong", now), None);
        // Typed without dashes and in lower case.
        let typed = code.replace('-', "").to_lowercase();
        assert_eq!(setup.check(&typed, now), Some(true));
        assert_eq!(setup.check("wrong", now + WINDOW), Some(false));
        // A used code.
        setup.code = None;
        assert_eq!(setup.check(&code, now + WINDOW), Some(false));
    }
}
