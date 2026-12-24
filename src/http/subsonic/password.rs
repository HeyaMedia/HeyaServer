//! App passwords. The server makes them, because apps prove that they know a
//! password with a hash that needs its text. Each one belongs to one app on one
//! device, opens these calls only and can be revoked alone.

use rand_core::{OsRng, RngCore};
use sqlx::PgPool;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{SWITCH, session::proves};
use crate::{
    account::App,
    http::{ApiError, client::Session, client::unauthorized},
    smb::secret,
};
use axum::http::StatusCode;

/// Without 0, 1, l and o, which are easy to mistake when someone types them.
const LETTERS: &[u8; 32] = b"abcdefghijkmnpqrstuvwxyz23456789";
/// 100 bits, so nobody finds one by trying, not even from a recorded hash.
const LENGTH: usize = 20;
const MOST: i64 = 20;
const WHAT: &str = "app password";

fn generate() -> Zeroizing<String> {
    let mut bytes = Zeroizing::new([0; LENGTH]);
    OsRng.fill_bytes(&mut bytes[..]);
    // 256 is a multiple of 32, so each letter is as likely as the others.
    Zeroizing::new(
        bytes
            .iter()
            .map(|byte| char::from(LETTERS[usize::from(byte % 32)]))
            .collect(),
    )
}

/// A sealed password opens only for the sign-in and the account it was made for.
fn scope(session: Uuid, account: Uuid) -> Vec<u8> {
    let mut scope = b"heya.subsonic:".to_vec();
    scope.extend_from_slice(session.as_bytes());
    scope.extend_from_slice(account.as_bytes());
    scope
}

/// The digest of the living password of this account that gives this hash.
pub(super) async fn matching(
    pool: &PgPool,
    name: &str,
    hash: &[u8; 16],
    salt: &str,
) -> sqlx::Result<Option<Vec<u8>>> {
    let sealed: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT s.id,s.account_id,p.sealed FROM accounts a
         JOIN account_sessions s ON s.account_id=a.id JOIN app_passwords p ON p.session_id=s.id
         WHERE a.username=$1 AND NOT a.disabled AND s.app='subsonic' AND s.revoked_at IS NULL
           AND s.expires_at>now()
         ORDER BY s.last_seen_at DESC LIMIT $2",
    )
    .bind(name)
    .bind(MOST)
    .fetch_all(pool)
    .await?;
    let mut found = None;
    for (session, account, text) in sealed {
        let password = match secret::open(&scope(session, account), &text, WHAT) {
            Ok(password) => password,
            Err(error) => {
                cannot_open(&error);
                continue;
            }
        };
        if proves(&password, salt, hash)
            && let Ok(password) = std::str::from_utf8(&password)
        {
            found = Some(App::Subsonic.digest(password));
        }
    }
    Ok(found)
}

/// Another server key, for instance after a move without it. The person makes a
/// new password. Apps ask often, so this is said once a day.
fn cannot_open(error: &anyhow::Error) {
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };
    static SAID: Mutex<Option<Instant>> = Mutex::new(None);
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.is_none_or(|at| at.elapsed() > Duration::from_secs(24 * 60 * 60)) {
        *said = Some(Instant::now());
        tracing::error!(%error, "an app password cannot be used. Make a new one for each app");
    }
}

pub(in crate::http) struct Made {
    pub(in crate::http) session: Uuid,
    pub(in crate::http) created_at: crate::Timestamp,
    pub(in crate::http) expires_at: crate::Timestamp,
    pub(in crate::http) password: Zeroizing<String>,
}

/// Make a password for one app. Nothing gives it out again.
pub(in crate::http) async fn make(
    pool: &PgPool,
    session: &Session,
    name: &str,
) -> Result<Made, ApiError> {
    let password = generate();
    let id = Uuid::now_v7();
    let sealed = secret::seal(&scope(id, session.user), password.as_bytes(), WHAT)
        .map_err(ApiError::unavailable)?;
    let mut tx = pool.begin().await?;
    // The lock makes the limit exact and orders this after a password reset or
    // a disabled account, which revoke the sign-in that asks.
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE")
        .bind(session.user)
        .fetch_one(&mut *tx)
        .await?;
    let (signed_in, living, taken): (bool, i64, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT FROM account_sessions s JOIN accounts a ON a.id=s.account_id
                       WHERE s.id=$2 AND s.revoked_at IS NULL AND NOT a.disabled),
                count(*),coalesce(bool_or(device_name=$3),false)
         FROM account_sessions
         WHERE account_id=$1 AND app='subsonic' AND revoked_at IS NULL AND expires_at>now()",
    )
    .bind(session.user)
    .bind(session.id)
    .bind(name)
    .fetch_one(&mut *tx)
    .await?;
    if !signed_in {
        return Err(unauthorized());
    }
    let refused = |code| Err(ApiError::new(StatusCode::CONFLICT, code));
    if !SWITCH.enabled(&mut *tx).await? {
        return refused("not_ready");
    }
    // The number of devices that play at once goes by this name.
    if taken {
        return refused("name_taken");
    }
    if living >= MOST {
        return refused("password_limit");
    }
    let (created_at, expires_at) = sqlx::query_as(
        "INSERT INTO account_sessions(id,token_hash,account_id,device_name,app,expires_at)
         VALUES($1,$2,$3,$4,'subsonic',now()+interval '90 days') RETURNING created_at,expires_at",
    )
    .bind(id)
    .bind(App::Subsonic.digest(&password))
    .bind(session.user)
    .bind(name)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO app_passwords(session_id,sealed) VALUES($1,$2)")
        .bind(id)
        .bind(sealed)
        .execute(&mut *tx)
        .await?;
    crate::db::audit(&mut tx, Some(session.user), "app_password.created", id).await?;
    tx.commit().await?;
    Ok(Made {
        session: id,
        created_at,
        expires_at,
        password,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_is_long_and_easy_to_type() {
        let first = generate();
        assert_eq!(first.len(), LENGTH);
        assert!(first.bytes().all(|byte| LETTERS.contains(&byte)));
        assert_ne!(*first, *generate());
        for mistaken in b"01lo" {
            assert!(!LETTERS.contains(mistaken));
        }
    }

    #[test]
    fn a_password_belongs_to_one_sign_in_of_one_account() {
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        assert_ne!(scope(a, b), scope(b, a));
        assert_ne!(scope(a, a), scope(a, b));
    }
}
