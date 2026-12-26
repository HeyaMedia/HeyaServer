//! What the APIs for apps of other servers share: turning them on and off.

pub(super) mod music;
pub(super) mod playlists;

use sqlx::{PgConnection, PgExecutor};

/// One of these APIs.
pub(super) struct Switch {
    /// The server setting. Only `true` answers the apps, so a setting that is
    /// missing or damaged counts as off.
    pub(super) setting: &'static str,
    /// What its sign-ins have in `account_sessions.app`.
    pub(super) app: &'static str,
    /// Nobody can turn the API on while this has entries.
    pub(super) missing: &'static [&'static str],
}

impl Switch {
    /// Asked with each request, so that turning the setting off closes the
    /// routes at once.
    pub(super) async fn enabled<'e>(&self, db: impl PgExecutor<'e>) -> sqlx::Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM config WHERE account_id IS NULL AND key=$1 AND value='true')",
        )
        .bind(self.setting)
        .fetch_one(db)
        .await
    }

    /// Store the setting. The caller checks `missing`, audits and commits.
    /// Turning it off also stops what the apps are playing. Their sign-ins stay,
    /// so nobody has to type a password when it is turned on again.
    pub(super) async fn set(&self, conn: &mut PgConnection, on: bool) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO config(account_id,key,value) VALUES(NULL,$1,$2)
             ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=clock_timestamp()",
        )
        .bind(self.setting)
        .bind(on.to_string())
        .execute(&mut *conn)
        .await?;
        if !on {
            sqlx::query(
                "DELETE FROM playback_sessions p USING account_sessions s
                 WHERE s.id=p.account_session_id AND s.app=$1",
            )
            .bind(self.app)
            .execute(conn)
            .await?;
        }
        Ok(())
    }
}
