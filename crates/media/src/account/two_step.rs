//! The second step of an account password sign-in.
use ::hmac::digest::CtOutput;
use rand_core::{OsRng, RngCore};
use ring::hmac;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;
use zeroize::Zeroizing;

const SECRET: &str = "two-step secret";
const WRONG: &str = "account.two_step_wrong_code";
const RECOVERY_COUNT: usize = 10;
const RECOVERY_LENGTH: usize = 16;

#[derive(schemars::JsonSchema, serde::Serialize, sqlx::FromRow)]
#[schemars(
    rename = "TwoStepStatus",
    extend("required" = ["enabled", "since", "recovery_codes_left"])
)]
pub struct Status {
    enabled: bool,
    since: Option<crate::Timestamp>,
    recovery_codes_left: i64,
}

pub async fn status(pool: &PgPool, account: Uuid) -> sqlx::Result<Status> {
    sqlx::query_as(
        "SELECT since IS NOT NULL AS enabled, since,
                (SELECT count(*) FROM account_recovery_codes WHERE account_id=$1 AND used_at IS NULL)
                 AS recovery_codes_left
         FROM (SELECT (SELECT enabled_at FROM account_two_step WHERE account_id=$1) AS since) s",
    )
    .bind(account)
    .fetch_one(pool)
    .await
}

fn scope(account: Uuid) -> Vec<u8> {
    let mut scope = b"heya.two-step:".to_vec();
    scope.extend_from_slice(account.as_bytes());
    scope
}

fn base32(secret: &[u8; 20]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut text = String::with_capacity(32);
    for chunk in secret.as_chunks::<5>().0 {
        let mut bytes = [0; 8];
        bytes[3..].copy_from_slice(chunk);
        let bits = u64::from_be_bytes(bytes);
        for shift in (0..8).rev() {
            text.push(char::from(ALPHABET[((bits >> (shift * 5)) & 31) as usize]));
        }
    }
    text
}

/// The caller holds the account lock. An enabled secret cannot be replaced.
pub async fn start(conn: &mut PgConnection, account: Uuid) -> anyhow::Result<Option<String>> {
    let mut secret = Zeroizing::new([0; 20]);
    OsRng
        .try_fill_bytes(&mut secret[..])
        .map_err(|error| anyhow::anyhow!("could not get random bytes: {error}"))?;
    let sealed = crate::smb::seal(&scope(account), &secret[..], SECRET)?;
    let changed = sqlx::query(
        "INSERT INTO account_two_step(account_id,sealed) VALUES ($1,$2)
         ON CONFLICT(account_id) DO UPDATE SET sealed=$2,started_at=clock_timestamp()
         WHERE account_two_step.enabled_at IS NULL",
    )
    .bind(account)
    .bind(sealed)
    .execute(conn)
    .await?;
    Ok((changed.rows_affected() == 1).then(|| base32(&secret)))
}

#[derive(sqlx::FromRow)]
pub struct Factor {
    sealed: String,
    last_step: Option<i64>,
}

impl Factor {
    /// Keep code checks, recovery changes, and refusals in order per account.
    pub async fn load(
        conn: &mut PgConnection,
        account: Uuid,
        pending: bool,
    ) -> sqlx::Result<Option<Self>> {
        sqlx::query_as(
            "SELECT sealed,last_step FROM account_two_step WHERE account_id=$1
             AND CASE WHEN $2 THEN enabled_at IS NULL
                                   AND started_at>clock_timestamp()-interval '15 minutes'
                      ELSE enabled_at IS NOT NULL END
             FOR UPDATE",
        )
        .bind(account)
        .bind(pending)
        .fetch_optional(conn)
        .await
    }

    /// The caller commits even when the code is refused, to keep the audit row.
    pub async fn check(
        &self,
        conn: &mut PgConnection,
        account: Uuid,
        code: &str,
        allow_recovery: bool,
    ) -> anyhow::Result<Code> {
        // Only requests that passed the password check or hold the setup's
        // interactive sign-in reach here. The audit rows outlive a restart.
        let failures: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE account_id=$1 AND action=$2
             AND created_at>statement_timestamp()-interval '24 hours'",
        )
        .bind(account)
        .bind(WRONG)
        .fetch_one(&mut *conn)
        .await?;
        if failures >= 300 {
            return Ok(Code::Limited);
        }

        if code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit()) {
            let secret = crate::smb::open(&scope(account), &self.sealed, SECRET)?;
            let seconds: i64 =
                sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                    .fetch_one(&mut *conn)
                    .await?;
            if let Some(step) = matching_step(&secret, seconds / 30, code)
                && self.last_step.is_none_or(|last| step > last)
            {
                let changed = sqlx::query(
                    "UPDATE account_two_step SET last_step=$2 WHERE account_id=$1
                     AND (last_step IS NULL OR last_step<$2)",
                )
                .bind(account)
                .bind(step)
                .execute(&mut *conn)
                .await?;
                if changed.rows_affected() == 1 {
                    return Ok(Code::Accepted);
                }
            }
        } else if allow_recovery
            && let Some(digest) = recovery_digest(code)
            && use_recovery(conn, account, digest).await?
        {
            return Ok(Code::Accepted);
        }
        // Use the time of this check, including any wait for the account lock.
        sqlx::query(
            "INSERT INTO audit_log(account_id,action,object_type,object_key,created_at)
             VALUES ($1,$2,'account',$3,clock_timestamp())",
        )
        .bind(account)
        .bind(WRONG)
        .bind(account.to_string())
        .execute(conn)
        .await?;
        Ok(Code::Wrong)
    }
}

pub enum Code {
    Accepted,
    Wrong,
    Limited,
}

fn totp(key: &hmac::Key, step: i64) -> u32 {
    let tag = hmac::sign(key, &step.to_be_bytes());
    let bytes = tag.as_ref();
    let offset = usize::from(bytes[19] & 15);
    let value = u32::from_be_bytes(bytes[offset..offset + 4].try_into().expect("four bytes"));
    value & 0x7fff_ffff
}

fn matching_step(secret: &[u8], current: i64, code: &str) -> Option<i64> {
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret);
    let given = CtOutput::<Sha256>::new(Sha256::digest(code));
    let mut matched = None;
    for step in (current - 1).max(0)..=current + 1 {
        let mut number = totp(&key, step);
        let mut digits = [b'0'; 6];
        for digit in digits.iter_mut().rev() {
            *digit += (number % 10) as u8;
            number /= 10;
        }
        let expected = CtOutput::<Sha256>::new(Sha256::digest(digits));
        if given == expected {
            matched = Some(step);
        }
    }
    matched
}

const RECOVERY_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

fn recovery_digest(code: &str) -> Option<sha2::digest::Output<Sha256>> {
    let mut normalized = Zeroizing::new([0; RECOVERY_LENGTH]);
    let mut length = 0;
    for byte in code.bytes() {
        let byte = byte.to_ascii_uppercase();
        if byte == b'-' || byte == b' ' {
            continue;
        }
        if length == RECOVERY_LENGTH || !RECOVERY_ALPHABET.contains(&byte) {
            return None;
        }
        normalized[length] = byte;
        length += 1;
    }
    (length == RECOVERY_LENGTH).then(|| Sha256::digest(&normalized[..]))
}

async fn use_recovery(
    conn: &mut PgConnection,
    account: Uuid,
    digest: sha2::digest::Output<Sha256>,
) -> sqlx::Result<bool> {
    let digests: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT digest FROM account_recovery_codes WHERE account_id=$1 AND used_at IS NULL",
    )
    .bind(account)
    .fetch_all(&mut *conn)
    .await?;
    let given = CtOutput::<Sha256>::new(digest);
    let mut matched = None;
    for digest in digests {
        if let Ok(expected) = sha2::digest::Output::<Sha256>::try_from(digest.as_slice())
            && given == CtOutput::new(expected)
        {
            matched = Some(digest);
        }
    }
    let Some(digest) = matched else {
        return Ok(false);
    };
    let changed = sqlx::query(
        "UPDATE account_recovery_codes SET used_at=clock_timestamp()
         WHERE account_id=$1 AND digest=$2 AND used_at IS NULL",
    )
    .bind(account)
    .bind(digest)
    .execute(&mut *conn)
    .await?;
    if changed.rows_affected() == 1 {
        crate::db::audit(conn, Some(account), "account.recovery_code_used", account).await?;
        return Ok(true);
    }
    Ok(false)
}

/// Replace the list while holding the factor lock.
pub async fn make_recovery_codes(
    conn: &mut PgConnection,
    account: Uuid,
) -> anyhow::Result<Vec<String>> {
    sqlx::query("DELETE FROM account_recovery_codes WHERE account_id=$1")
        .bind(account)
        .execute(&mut *conn)
        .await?;
    let mut codes = Vec::with_capacity(RECOVERY_COUNT);
    for _ in 0..RECOVERY_COUNT {
        let mut random = Zeroizing::new([0; RECOVERY_LENGTH]);
        OsRng
            .try_fill_bytes(&mut random[..])
            .map_err(|error| anyhow::anyhow!("could not get random bytes: {error}"))?;
        let mut code = String::with_capacity(RECOVERY_LENGTH + 3);
        for (index, byte) in random.iter().enumerate() {
            if index != 0 && index % 4 == 0 {
                code.push('-');
            }
            code.push(char::from(RECOVERY_ALPHABET[usize::from(byte % 32)]));
        }
        let digest = recovery_digest(&code).expect("generated recovery code");
        sqlx::query("INSERT INTO account_recovery_codes(account_id,digest) VALUES ($1,$2)")
            .bind(account)
            .bind(&digest[..])
            .execute(&mut *conn)
            .await?;
        codes.push(code);
    }
    crate::db::audit(conn, Some(account), "account.recovery_codes_made", account).await?;
    Ok(codes)
}

pub async fn enable(conn: &mut PgConnection, account: Uuid) -> sqlx::Result<()> {
    sqlx::query("UPDATE account_two_step SET enabled_at=clock_timestamp() WHERE account_id=$1")
        .bind(account)
        .execute(&mut *conn)
        .await?;
    crate::db::audit(conn, Some(account), "account.two_step_on", account).await
}

/// Also removes the account's recovery codes through their foreign key.
pub async fn remove(conn: &mut PgConnection, account: Uuid) -> sqlx::Result<bool> {
    let changed = sqlx::query("DELETE FROM account_two_step WHERE account_id=$1")
        .bind(account)
        .execute(conn)
        .await?;
    Ok(changed.rows_affected() == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_sha1_vectors() {
        let secret = b"12345678901234567890";
        let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret);
        for (seconds, expected) in [
            (59, 94287082),
            (1111111109, 7081804),
            (1111111111, 14050471),
            (1234567890, 89005924),
            (2000000000, 69279037),
            (20000000000, 65353130),
        ] {
            let step = seconds / 30;
            assert_eq!(totp(&key, step) % 100_000_000, expected);
            let code = format!("{:06}", expected % 1_000_000);
            assert_eq!(matching_step(secret, step, &code), Some(step));
        }
        assert_eq!(base32(secret), "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
    }
}
