//! The certificate of this server: reads the files, keeps the key sealed, and
//! gives the pair to the port.
use std::{
    sync::{Mutex, PoisonError},
    time::Duration,
};

use base64::{Engine, prelude::BASE64_STANDARD};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use schemars::JsonSchema;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use x509_parser::{extensions::GeneralName, prelude::*};

use super::door;
use crate::smb::secret;

const SCOPE: &[u8] = b"server certificate";
const WHAT: &str = "the key of the certificate";

/// What is in use, by the digest of the stored row.
static IN_USE: Mutex<Option<[u8; 32]>> = Mutex::new(None);

/// What clients see of a certificate.
#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub(super) struct Certificate {
    /// The names and addresses that it is for, such as `heya.example.com` and
    /// `*.example.com`.
    names: Vec<String>,
    issuer: String,
    pub(super) from: crate::Timestamp,
    pub(super) until: crate::Timestamp,
}

impl Certificate {
    pub(super) fn covers(&self, name: &str) -> bool {
        self.names.iter().any(|own| own == name)
    }
}

/// A chain and its key that fit each other.
pub(super) struct Pair {
    pub(super) about: Certificate,
    pub(super) chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
}

impl Pair {
    /// The certificates alone as PEM text. A file can hold its key as well,
    /// which must not be stored open.
    fn chain_text(&self) -> String {
        let mut text = String::new();
        for certificate in &self.chain {
            text.push_str("-----BEGIN CERTIFICATE-----\n");
            let code = BASE64_STANDARD.encode(certificate);
            for line in code.as_bytes().chunks(64) {
                text.extend(line.iter().map(|&byte| char::from(byte)));
                text.push('\n');
            }
            text.push_str("-----END CERTIFICATE-----\n");
        }
        text
    }
}

/// Read a pair of PEM files. The error is the code of the problem.
pub(super) fn read(chain: &str, key: &str) -> Result<Pair, &'static str> {
    const WRONG: &str = "invalid_certificate";
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(chain.as_bytes())
        .collect::<Result<_, _>>()
        .map_err(|_| WRONG)?;
    let (_, first) = X509Certificate::from_der(chain.first().ok_or(WRONG)?).map_err(|_| WRONG)?;
    let time = |at: ASN1Time| chrono::DateTime::from_timestamp(at.timestamp(), 0).ok_or(WRONG);
    let names = first.subject_alternative_name().map_err(|_| WRONG)?;
    let names: Vec<String> = names
        .iter()
        .flat_map(|names| &names.value.general_names)
        .filter_map(|name| match name {
            GeneralName::DNSName(name) => Some((*name).to_owned()),
            GeneralName::IPAddress(bytes) => match bytes.len() {
                4 => <[u8; 4]>::try_from(*bytes)
                    .ok()
                    .map(|ip| std::net::IpAddr::from(ip).to_string()),
                _ => <[u8; 16]>::try_from(*bytes)
                    .ok()
                    .map(|ip| std::net::IpAddr::from(ip).to_string()),
            },
            _ => None,
        })
        .collect();
    // Clients read only these names, and not the old common name.
    if names.is_empty() {
        return Err(WRONG);
    }
    let about = Certificate {
        names,
        issuer: first.issuer().to_string(),
        from: time(first.validity().not_before)?,
        until: time(first.validity().not_after)?,
    };
    if key.contains("ENCRYPTED") {
        return Err("key_encrypted");
    }
    let key = PrivateKeyDer::from_pem_slice(key.as_bytes()).map_err(|_| "invalid_key")?;
    door::config(chain.clone(), key.clone_key()).map_err(|error| match error {
        rustls::Error::InconsistentKeys(_) => "key_mismatch",
        _ => "invalid_key",
    })?;
    Ok(Pair { about, chain, key })
}

pub(super) async fn store(
    conn: &mut PgConnection,
    source: &str,
    pair: &Pair,
    key: &str,
) -> anyhow::Result<()> {
    let sealed = secret::seal(SCOPE, key.as_bytes(), WHAT)?;
    sqlx::query(
        "INSERT INTO server_certificates(source,chain,sealed_key) VALUES($1,$2,$3)
         ON CONFLICT (source) DO UPDATE
         SET chain=excluded.chain,sealed_key=excluded.sealed_key,changed_at=now()",
    )
    .bind(source)
    .bind(pair.chain_text())
    .bind(sealed)
    .execute(conn)
    .await?;
    Ok(())
}

/// The stored pair, or why it cannot be used.
pub(super) async fn stored(pool: &PgPool) -> sqlx::Result<Option<Result<Pair, &'static str>>> {
    Ok(row(pool)
        .await?
        .map(|(chain, sealed)| open(&chain, &sealed)))
}

/// The certificate that Let's Encrypt gave, unless it cannot be read.
pub(super) async fn from_authority(pool: &PgPool) -> sqlx::Result<Option<Pair>> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT chain,sealed_key FROM server_certificates WHERE source='acme'")
            .fetch_optional(pool)
            .await?;
    Ok(row.and_then(|(chain, sealed)| open(&chain, &sealed).ok()))
}

/// An administrator's own certificate goes before any other.
async fn row(pool: &PgPool) -> sqlx::Result<Option<(String, String)>> {
    sqlx::query_as(
        "SELECT chain,sealed_key FROM server_certificates ORDER BY source='own' DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await
}

fn open(chain: &str, sealed: &str) -> Result<Pair, &'static str> {
    let key = secret::open(SCOPE, sealed, WHAT).map_err(|error| {
        tracing::error!(%error, "could not open the key of the certificate");
        "key_lost"
    })?;
    read(chain, std::str::from_utf8(&key).map_err(|_| "invalid_key")?)
}

/// Use what is stored, when it is not in use yet.
pub(super) async fn load(pool: &PgPool) -> sqlx::Result<()> {
    let row = row(pool).await?;
    let digest = row.as_ref().map(|(chain, sealed)| {
        let mut hash = Sha256::new();
        hash.update(chain);
        hash.update(sealed);
        hash.finalize().into()
    });
    if *IN_USE.lock().unwrap_or_else(PoisonError::into_inner) == digest {
        return Ok(());
    }
    match row.map(|(chain, sealed)| open(&chain, &sealed)) {
        None => door::use_config(None),
        Some(Ok(pair)) => match door::config(pair.chain, pair.key) {
            Ok(config) => {
                tracing::info!(names = ?pair.about.names, until = %pair.about.until, "serving HTTPS too");
                door::use_config(Some(config));
            }
            Err(error) => tracing::error!(%error, "could not use the certificate"),
        },
        // The one before stays in use.
        Some(Err(code)) => tracing::error!(code, "could not use the certificate"),
    }
    *IN_USE.lock().unwrap_or_else(PoisonError::into_inner) = digest;
    Ok(())
}

/// Use the stored certificate, and follow changes that another process makes.
pub(crate) async fn follow(pool: &PgPool) -> sqlx::Result<()> {
    load(pool).await?;
    let pool = pool.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if let Err(error) = load(&pool).await {
                tracing::warn!(%error, "could not read the certificate");
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pair_is_read_and_a_wrong_one_is_named() {
        let made = |names: &[&str]| {
            let names: Vec<String> = names.iter().map(|&name| name.into()).collect();
            let made = rcgen::generate_simple_self_signed(names).unwrap();
            (made.cert.pem(), made.signing_key.serialize_pem())
        };
        let (chain, key) = made(&["heya.example.com", "*.example.com", "192.168.1.5"]);
        let pair = read(&chain, &key).ok().unwrap();
        assert_eq!(
            pair.about.names,
            ["heya.example.com", "*.example.com", "192.168.1.5"]
        );
        assert!(pair.about.from < pair.about.until);
        // One file with the key and the certificate gives away no key.
        let both = read(&format!("{key}{chain}"), &key).ok().unwrap();
        assert_eq!(both.chain_text(), pair.chain_text());
        assert_eq!(both.chain_text().matches("-----BEGIN").count(), 1);
        assert_eq!(
            read(&both.chain_text(), &key).ok().unwrap().about,
            pair.about
        );
        let (_, other) = made(&["heya.example.com"]);
        let code = |chain: &str, key: &str| read(chain, key).err();
        assert_eq!(code(&chain, &other), Some("key_mismatch"));
        assert_eq!(code("", &key), Some("invalid_certificate"));
        assert_eq!(code(&key, &key), Some("invalid_certificate"));
        assert_eq!(code(&chain, &chain), Some("invalid_key"));
        let locked = key.replace("PRIVATE KEY", "ENCRYPTED PRIVATE KEY");
        assert_eq!(code(&chain, &locked), Some("key_encrypted"));
        assert_eq!(code(&made(&[]).0, &key), Some("invalid_certificate"));
    }
}
