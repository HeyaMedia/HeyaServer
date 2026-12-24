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

/// Held until the transaction ends by whatever creates a library or changes
/// which libraries an account takes, so that an account set to all libraries
/// cannot miss one made at the same moment. Take it before any account row.
pub(crate) async fn lock_library_grants(conn: &mut PgConnection) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('heya.library_grants',0))")
        .execute(conn)
        .await?;
    Ok(())
}

/// Give a new library to every account that takes all of them. Call it in the
/// transaction that creates the library.
pub(crate) async fn grant_new_library(conn: &mut PgConnection, library: Uuid) -> sqlx::Result<()> {
    lock_library_grants(conn).await?;
    sqlx::query(
        "INSERT INTO library_access(account_id,library_id)
         SELECT id,$1 FROM accounts WHERE all_libraries ON CONFLICT DO NOTHING",
    )
    .bind(library)
    .execute(conn)
    .await?;
    Ok(())
}

/// Set whether an account takes all libraries, also later ones. Setting it
/// grants the current ones; clearing it keeps the grants. The caller holds
/// [`lock_library_grants`].
pub(crate) async fn set_all_libraries(
    conn: &mut PgConnection,
    account: Uuid,
    all: bool,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE accounts SET all_libraries=$2 WHERE id=$1")
        .bind(account)
        .bind(all)
        .execute(&mut *conn)
        .await?;
    if all {
        sqlx::query(
            "INSERT INTO library_access(account_id,library_id)
             SELECT $1,id FROM libraries WHERE removed_at IS NULL ON CONFLICT DO NOTHING",
        )
        .bind(account)
        .execute(conn)
        .await?;
    }
    Ok(())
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
