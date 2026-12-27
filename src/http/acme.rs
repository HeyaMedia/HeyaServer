//! A certificate from Let's Encrypt for the own domain, and its renewal.
//!
//! The authority connects to port 443 of the domain and asks for a certificate
//! that holds a proof (TLS-ALPN-01, RFC 8737). The proof is in the database, so
//! any process that has the port can answer.
use std::{pin::Pin, sync::Arc, time::Duration};

use axum::{
    body::Bytes,
    http::{Request, Response},
};
use chrono::{DateTime, Utc};
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, BodyWrapper, BytesResponse,
    CertificateIdentifier, ChallengeType, Error, HttpClient, Identifier, LetsEncrypt, NewAccount,
    NewOrder, OrderStatus, Problem, RetryPolicy,
};
use rand_core::{OsRng, RngCore};
use rustls::{
    ServerConfig,
    pki_types::PrivatePkcs8KeyDer,
    server::ClientHello,
    sign::{CertifiedKey, SingleCertAndKey},
};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use tokio::sync::Semaphore;

use super::{
    certificate,
    cloudflare::{self, Proofs},
};
use crate::smb::secret;

const PROTOCOL: &[u8] = b"acme-tls/1";
const SCOPE: &[u8] = b"acme account";
const WHAT: &str = "the key of the account at the certificate authority";
/// How long one order may take, as PostgreSQL writes it.
const TURN: &str = "10 minutes";
/// Anybody can ask for a proof, and must not take the connections to the database.
static ASKING: Semaphore = Semaphore::const_new(2);
const LOOK: Duration = Duration::from_secs(5);
/// Between two attempts that fail, in minutes. The authority allows five
/// refusals for one name in an hour.
const AGAIN: [i32; 4] = [15, 60, 360, 1440];

type Done<T> = Result<T, Trouble>;

/// Why there is no certificate: a code for the client, and the words of the
/// authority.
#[derive(Debug)]
struct Trouble(&'static str, String);

impl From<Error> for Trouble {
    fn from(error: Error) -> Self {
        let code = match &error {
            Error::Api(problem) => match problem.r#type.as_deref() {
                Some("urn:ietf:params:acme:error:rateLimited") => "too_many_orders",
                _ => "refused",
            },
            Error::Timeout(_) => "not_finished",
            Error::Other(_) => "not_reached",
            _ => "failed",
        };
        // The words of the authority alone, without the name of the error.
        let words = match error {
            Error::Api(Problem {
                detail: Some(detail),
                ..
            }) => detail,
            error => error.to_string(),
        };
        Self(code, words)
    }
}

impl From<cloudflare::Trouble> for Trouble {
    fn from(cloudflare::Trouble(code, detail): cloudflare::Trouble) -> Self {
        Self(code, detail)
    }
}

impl From<anyhow::Error> for Trouble {
    fn from(error: anyhow::Error) -> Self {
        Self("failed", error.to_string())
    }
}

impl From<sqlx::Error> for Trouble {
    fn from(error: sqlx::Error) -> Self {
        tracing::warn!(%error, "could not store what the certificate needs");
        Self("failed", String::new())
    }
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(super) struct Domain {
    pub(super) name: String,
    /// There is a valid certificate for the name.
    #[sqlx(skip)]
    ready: bool,
    /// Why the last attempt failed. `refused` means that the authority does not
    /// accept the name, or did not find this server at port 443 of it. The
    /// codes of Cloudflare are possible too.
    problem: Option<String>,
    /// What the authority said, in English.
    detail: Option<String>,
    /// When the server looks at the certificate again.
    next_at: DateTime<Utc>,
}

pub(super) async fn read(pool: &PgPool) -> sqlx::Result<Option<Domain>> {
    let domain: Option<Domain> =
        sqlx::query_as("SELECT name,problem,detail,next_at FROM server_domain")
            .fetch_optional(pool)
            .await?;
    let Some(mut domain) = domain else {
        return Ok(None);
    };
    let names = [domain.name.clone()];
    domain.ready = current(pool, &names).await?.is_some();
    Ok(Some(domain))
}

/// The certificate of the authority, when it is for these names and valid.
async fn current(pool: &PgPool, names: &[String]) -> sqlx::Result<Option<certificate::Pair>> {
    let pair = certificate::from_authority(pool).await?;
    Ok(pair.filter(|pair| {
        names.iter().all(|name| pair.about.covers(name)) && pair.about.until > Utc::now()
    }))
}

/// The name in the form that the network uses, or nothing when no authority
/// can know it.
pub(super) fn name(text: &str) -> Option<String> {
    let text = text.trim().trim_end_matches('.');
    if text.contains(|c: char| !(c.is_alphanumeric() || c == '-' || c == '.')) {
        return None;
    }
    let url = reqwest::Url::parse(&format!("https://{text}/")).ok()?;
    let name = url.domain()?.to_owned();
    let (_, last) = name.rsplit_once('.')?;
    let labels = name
        .split('.')
        .all(|l| (1..=63).contains(&l.len()) && !l.starts_with('-') && !l.ends_with('-'));
    let private = ["local", "lan", "internal", "localhost", "test", "invalid"];
    (labels && name.len() <= 253 && last.len() > 1 && !private.contains(&last)).then_some(name)
}

/// The answer to a check of the authority, when this connection is one.
pub(super) async fn answer(pool: &PgPool, hello: &ClientHello<'_>) -> Option<Option<ServerConfig>> {
    if !hello.alpn()?.any(|protocol| protocol == PROTOCOL) {
        return None;
    }
    let name = hello.server_name().map(str::to_ascii_lowercase);
    Some(match name {
        Some(name) => proof(pool, name).await,
        None => None,
    })
}

async fn proof(pool: &PgPool, name: String) -> Option<ServerConfig> {
    let _turn = ASKING.acquire().await.ok()?;
    let digest: Vec<u8> =
        sqlx::query_scalar("SELECT proof FROM server_domain WHERE name=$1 AND proof IS NOT NULL")
            .bind(&name)
            .fetch_optional(pool)
            .await
            .ok()??;
    proof_config(name, &digest)
        .inspect_err(
            |error| tracing::error!(%error, "could not make the proof for the certificate"),
        )
        .ok()
}

/// The certificate with the proof. rustls would refuse it in `door::config`,
/// where it compares the key: it does not know the critical extension.
fn proof_config(name: String, digest: &[u8]) -> anyhow::Result<ServerConfig> {
    let mut params = rcgen::CertificateParams::new(vec![name])?;
    params.custom_extensions = vec![rcgen::CustomExtension::new_acme_identifier(digest)];
    let key = rcgen::KeyPair::generate()?;
    let made = params.self_signed(&key)?;
    let key = PrivatePkcs8KeyDer::from(key.serialize_der());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let key = provider.key_provider.load_private_key(key.into())?;
    let pair = CertifiedKey::new(vec![made.der().clone()], key);
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(SingleCertAndKey::from(pair)));
    config.alpn_protocols = vec![PROTOCOL.to_vec()];
    Ok(config)
}

/// Get and renew the certificate for as long as the server runs.
pub(crate) fn follow(pool: &PgPool) {
    let pool = pool.clone();
    tokio::spawn(async move {
        loop {
            // The certificate can take minutes, and the address must not wait.
            let (address, certificate) = tokio::join!(cloudflare::turn(&pool), turn(&pool));
            if let Err(error) = address.and(certificate) {
                tracing::warn!(%error, "could not look after the domain");
            }
            tokio::time::sleep(LOOK).await;
        }
    });
}

#[derive(sqlx::FromRow)]
struct Turn {
    name: String,
    directory: Option<String>,
    sealed_account: Option<String>,
    failures: i32,
    /// Tells a domain that was set anew in the meantime from this one.
    changed_at: DateTime<Utc>,
}

async fn turn(pool: &PgPool) -> sqlx::Result<()> {
    let turn: Option<Turn> = sqlx::query_as(
        "UPDATE server_domain SET busy_until=now()+$1::text::interval
         WHERE next_at<=now() AND (busy_until IS NULL OR busy_until<=now())
         RETURNING name,directory,sealed_account,failures,changed_at",
    )
    .bind(TURN)
    .fetch_optional(pool)
    .await?;
    let Some(turn) = turn else {
        return Ok(());
    };
    let result = tokio::time::timeout(Duration::from_secs(540), look_after(pool, &turn))
        .await
        .unwrap_or_else(|_| Err(Trouble("not_finished", String::new())));
    let (next, failures, trouble) = match result {
        Ok(next) => (next, 0, None),
        Err(trouble) => {
            tracing::warn!(code = trouble.0, detail = trouble.1, "no new certificate");
            let step = usize::try_from(turn.failures).unwrap_or(0);
            let minutes = AGAIN[step.min(AGAIN.len() - 1)];
            let next = Utc::now() + chrono::Duration::minutes(minutes.into());
            (next, turn.failures.saturating_add(1), Some(trouble))
        }
    };
    let (problem, detail) = trouble.map_or((None, None), |Trouble(code, detail)| {
        let detail: String = detail.chars().take(1000).collect();
        (Some(code), (!detail.is_empty()).then_some(detail))
    });
    sqlx::query(
        "UPDATE server_domain SET next_at=$2,failures=$3,problem=$4,detail=$5,busy_until=NULL,
             proof=NULL
         WHERE changed_at=$1",
    )
    .bind(turn.changed_at)
    .bind(next)
    .bind(failures)
    .bind(problem)
    .bind(detail)
    .execute(pool)
    .await?;
    Ok(())
}

/// Order a certificate when it is time, and say when to look again.
async fn look_after(pool: &PgPool, turn: &Turn) -> Done<DateTime<Utc>> {
    let account = account(pool, turn).await?;
    let proofs = Proofs::new(pool).await?;
    let mut names = vec![turn.name.clone()];
    // Only a record can prove a name that leads into the home.
    names.extend(proofs.as_ref().and_then(|proofs| proofs.home.clone()));
    if let Some(pair) = current(pool, &names).await? {
        let next = renewal(&account, &pair).await;
        if next > Utc::now() {
            return Ok(next);
        }
    }
    let ordered = order(pool, turn, &account, &names, proofs.as_ref()).await;
    if let Some(proofs) = &proofs {
        proofs.remove(pool).await;
    }
    let (chain, key) = ordered?;
    let pair = certificate::read(&chain, &key).map_err(|code| Trouble(code, String::new()))?;
    let mut tx = pool.begin().await?;
    let same: Option<bool> =
        sqlx::query_scalar("SELECT true FROM server_domain WHERE changed_at=$1 FOR UPDATE")
            .bind(turn.changed_at)
            .fetch_optional(&mut *tx)
            .await?;
    if same.is_some() {
        certificate::store(&mut tx, "acme", &pair, &key).await?;
        tx.commit().await?;
        certificate::load(pool).await?;
    }
    Ok(tomorrow())
}

fn tomorrow() -> DateTime<Utc> {
    Utc::now() + chrono::Duration::days(1)
}

/// When to renew. The authority says it (RFC 9773), and may change its mind.
async fn renewal(account: &Account, pair: &certificate::Pair) -> DateTime<Utc> {
    let about = &pair.about;
    let third = about.until - (about.until - about.from) / 3;
    let asked = match CertificateIdentifier::try_from(&pair.chain[0]) {
        Ok(id) => account.renewal_info(&id).await.ok(),
        Err(_) => None,
    };
    let at = asked.and_then(|(info, _)| {
        let window = info.suggested_window;
        let start = window.start.unix_timestamp();
        let length = u64::try_from(window.end.unix_timestamp() - start).ok()?;
        // Everybody at another moment, as the authority wishes.
        let into = OsRng.next_u64() % length.max(1);
        DateTime::from_timestamp(start + i64::try_from(into).ok()?, 0)
    });
    match at.unwrap_or(third) {
        at if at <= Utc::now() => at,
        // Ask again each day, since the moment can move.
        at => at.min(tomorrow()),
    }
}

async fn account(pool: &PgPool, turn: &Turn) -> Done<Account> {
    let directory = std::env::var("HEYA_TEST_ACME_URL")
        .unwrap_or_else(|_| LetsEncrypt::Production.url().into());
    let client = || Account::builder_with_http(Box::new(Http::new()));
    if let Some(sealed) = &turn.sealed_account
        && turn.directory.as_ref() == Some(&directory)
    {
        // With another data directory the key is lost. A new account is free.
        if let Ok(text) = secret::open(SCOPE, sealed, WHAT) {
            let credentials: AccountCredentials =
                // The error could quote the key.
                serde_json::from_slice(&text)
                    .map_err(|_| Trouble("failed", "the stored account is damaged".into()))?;
            return Ok(client().from_credentials(credentials).await?);
        }
    }
    let wish = NewAccount {
        contact: &[],
        terms_of_service_agreed: true,
        only_return_existing: false,
    };
    let (account, credentials) = client().create(&wish, directory.clone(), None).await?;
    let text = serde_json::to_vec(&credentials).map_err(anyhow::Error::from)?;
    sqlx::query("UPDATE server_domain SET directory=$2,sealed_account=$3 WHERE changed_at=$1")
        .bind(turn.changed_at)
        .bind(directory)
        .bind(secret::seal(SCOPE, &text, WHAT)?)
        .execute(pool)
        .await?;
    Ok(account)
}

/// The chain and the key of a new certificate.
async fn order(
    pool: &PgPool,
    turn: &Turn,
    account: &Account,
    names: &[String],
    proofs: Option<&Proofs>,
) -> Done<(String, String)> {
    let names: Vec<_> = names.iter().cloned().map(Identifier::Dns).collect();
    let mut order = account.new_order(&NewOrder::new(&names)).await?;
    if let Some(proofs) = proofs {
        let mut parts = order.authorizations();
        while let Some(part) = parts.next().await {
            let mut part = part?;
            if part.status == AuthorizationStatus::Valid {
                continue;
            }
            let challenge = part
                .challenge(ChallengeType::Dns01)
                .ok_or_else(|| Trouble("refused", "no DNS-01".into()))?;
            let Identifier::Dns(name) = challenge.identifier().identifier else {
                continue;
            };
            let value = challenge.key_authorization().dns_value();
            proofs.publish(pool, name, &value).await?;
        }
        proofs.spread().await;
    }
    let kind = || match proofs {
        Some(_) => ChallengeType::Dns01,
        None => ChallengeType::TlsAlpn01,
    };
    let mut parts = order.authorizations();
    while let Some(part) = parts.next().await {
        let mut part = part?;
        if part.status == AuthorizationStatus::Valid {
            continue;
        }
        let mut challenge = part
            .challenge(kind())
            .ok_or_else(|| Trouble("refused", "no TLS-ALPN-01".into()))?;
        let proof = challenge.key_authorization().digest().as_ref().to_vec();
        sqlx::query("UPDATE server_domain SET proof=$2 WHERE changed_at=$1")
            .bind(turn.changed_at)
            .bind(proof)
            .execute(pool)
            .await?;
        challenge.set_ready().await?;
    }
    let patience = RetryPolicy::new()
        .initial_delay(Duration::from_secs(1))
        .timeout(Duration::from_secs(120));
    match order.poll_ready(&patience).await {
        Ok(OrderStatus::Invalid) => return Err(refusal(&mut order).await),
        // The check says more than the order does.
        Err(Error::Api(problem)) => {
            let refusal = refusal(&mut order).await;
            return Err(if refusal.1.is_empty() {
                Error::Api(problem).into()
            } else {
                refusal
            });
        }
        other => other?,
    };
    let key = order.finalize().await?;
    let chain = order.poll_certificate(&patience).await?;
    Ok((chain, key))
}

/// Why the authority refused, which stands at the check and not at the order.
async fn refusal(order: &mut instant_acme::Order) -> Trouble {
    let mut words = String::new();
    let mut parts = order.authorizations();
    while let Some(Ok(mut part)) = parts.next().await {
        if let Ok(state) = part.refresh().await {
            let errors = state.challenges.iter().filter_map(|c| c.error.as_ref());
            words.extend(errors.filter_map(|error| error.detail.clone()));
        }
    }
    Trouble("refused", words)
}

/// The library's requests go through the client of this server.
struct Http(Arc<reqwest::Result<reqwest::Client>>);

impl Http {
    fn new() -> Self {
        let client = crate::outbound::builder()
            .timeout(Duration::from_secs(30))
            .build();
        Self(Arc::new(client))
    }
}

impl HttpClient for Http {
    fn request(
        &self,
        request: Request<BodyWrapper<Bytes>>,
    ) -> Pin<Box<dyn Future<Output = Result<BytesResponse, Error>> + Send>> {
        let client = self.0.clone();
        Box::pin(async move {
            let other = |error: reqwest::Error| Error::Other(Box::new(error));
            let client = match &*client {
                Ok(client) => client,
                Err(_) => return Err(Error::Str("no HTTP client")),
            };
            let (parts, body) = request.into_parts();
            let body = axum::body::to_bytes(axum::body::Body::new(body), 1 << 20)
                .await
                .map_err(|error| Error::Other(Box::new(error)))?;
            let request = reqwest::Request::try_from(Request::from_parts(parts, body));
            let answer = client.execute(request.map_err(other)?).await;
            let answer = answer.map_err(other)?;
            let (mut parts, ()) = Response::new(()).into_parts();
            parts.status = answer.status();
            parts.headers = answer.headers().clone();
            let body = Box::new(answer.bytes().await.map_err(other)?);
            Ok(BytesResponse { parts, body })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{name, proof_config};

    #[test]
    fn a_certificate_with_a_proof_can_be_shown() {
        proof_config("heya.example.com".into(), &[7; 32]).unwrap();
    }

    #[test]
    fn only_a_name_that_an_authority_can_know_is_taken() {
        for (text, taken) in [
            ("Heya.Example.com", "heya.example.com"),
            (" heya.example.com. ", "heya.example.com"),
            ("bücher.example", "xn--bcher-kva.example"),
        ] {
            assert_eq!(name(text).as_deref(), Some(taken), "{text}");
        }
        for text in [
            "",
            "heya",
            "heya.local",
            "192.168.1.5",
            "*.example.com",
            "https://example.com",
            "example.com:443",
            "example.com/x",
            "me@example.com",
            "-a.example.com",
            "a..example.com",
        ] {
            assert_eq!(name(text), None, "{text}");
        }
    }
}
