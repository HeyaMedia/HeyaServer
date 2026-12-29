pub mod current_ids;
pub mod error;
pub mod openapi;
pub mod say;
pub mod traffic;
pub use error::{ApiError, Problem};

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// A channel of its own: an older server beside this one would take these
/// messages for a gap on the other.
pub const CHANNEL: &str = "heya_changed_v1";

/// Count a change and tell the open sockets of it, both when the transaction
/// commits. `account` is None for the administration. The address must hold no
/// name and no secret.
pub async fn note_change(
    conn: &mut PgConnection,
    account: Option<Uuid>,
    of: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "WITH counted AS (
             INSERT INTO revisions AS m (scope,account_id) VALUES ('changes',$1)
             ON CONFLICT (account_id) WHERE scope='changes' DO UPDATE SET revision=m.revision+1 RETURNING revision
         ) SELECT pg_notify($2,json_build_object('account',$1::uuid,'revision',revision,'of',$3::text)::text)
           FROM counted",
    )
    .bind(account)
    .bind(CHANNEL)
    .bind(of)
    .execute(conn)
    .await?;
    Ok(())
}

/// Whether the playback `p` of the sign-in `s` runs, or is paused with its player
/// still there. Every place that shows or counts playbacks asks this.
///
/// Players report at least every 15 seconds. An app of a compatible API that
/// reports nothing still reads, and one that pauses may say nothing until it goes
/// on. A sign-in plays one thing at a time, which is the last one heard.
#[macro_export]
macro_rules! runs {
    () => {
        "(greatest(p.heard_at,CASE WHEN s.app IS NOT NULL THEN p.last_read_at END)
              >clock_timestamp()-CASE WHEN p.paused AND s.app IS NOT NULL
                  THEN interval '5 minutes' ELSE interval '30 seconds' END
          AND NOT EXISTS (SELECT FROM playbacks later
              WHERE later.account_session_id=p.account_session_id AND later.id<>p.id
                AND later.heard_at>p.heard_at AND later.expires_at>clock_timestamp()))"
    };
}
pub use crate::runs;

/// How many sign-ins play now. A paused player counts only when asked for.
pub async fn playing(pool: &PgPool, paused: bool) -> sqlx::Result<i64> {
    sqlx::query_scalar(concat!(
        "SELECT count(DISTINCT p.account_session_id) FROM playbacks p
         JOIN account_sessions s ON s.id=p.account_session_id
         WHERE p.expires_at>clock_timestamp() AND s.revoked_at IS NULL AND ($1 OR NOT p.paused) AND ",
        runs!()
    ))
    .bind(paused)
    .fetch_one(pool)
    .await
}

pub use traffic::browsing;

use std::sync::atomic::{AtomicBool, Ordering};
/// Whether any account has such a limit. Most servers have none, and then no
/// request is looked at. It stays set until the server starts again.
static ANY: AtomicBool = AtomicBool::new(false);

pub fn note_below_18() {
    ANY.store(true, Ordering::Relaxed);
}

pub fn has_age_limit() -> bool {
    ANY.load(Ordering::Relaxed)
}

/// The same after a sync with another service, which holds the lock of the
/// owner alone. Who changes the own profile at this moment is passed over: to
/// wait could end in two changes that wait for each other.
pub async fn shared_playlist_synced(conn: &mut PgConnection, list: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE accounts SET profile_revision=profile_revision+1 WHERE id IN (
             SELECT a.id FROM accounts a JOIN list_members m ON m.account_id=a.id
             WHERE m.list_id=$1 ORDER BY a.id FOR NO KEY UPDATE OF a SKIP LOCKED)",
    )
    .bind(list)
    .execute(conn)
    .await?;
    Ok(())
}
