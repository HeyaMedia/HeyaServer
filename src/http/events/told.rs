//! What requests, the command line and night tasks change, told to the open
//! sockets of every server. The marks tell a client after a gap whether it
//! missed something.
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use axum::{extract::Request, http::Method, middleware::Next, response::Response};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use tokio::time::timeout;
use uuid::Uuid;

/// A channel of its own: an older server beside this one would take these
/// messages for a gap on the other.
pub(super) const CHANNEL: &str = "heya_changed_v1";

/// The account behind a request. [`note_changes`] puts it there and the check
/// of the sign-in fills it in.
#[derive(Clone, Default)]
pub(in crate::http) struct Asker(Arc<OnceLock<Uuid>>);

impl Asker {
    pub fn is(&self, account: Uuid) {
        let _ = self.0.set(account);
    }
}

/// Something changed at an address of the API.
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Written {
    /// None for the administration.
    pub account: Option<Uuid>,
    /// The counter of the account or of the administration with this change.
    pub revision: i64,
    pub of: String,
}

/// Count a change and tell the open sockets of it, both when the transaction
/// commits. `account` is None for the administration. The address must hold no
/// name and no secret.
pub(crate) async fn note_change(
    conn: &mut PgConnection,
    account: Option<Uuid>,
    of: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "WITH counted AS (
             INSERT INTO change_marks AS m (account_id) VALUES ($1)
             ON CONFLICT (account_id) DO UPDATE SET revision=m.revision+1 RETURNING revision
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

/// [`note_change`] by itself. The commit does not wait for the disk: a crash of
/// PostgreSQL changes all marks.
async fn tell(pool: &PgPool, account: Option<Uuid>, of: &str) -> sqlx::Result<()> {
    let mut tx = crate::db::begin_unsynced(pool).await?;
    note_change(&mut tx, account, of).await?;
    tx.commit().await
}

/// Tell the clients of administrators what the command line or a task did. It is
/// done already, so an error only goes to the log.
pub(crate) async fn tell_administrators(pool: &PgPool, of: &str) {
    if let Err(error) = tell(pool, None, of).await {
        tracing::warn!(%error, "could not tell the clients of a change");
    }
}

/// The address that a request to this one changes, when nothing else tells of
/// it. Progress, plays, players, parties and the profile have messages of their
/// own. A POST counts only by name, because many of them only read, and a client
/// that reads again would never stop.
fn subject(method: &Method, path: &str) -> Option<String> {
    if method.is_safe() {
        return None;
    }
    if path.starts_with("/v1/admin/") {
        // A message of PostgreSQL has room for 8,000 bytes.
        let short = path.len() <= 1000;
        return Some(if short { path } else { "/v1/admin" }.into());
    }
    let parts: Vec<&str> = path.strip_prefix("/v1/")?.split('/').collect();
    let last = *parts.last()?;
    let told = match (parts[0], method == Method::POST) {
        ("sessions", false) => return Some("/v1/sessions".into()),
        ("account" | "services" | "languages" | "playlists", true) => true,
        ("lists", true) => matches!(last, "decision" | "run"),
        ("music", true) => parts[1..] == ["mixes", "refresh"],
        (_, true) => false,
        (
            "play" | "playback" | "players" | "files" | "listens" | "queue" | "rooms" | "profile"
            | "podcasts" | "radio" | "devices",
            _,
        ) => false,
        ("items", _) => !matches!(last, "progress" | "watched" | "continue"),
        _ => true,
    };
    (told && path.len() <= 1000).then(|| path.into())
}

/// Tell the clients what a request changed.
pub(in crate::http) async fn note_changes(
    pool: PgPool,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(of) = subject(request.method(), request.uri().path()) else {
        return next.run(request).await;
    };
    let asker = Asker::default();
    request.extensions_mut().insert(asker.clone());
    let response = next.run(request).await;
    let account = asker.0.get().copied();
    let admin = of.starts_with("/v1/admin");
    if response.status().is_success() && (admin || account.is_some()) {
        // On its own, so that it also happens when the client hangs up now.
        let told = tokio::spawn(async move {
            let mut result = tell(&pool, account.filter(|_| !admin), &of).await;
            if of == "/v1/sessions" && result.is_ok() {
                result = tell(&pool, None, "/v1/admin/sessions").await;
            }
            if let Err(error) = result {
                tracing::warn!(%error, "could not tell the clients of a change");
            }
        });
        let _ = timeout(Duration::from_secs(2), told).await;
    }
    response
}

/// The state that a client was told of, each part as a text to compare. Equal
/// marks after a gap mean that nothing in that part changed.
#[derive(Clone, Default, PartialEq, Serialize)]
pub(super) struct Marks {
    /// The titles, the libraries and what the account may see of them.
    pub catalog: String,
    /// The parts of the own profile and its settings.
    pub profile: String,
    /// The rest that belongs to the account, such as tokens and services.
    pub own: String,
    /// The episodes of the shows that the account follows.
    pub podcasts: String,
    /// The same only while the account has no party and no invitation: what
    /// belongs to one is partly in memory and not told to those invited.
    pub rooms: String,
    /// For administrators, as the next.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jobs: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin: Option<String>,
}

impl Marks {
    /// The account has a party or an invitation: a mark that no other
    /// connection has, so that the client reads them after a gap.
    pub fn has_rooms(&mut self) {
        if self.rooms == no_rooms() {
            self.rooms = mark(&Uuid::new_v4());
        }
    }

    /// Whether only the parts differ that change all the time during a scan.
    pub fn can_wait(&self, sent: &Self) -> bool {
        (
            &self.profile,
            &self.own,
            &self.podcasts,
            &self.rooms,
            &self.admin,
        ) == (
            &sent.profile,
            &sent.own,
            &sent.podcasts,
            &sent.rooms,
            &sent.admin,
        )
    }
}

/// The mark of an account without a party and an invitation.
pub(super) fn no_rooms() -> String {
    mark(&"no rooms")
}

/// One mark. A new version can answer differently, so it changes all of them.
pub(super) fn mark(of: &impl Serialize) -> String {
    let text = serde_json::to_vec(&(crate::VERSION, of)).unwrap_or_default();
    hex::encode(&Sha256::digest(&text)[..12])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_told_of_only_when_nothing_else_tells() {
        let of = |method: Method, path: &str| subject(&method, path);
        for (method, path) in [
            (Method::POST, "/v1/admin/users"),
            (Method::POST, "/v1/account/tokens"),
            (Method::PATCH, "/v1/account/scrobbling/lastfm"),
            (Method::POST, "/v1/services/plex/runs"),
            (Method::PUT, "/v1/lists/1/link/write"),
            (Method::POST, "/v1/lists/1/link/run"),
            (Method::POST, "/v1/music/mixes/refresh"),
            (Method::PUT, "/v1/items/1/tracks"),
        ] {
            assert_eq!(of(method, path).as_deref(), Some(path));
        }
        for (method, path) in [
            (Method::GET, "/v1/admin/users"),
            (Method::GET, "/v1/account/tokens"),
            (Method::POST, "/v1/sessions"),
            (Method::POST, "/v1/devices/codes/123456"),
            (Method::POST, "/v1/music/query"),
            (Method::POST, "/v1/browse/resolve"),
            (Method::POST, "/v1/artwork/palettes"),
            (Method::POST, "/v1/lists/1/link/write/preview"),
            (Method::PUT, "/v1/items/1/progress"),
            (Method::PUT, "/v1/listens"),
            (Method::PUT, "/v1/players/current"),
            (Method::PATCH, "/v1/profile/queue"),
            (Method::DELETE, "/v1/playback/1"),
            (Method::POST, "/rest/star"),
        ] {
            assert_eq!(of(method, path), None, "{path}");
        }
        let sign_out = of(Method::DELETE, "/v1/sessions/others");
        assert_eq!(sign_out.as_deref(), Some("/v1/sessions"));
        let long = format!("/v1/admin/{}", "x".repeat(8000));
        assert_eq!(of(Method::PUT, &long).as_deref(), Some("/v1/admin"));
    }
}
