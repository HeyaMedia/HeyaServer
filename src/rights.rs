//! What an account may do. This module alone reads the rights of accounts:
//! handlers and queries ask it. `library_access` stays the only truth about
//! which libraries an account can open.

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// The rights of one account, as one value. Every set of routes takes the
/// same one.
#[derive(Clone, Debug, sqlx::FromRow)]
pub(crate) struct Rights {
    pub account: Uuid,
    pub admin: bool,
    /// The libraries that the account can open.
    #[allow(dead_code)]
    pub libraries: Vec<Uuid>,
}

/// A sign-in or API token that still opens the server.
#[derive(sqlx::FromRow)]
pub(crate) struct Bearer {
    pub session: Uuid,
    pub username: String,
    /// The token is a personal API token, not a sign-in.
    pub api_token: bool,
    #[sqlx(flatten)]
    pub rights: Rights,
}

/// The sign-in behind a token digest, and record that it was used. None when
/// it was revoked, has expired or its account is disabled. An API token never
/// has more rights than its account.
pub(crate) async fn bearer(pool: &PgPool, digest: &[u8]) -> sqlx::Result<Option<Bearer>> {
    sqlx::query_as(
        "WITH active AS (
            SELECT s.id AS session,a.id AS account,a.is_admin AS admin,a.username,s.api_token,
                ARRAY(SELECT g.library_id FROM library_access g
                      JOIN libraries l ON l.id=g.library_id AND l.removed_at IS NULL
                      WHERE g.account_id=a.id ORDER BY g.library_id) AS libraries
            FROM account_sessions s JOIN accounts a ON a.id=s.account_id
            WHERE s.token_hash=$1 AND NOT a.disabled AND s.revoked_at IS NULL
              AND s.expires_at>now()
         ), seen AS (
            UPDATE account_sessions s SET last_seen_at=now() FROM active
            WHERE s.id=active.session AND s.revoked_at IS NULL
              AND (s.last_seen_at IS NULL OR s.last_seen_at < now() - interval '1 minute'
                   OR (s.api_token AND s.last_seen_at = s.created_at))
         ) SELECT * FROM active",
    )
    .bind(digest)
    .fetch_optional(pool)
    .await
}

/// The enabled administrators, locked until the transaction ends. Whatever can
/// take one away locks them first, so that two changes at once cannot both
/// remove the last one.
pub(crate) async fn lock_administrators(conn: &mut PgConnection) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT id FROM accounts WHERE is_admin AND NOT disabled ORDER BY id FOR UPDATE",
    )
    .fetch_all(conn)
    .await
}

/// Whether the server keeps an administrator when `leaving` loses the role, is
/// disabled or is removed.
pub(crate) fn keeps_an_administrator(administrators: &[Uuid], leaving: Uuid) -> bool {
    !administrators.contains(&leaving) || administrators.len() > 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_administrator_cannot_leave() {
        let (one, two, other) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        assert!(!keeps_an_administrator(&[one], one));
        assert!(keeps_an_administrator(&[one, two], one));
        assert!(keeps_an_administrator(&[one], other));
    }
}
