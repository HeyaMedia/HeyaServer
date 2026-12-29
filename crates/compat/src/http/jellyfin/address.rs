//! Names of files that open them for a while without a token.
//!
//! Some players ask for a file without saying who they are. So the ID that an
//! app gets for a file is signed for its own sign-in and for the week. It shows
//! nothing of either, and it opens this file only, while the sign-in lives.
//!
//! An ID is one block of AES: the ID of the file, under a key that the server
//! derives for one sign-in and one week. Only the server can turn it back. An
//! invented ID turns into a number that is the ID of no file.
//!
//! To find the sign-in of an ID that comes without a token, the server tries the
//! key of each living sign-in of these apps. That is cheap for tens of them.
//!
//! Pictures work the same way with keys of their own. The tag of a picture ends
//! with the ID of its title or person, encrypted, and opens the pictures of that
//! one only. So a tag never opens a file, and the ID of a file never a picture.

use aes_gcm::{
    KeyInit,
    aes::{
        Aes256,
        cipher::{BlockCipherDecrypt, BlockCipherEncrypt},
    },
};
use chrono::Utc;
use sqlx::PgPool;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{
    answer::{Answer, Refusal},
    session::Caller,
};
use crate::rights;

const FILES: &str = "heya.jellyfin.source-key.2";
const PICTURES: &str = "heya.jellyfin.picture-key.1";
const WEEK: i64 = 7 * 24 * 60 * 60;
/// As long as a sign-in can last. Apps keep IDs, and with a valid token an old
/// one still says which file is meant.
const KEPT_WEEKS: i64 = 53;

fn this_week() -> i64 {
    Utc::now().timestamp().div_euclid(WEEK)
}

/// The key of a sign-in for a week. Both have a fixed length in what it is made of.
fn key(purpose: &str, session: Uuid, week: i64) -> Answer<Aes256> {
    let mut message = [0; 24];
    message[..16].copy_from_slice(session.as_bytes());
    message[16..].copy_from_slice(&week.to_be_bytes());
    let key = crate::smb::secret::mac(purpose, &message).map_err(|error| {
        tracing::error!(target: "heya::http::jellyfin::address", %error, "could not make the key for the names of files");
        Refusal::Unavailable
    })?;
    Ok(Aes256::new(&(*Zeroizing::new(key)).into()))
}

fn close_with(key: &Aes256, file: Uuid) -> Uuid {
    let mut block = file.into_bytes().into();
    key.encrypt_block(&mut block);
    Uuid::from_bytes(block.into())
}

/// Any ID opens to something. Only a file that the caller knows is an answer.
fn open_with(key: &Aes256, named: Uuid) -> Uuid {
    let mut block = named.into_bytes().into();
    key.decrypt_block(&mut block);
    Uuid::from_bytes(block.into())
}

/// The ID of a file for this sign-in.
pub(super) fn of(session: Uuid, file: Uuid) -> Answer<Uuid> {
    Ok(close_with(&key(FILES, session, this_week())?, file))
}

/// What an ID can stand for, for a sign-in with a valid token, the newest week
/// first. At most one of these is a file.
pub(super) fn meanings(session: Uuid, named: Uuid) -> Answer<Vec<Uuid>> {
    let now = this_week();
    (0..KEPT_WEEKS)
        .map(|week| Ok(open_with(&key(FILES, session, now - week)?, named)))
        .collect()
}

/// The living sign-ins of these apps, the last used first.
async fn sign_ins(pool: &PgPool) -> Answer<Vec<(Uuid, Vec<u8>)>> {
    Ok(sqlx::query_as(
        "SELECT id,token_hash FROM account_sessions
         WHERE app='jellyfin' AND revoked_at IS NULL AND expires_at>now()
         ORDER BY last_seen_at DESC NULLS LAST",
    )
    .fetch_all(pool)
    .await?)
}

/// Makes the tags of pictures for one sign-in.
pub(super) struct Pictures(Aes256);

impl Pictures {
    pub(super) fn of(session: Uuid) -> Answer<Self> {
        Ok(Self(key(PICTURES, session, this_week())?))
    }

    /// The revision comes first, so the tag also changes with the picture.
    pub(super) fn tag(&self, shown: Uuid, revision: &str) -> String {
        format!("{revision}-{}", close_with(&self.0, shown).simple())
    }
}

/// The code at the end of a tag.
fn code(tag: &str) -> Option<Uuid> {
    Uuid::try_parse(tag.rsplit_once('-')?.1).ok()
}

/// Whose sign-in the tag of a picture was made for. `shown` is the title or
/// person in the address. The caller still checks that this account may see it.
pub(super) async fn viewer(pool: &PgPool, shown: Uuid, tag: &str) -> Answer<Caller> {
    let code = code(tag).ok_or(Refusal::SignedOut)?;
    let now = this_week();
    for (session, digest) in sign_ins(pool).await? {
        for week in 0..2 {
            if open_with(&key(PICTURES, session, now - week)?, code) == shown {
                return Caller::with_digest(pool, digest).await;
            }
        }
    }
    Err(Refusal::SignedOut)
}

/// Whose sign-in an ID was signed for, and its file, which must be one of the
/// title. Only an ID of this week or the last one opens anything by itself.
///
/// A title that does not exist is refused before the sign-ins are tried, so that
/// answer is a little faster. It shows only that an invented title is none.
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
    let ids: Vec<Uuid> = files.iter().map(|(file, _)| *file).collect();
    let now = this_week();
    for (session, digest) in sign_ins(pool).await? {
        let mut found = None;
        for week in 0..2 {
            let file = open_with(&key(FILES, session, now - week)?, named);
            found = found.or(ids.contains(&file).then_some(file));
        }
        let Some(file) = found else {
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
    fn a_tag_ends_with_the_code_of_its_title() {
        let cipher = || Aes256::new(&[3; 32].into());
        let title = Uuid::from_u128(0x01a2_a7ac << 96 | 9);
        let tag = Pictures(cipher()).tag(title, "a1b2");
        assert!(tag.starts_with("a1b2-") && !tag.contains(&title.simple().to_string()));
        assert_eq!(open_with(&cipher(), code(&tag).unwrap()), title);
        for wrong in ["", "a1b2", "a1b2-", "a1b2-12"] {
            assert_eq!(code(wrong), None);
        }
    }

    #[test]
    fn only_the_same_key_opens_a_name() {
        let cipher = |byte| Aes256::new(&[byte; 32].into());
        let file = Uuid::from_u128(0x01a2_a7ac << 96 | 7);
        let name = close_with(&cipher(1), file);
        assert_ne!(name, file);
        assert_eq!(open_with(&cipher(1), name), file);
        assert_ne!(open_with(&cipher(2), name), file);
        let changed = Uuid::from_u128(name.as_u128() ^ 1);
        assert_ne!(open_with(&cipher(1), changed), file);
        assert_ne!(close_with(&cipher(2), file), name);
    }
}
