//! Names of files that open them for a while without a token.
//!
//! Some players ask for a file without saying who they are. So the ID that an
//! app gets for a file is signed for its own sign-in and for the week. It shows
//! nothing of either, and it opens this file only, while the sign-in lives.
//!
//! To find the sign-in of an ID, the server signs again for each file of the
//! title and each living sign-in of these apps. That is cheap for tens of them.

use chrono::Utc;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    answer::{Answer, Refusal},
    session::Caller,
};
use crate::rights;

const PURPOSE: &str = "heya.jellyfin.source";
const WEEK: i64 = 7 * 24 * 60 * 60;
/// As long as a sign-in can last. Apps keep IDs, and with a valid token an old
/// one still says which file is meant.
const KEPT_WEEKS: i64 = 53;

fn this_week() -> i64 {
    Utc::now().timestamp().div_euclid(WEEK)
}

fn sign(session: Uuid, file: Uuid, week: i64) -> Answer<Uuid> {
    let mut message = Vec::with_capacity(40);
    message.extend_from_slice(session.as_bytes());
    message.extend_from_slice(file.as_bytes());
    message.extend_from_slice(&week.to_be_bytes());
    let mac = crate::smb::secret::mac(PURPOSE, &message).map_err(|error| {
        tracing::error!(%error, "could not sign the name of a file");
        Refusal::Unavailable
    })?;
    let mut short = [0; 16];
    short.copy_from_slice(&mac[..16]);
    Ok(Uuid::from_bytes(short))
}

/// Takes the same time wherever the two differ.
fn same(a: Uuid, b: Uuid) -> bool {
    let pairs = a.as_bytes().iter().zip(b.as_bytes());
    pairs.fold(0, |found, (a, b)| found | (a ^ b)) == 0
}

/// The ID of a file for this sign-in.
pub(super) fn of(session: Uuid, file: Uuid) -> Answer<Uuid> {
    sign(session, file, this_week())
}

/// The file with this ID among some, for a sign-in with a valid token.
pub(super) fn find(session: Uuid, files: &[Uuid], named: Uuid) -> Answer<Option<Uuid>> {
    find_in(session, files, named, this_week(), KEPT_WEEKS)
}

fn find_in(
    session: Uuid,
    files: &[Uuid],
    named: Uuid,
    now: i64,
    weeks: i64,
) -> Answer<Option<Uuid>> {
    for week in 0..weeks {
        for file in files {
            if same(sign(session, *file, now - week)?, named) {
                return Ok(Some(*file));
            }
        }
    }
    Ok(None)
}

/// Whose sign-in an ID was signed for, and its file, which must be one of the
/// title. Only an ID of this week or the last one opens anything by itself.
pub(super) async fn open(pool: &PgPool, title: Uuid, named: Uuid) -> Answer<(Caller, Uuid)> {
    let files: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT f.id,f.library_id FROM entities e JOIN entity_files m ON m.entity_id=e.id
         JOIN library_files f ON f.id=m.file_id AND f.class='primary' AND f.status='ok'
         WHERE e.id=$1 AND e.available",
    )
    .bind(title)
    .fetch_all(pool)
    .await?;
    if files.is_empty() {
        return Err(Refusal::SignedOut);
    }
    let sessions: Vec<(Uuid, Vec<u8>)> = sqlx::query_as(
        "SELECT id,token_hash FROM account_sessions
         WHERE app='jellyfin' AND revoked_at IS NULL AND expires_at>now()
         ORDER BY last_seen_at DESC NULLS LAST",
    )
    .fetch_all(pool)
    .await?;
    let ids: Vec<Uuid> = files.iter().map(|(file, _)| *file).collect();
    let now = this_week();
    for (session, digest) in sessions {
        let Some(file) = find_in(session, &ids, named, now, 2)? else {
            continue;
        };
        // The same question as for a token, so all that ends one ends this.
        let caller = Caller::with_digest(pool, digest).await?;
        let open = files
            .iter()
            .any(|(id, library)| *id == file && caller.rights.libraries.contains(library));
        return if open && rights::file_allowed(pool, &caller.rights, file).await? {
            Ok((caller, file))
        } else {
            Err(Refusal::Missing)
        };
    }
    Err(Refusal::SignedOut)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_the_same_only_when_every_digit_is() {
        let one = Uuid::from_u128(1 << 127 | 1);
        assert!(same(one, one));
        assert!(!same(one, Uuid::from_u128(1)));
        assert!(!same(one, Uuid::from_u128(1 << 127)));
    }
}
