//! Who sends a request. Apps send the proof with each one; there is no sign-in
//! before it.

use hmac::{KeyInit, Mac};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::{
    answer::{Answer, Refusal},
    params::Params,
    password,
};
use crate::{
    account::App,
    http::{
        client,
        sign_in::{Attempt, Peer},
    },
    rights::{self, Rights},
};

/// The account behind a request.
pub(super) struct Caller {
    session: Uuid,
    digest: Vec<u8>,
    pub(super) name: String,
    pub(super) rights: Rights,
}

/// How an app shows that it knows the password.
#[derive(Debug, PartialEq)]
enum Proof {
    /// The password itself, as OpenSubsonic's API key.
    Key(String),
    Password {
        name: String,
        password: String,
    },
    /// MD5 of the password and a salt that the app chose.
    Salted {
        name: String,
        hash: [u8; 16],
        salt: String,
    },
}

impl Proof {
    fn read(params: &Params) -> Answer<Self> {
        let [key, name, password, hash, salt] =
            ["apiKey", "u", "p", "t", "s"].map(|name| params.only(name));
        let (key, name, password, hash, salt) = (key?, name?, password?, hash?, salt?);
        if let Some(key) = key {
            if name.or(password).or(hash).or(salt).is_some() {
                return Err(Refusal::TwoWays);
            }
            return Ok(Self::Key(key.to_owned()));
        }
        let name = name.ok_or(Refusal::Lacking("u"))?.to_owned();
        match (password, hash, salt) {
            (Some(_), Some(_), _) => Err(Refusal::TwoWays),
            (Some(password), None, _) => Ok(Self::Password {
                name,
                password: match password.strip_prefix("enc:") {
                    Some(text) => hex::decode(text)
                        .ok()
                        .and_then(|bytes| String::from_utf8(bytes).ok())
                        .ok_or(Refusal::SignedOut)?,
                    None => password.to_owned(),
                },
            }),
            (None, Some(hash), Some(salt)) => {
                let mut bytes = [0; 16];
                hex::decode_to_slice(hash, &mut bytes).map_err(|_| Refusal::SignedOut)?;
                if salt.len() > 128 {
                    return Err(Refusal::SignedOut);
                }
                Ok(Self::Salted {
                    name,
                    hash: bytes,
                    salt: salt.to_owned(),
                })
            }
            (None, Some(_), None) => Err(Refusal::Lacking("s")),
            (None, None, _) => Err(Refusal::Lacking("p")),
        }
    }
}

/// Opening the sealed passwords of an account is work. A flood of requests
/// waits here and locks nobody out.
static CHECKS: Semaphore = Semaphore::const_new(8);

impl Caller {
    pub(super) async fn find(pool: &PgPool, peer: &Peer, params: &Params) -> Answer<Self> {
        let proof = Proof::read(params)?;
        // PostgreSQL does not take this character, and no account has it.
        let clean = |text: &str| !text.contains('\0');
        let (name, digest, wrong) = match proof {
            Proof::Key(key) => (None, Some(App::Subsonic.digest(&key)), Refusal::Key),
            Proof::Password { name, password } => {
                let digest = App::Subsonic.digest(&password);
                (Some(name), Some(digest), Refusal::SignedOut)
            }
            Proof::Salted { name, hash, salt } if clean(&name) => {
                let _place = CHECKS.acquire().await.map_err(|_| Refusal::Unavailable)?;
                let digest = password::matching(pool, &name, &hash, &salt).await?;
                (Some(name), digest, Refusal::SignedOut)
            }
            Proof::Salted { name, .. } => (Some(name), None, Refusal::SignedOut),
        };
        let bearer = match &digest {
            Some(digest) => rights::bearer(pool, digest).await?,
            None => None,
        };
        // The password of one account with the name of another opens nothing.
        let bearer =
            bearer.filter(|bearer| name.as_ref().is_none_or(|name| *name == bearer.username));
        let (Some(bearer), Some(digest)) = (bearer, digest) else {
            note(pool, peer, name.as_deref(), params.get("c"));
            return Err(wrong);
        };
        Ok(Self {
            session: bearer.session,
            digest,
            name: bearer.username,
            rights: bearer.rights,
        })
    }

    /// The same sign-in for the functions behind Heya's own routes.
    pub(super) fn heya(&self) -> client::Session {
        client::Session::of_app(
            self.rights.clone(),
            self.session,
            self.name.clone(),
            self.digest.clone(),
        )
    }
}

/// Show an administrator that an app has a wrong password. An app repeats it with
/// each request, so this never makes anybody wait and is noted once a minute.
fn note(pool: &PgPool, peer: &Peer, name: Option<&str>, app: Option<&str>) {
    let app: Option<String> = app.map(|app| {
        app.chars()
            .filter(|c| !c.is_control())
            .take(80)
            .collect::<String>()
    });
    let app = app.filter(|app| !app.trim().is_empty());
    // It is kept for a while, and anybody can send a long one.
    let short: String = name.unwrap_or_default().chars().take(80).collect();
    let Some(attempt) = Attempt::of_app(peer, &short, app.as_deref()) else {
        return;
    };
    let name = name.filter(|name| !name.chars().any(char::is_control));
    let (pool, name) = (pool.clone(), name.map(str::to_owned));
    tokio::spawn(async move {
        // Only a name that exists is kept: the other can be a password.
        let known: sqlx::Result<Option<String>> =
            sqlx::query_scalar("SELECT username FROM accounts WHERE username=$1")
                .bind(name)
                .fetch_optional(&pool)
                .await;
        attempt.note(known.ok().flatten(), false);
    });
}

/// Whether the salted hash belongs to this password. It takes as long for a
/// wrong one.
pub(super) fn proves(password: &[u8], salt: &str, hash: &[u8; 16]) -> bool {
    use md5::Digest;
    let made = md5::Md5::new()
        .chain_update(password)
        .chain_update(salt)
        .finalize();
    // Two keyed hashes are compared, so the time says nothing about the first.
    let mut mac = <hmac::Hmac<sha2::Sha256> as KeyInit>::new_from_slice(hash).expect("any key");
    mac.update(&made);
    let mut same = <hmac::Hmac<sha2::Sha256> as KeyInit>::new_from_slice(hash).expect("any key");
    same.update(hash);
    mac.verify_slice(&same.finalize().into_bytes()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Answer<Proof> {
        Proof::read(&Params::read(text))
    }

    #[test]
    fn the_salted_form_is_the_one_of_the_protocol() {
        // The example in Subsonic's own description.
        let hash = hex::decode("26719a1196d2a940705a59634eb18eab").unwrap();
        let hash: [u8; 16] = hash.try_into().unwrap();
        assert!(proves(b"sesame", "c19b2d", &hash));
        assert!(!proves(b"sesame", "c19b2e", &hash));
        assert!(!proves(b"Sesame", "c19b2d", &hash));
    }

    #[test]
    fn a_password_can_be_written_in_hexadecimal() {
        let plain = read("u=a&p=sesame").unwrap();
        assert_eq!(read("u=a&p=enc:736573616d65").unwrap(), plain);
        assert_eq!(read("u=a&p=enc:7"), Err(Refusal::SignedOut));
    }

    #[test]
    fn one_way_to_sign_in_at_a_time() {
        assert_eq!(read("apiKey=k").unwrap(), Proof::Key("k".into()));
        for both in ["apiKey=k&u=a", "apiKey=k&p=b", "u=a&p=b&t=00&s=1"] {
            assert_eq!(read(both), Err(Refusal::TwoWays));
        }
        assert!(read("apiKey=k&apiKey=l").is_err());
        assert!(read("u=a&p=b&p=c").is_err());
        assert_eq!(read(""), Err(Refusal::Lacking("u")));
        assert_eq!(read("u=a"), Err(Refusal::Lacking("p")));
        let hash = "26719a1196d2a940705a59634eb18eab";
        assert_eq!(read(&format!("u=a&t={hash}")), Err(Refusal::Lacking("s")));
        assert_eq!(read("u=a&t=xyz&s=1"), Err(Refusal::SignedOut));
        let long = "1".repeat(129);
        assert_eq!(
            read(&format!("u=a&t={hash}&s={long}")),
            Err(Refusal::SignedOut)
        );
    }
}
