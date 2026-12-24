//! Turning the API on and off.

use sqlx::{PgConnection, PgPool};

/// The server setting. Only `true` answers the apps, so a setting that is
/// missing or damaged counts as off.
const SETTING: &str = "jellyfin_api";

/// What has to be done and tried before anybody can turn the API on. Take a
/// line out when it is. Tests set the value in their own database.
const MISSING: &[&str] = &[
    // The age limit of an account in every list, picture, stream, subtitle and mark.
    "age_limits",
    // `FAMILIES` compared with the addresses of a real web package.
    "web_addresses",
];

pub(in crate::http) fn missing() -> &'static [&'static str] {
    MISSING
}

/// Asked with each request, so that turning the setting off closes the routes
/// at once.
pub(in crate::http) async fn enabled(pool: &PgPool) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM config WHERE account_id IS NULL AND key=$1 AND value='true')",
    )
    .bind(SETTING)
    .fetch_one(pool)
    .await
}

/// Store the setting. The caller checks [`missing`], audits and commits.
/// Turning it off also stops what the apps are playing. Their sign-ins stay, so
/// nobody has to type a password when it is turned on again.
pub(in crate::http) async fn set(conn: &mut PgConnection, on: bool) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO config(account_id,key,value) VALUES(NULL,$1,$2)
         ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=clock_timestamp()",
    )
    .bind(SETTING)
    .bind(on.to_string())
    .execute(&mut *conn)
    .await?;
    if !on {
        sqlx::query(
            "DELETE FROM playback_sessions p USING account_sessions s
             WHERE s.id=p.account_session_id AND s.app='jellyfin'",
        )
        .execute(conn)
        .await?;
    }
    Ok(())
}
