//! A certificate authority on this computer. It checks the server at its port,
//! as Let's Encrypt does, and signs what the server asks for. It does not check
//! the signatures of the requests.
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderName, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, head, post},
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD as BASE64};
use rcgen::{CertificateParams, CertificateSigningRequestParams, CertifiedIssuer, KeyPair};
use reqwest::Method;
use rustls::{
    ClientConfig, DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use x509_parser::prelude::*;

use super::support::{Api, Postgres, Service};

const NAME: &str = "heya.example.com";
const DOMAIN: &str = "/v1/admin/network/domain";
const TOKEN: &str = "a-token-of-the-authority";

struct Authority {
    root: String,
    issuer: CertifiedIssuer<'static, KeyPair>,
    now: Mutex<Now>,
}

#[derive(Default)]
struct Now {
    /// The port that port 443 of the name leads to.
    port: Option<u16>,
    thumbprint: String,
    accounts: usize,
    issued: usize,
    proven: Option<bool>,
    chain: Option<String>,
    renew_now: bool,
}

type Shared = State<Arc<Authority>>;

impl Authority {
    async fn start() -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut params = CertificateParams::new(Vec::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = KeyPair::generate().unwrap();
        let authority = Arc::new(Self {
            root: format!("http://{}", listener.local_addr().unwrap()),
            issuer: CertifiedIssuer::self_signed(params, key).unwrap(),
            now: Mutex::default(),
        });
        let app = Router::new()
            .route("/directory", get(directory))
            .route("/nonce", head(async || with_nonce(StatusCode::OK, "", ())))
            .route("/account", post(account))
            .route("/order", post(new_order))
            .route("/order/1", post(order))
            .route("/part", post(part))
            .route("/check", post(check))
            .route("/finish", post(finish))
            .route("/chain", post(chain))
            .route("/renewal/{id}", get(renewal))
            .with_state(authority.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        authority
    }

    fn order(&self) -> Value {
        let now = self.now.lock().unwrap();
        let status = match (&now.chain, now.proven) {
            (Some(_), _) => "valid",
            (None, None) => "pending",
            (None, Some(true)) => "ready",
            (None, Some(false)) => "invalid",
        };
        json!({"status":status,"identifiers":[{"type":"dns","value":NAME}],
            "authorizations":[format!("{}/part", self.root)],
            "finalize":format!("{}/finish", self.root),
            "certificate":now.chain.as_ref().map(|_| format!("{}/chain", self.root))})
    }

    fn check_state(&self) -> Value {
        let proven = self.now.lock().unwrap().proven;
        let status = match proven {
            None => "pending",
            Some(true) => "valid",
            Some(false) => "invalid",
        };
        let mut check = json!({"type":"tls-alpn-01","url":format!("{}/check", self.root),
            "token":TOKEN,"status":status});
        if proven == Some(false) {
            check["error"] = json!({"type":"urn:ietf:params:acme:error:connection",
                "detail":"nobody is at port 443"});
        }
        check
    }
}

fn with_nonce(status: StatusCode, location: &str, body: impl IntoResponse) -> Response {
    let nonce = HeaderName::from_static("replay-nonce");
    let headers = [(nonce, "once"), (header::LOCATION, location)];
    (status, headers, body).into_response()
}

fn part_of(body: &Bytes, part: &str) -> Value {
    let request: Value = serde_json::from_slice(body).unwrap();
    let text = BASE64.decode(request[part].as_str().unwrap()).unwrap();
    serde_json::from_slice(&text).unwrap_or(Value::Null)
}

async fn directory(State(a): Shared) -> Json<Value> {
    let root = &a.root;
    Json(
        json!({"newNonce":format!("{root}/nonce"),"newAccount":format!("{root}/account"),
        "newOrder":format!("{root}/order"),"renewalInfo":format!("{root}/renewal")}),
    )
}

async fn account(State(a): Shared, body: Bytes) -> Response {
    let key = &part_of(&body, "protected")["jwk"];
    let text = |name: &str| key[name].as_str().unwrap().to_owned();
    let form = format!(
        r#"{{"crv":"{}","kty":"{}","x":"{}","y":"{}"}}"#,
        text("crv"),
        text("kty"),
        text("x"),
        text("y")
    );
    assert_eq!(part_of(&body, "payload")["termsOfServiceAgreed"], true);
    let mut now = a.now.lock().unwrap();
    now.thumbprint = BASE64.encode(Sha256::digest(form));
    now.accounts += 1;
    let location = format!("{}/account/1", a.root);
    with_nonce(
        StatusCode::CREATED,
        &location,
        Json(json!({"status":"valid"})),
    )
}

async fn new_order(State(a): Shared, body: Bytes) -> Response {
    let wish = part_of(&body, "payload");
    assert_eq!(wish["identifiers"], json!([{"type":"dns","value":NAME}]));
    {
        let mut now = a.now.lock().unwrap();
        now.proven = None;
        now.chain = None;
    }
    let location = format!("{}/order/1", a.root);
    with_nonce(StatusCode::CREATED, &location, Json(a.order()))
}

async fn order(State(a): Shared) -> Response {
    with_nonce(StatusCode::OK, "", Json(a.order()))
}

async fn part(State(a): Shared) -> Response {
    let check = a.check_state();
    let part = json!({"status":check["status"],"challenges":[check],
        "identifier":{"type":"dns","value":NAME}});
    with_nonce(StatusCode::OK, "", Json(part))
}

async fn check(State(a): Shared) -> Response {
    let (port, wanted) = {
        let now = a.now.lock().unwrap();
        (
            now.port,
            Sha256::digest(format!("{TOKEN}.{}", now.thumbprint)),
        )
    };
    let found = match port {
        Some(port) => proof_at(port).await,
        None => None,
    };
    a.now.lock().unwrap().proven = Some(found.is_some_and(|found| found == wanted[..]));
    with_nonce(StatusCode::OK, "", Json(a.check_state()))
}

async fn finish(State(a): Shared, body: Bytes) -> Response {
    assert_eq!(a.now.lock().unwrap().proven, Some(true));
    let wish = part_of(&body, "payload");
    let wish = BASE64.decode(wish["csr"].as_str().unwrap()).unwrap();
    let mut wish = CertificateSigningRequestParams::from_der(&wish.into()).unwrap();
    // An authority names its key and gives a number, which renewal asks with.
    wish.params.use_authority_key_identifier_extension = true;
    let made = wish.signed_by(&a.issuer).unwrap();
    {
        let mut now = a.now.lock().unwrap();
        now.chain = Some(format!("{}{}", made.pem(), a.issuer.pem()));
        now.issued += 1;
        now.renew_now = false;
    }
    with_nonce(StatusCode::OK, "", Json(a.order()))
}

async fn chain(State(a): Shared) -> Response {
    let chain = a.now.lock().unwrap().chain.clone().unwrap();
    with_nonce(StatusCode::OK, "", chain)
}

async fn renewal(State(a): Shared, Path(_): Path<String>) -> Response {
    let year = if a.now.lock().unwrap().renew_now {
        2020
    } else {
        2090
    };
    let window = json!({"start":format!("{year}-01-01T00:00:00Z"),
        "end":format!("{year}-01-02T00:00:00Z")});
    let wait = [(header::RETRY_AFTER, "21600")];
    (wait, Json(json!({"suggestedWindow":window}))).into_response()
}

/// Takes any certificate, since the one with the proof signs itself.
#[derive(Debug)]
struct Anything;

impl ServerCertVerifier for Anything {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
        ]
    }
}

/// The proof in the certificate that the server shows to an authority.
async fn proof_at(port: u16) -> Option<Vec<u8>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Anything))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"acme-tls/1".to_vec()];
    let stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
    let stream = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from(NAME).unwrap(), stream)
        .await
        .ok()?;
    let (_, session) = stream.get_ref();
    assert_eq!(session.alpn_protocol(), Some(&b"acme-tls/1"[..]));
    let shown = session.peer_certificates()?.first()?;
    let (_, shown) = X509Certificate::from_der(shown).unwrap();
    let proof = shown
        .extensions()
        .iter()
        .find(|e| e.oid.to_id_string() == "1.3.6.1.5.5.7.1.31")?;
    assert!(proof.critical);
    // An octet string of 32 bytes.
    Some(proof.value.strip_prefix(&[4, 32])?.to_vec())
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_domain_gets_its_certificate_and_a_new_one_in_time() {
    let authority = Authority::start().await;
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.setting(
        "HEYA_TEST_ACME_URL",
        &format!("{}/directory", authority.root),
    );
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner).await;
    let viewer = Api::login(&service, &server, &viewer).await;
    let port = reqwest::Url::parse(&server.url("/"))
        .unwrap()
        .port()
        .unwrap();
    // Until the server has looked again and `done` holds.
    let wait = async |what: &str, done: &dyn Fn(&Value) -> bool| {
        for _ in 0..120 {
            let domain = owner.get(DOMAIN).await["domain"].clone();
            if done(&domain) {
                return domain;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        panic!("{what}: {}", owner.get(DOMAIN).await);
    };

    assert_eq!(owner.get(DOMAIN).await, json!({"domain":null}));
    let set = json!({"name":"Heya.example.com","terms_agreed":true});
    viewer.request(Method::PUT, DOMAIN, Some(&set), 403).await;
    for (name, agreed, code) in [
        ("heya.local", true, "invalid_domain"),
        (NAME, false, "terms_not_agreed"),
    ] {
        let wrong = json!({"name":name,"terms_agreed":agreed});
        let problem = owner.request(Method::PUT, DOMAIN, Some(&wrong), 400).await;
        assert_eq!(problem["code"], code);
    }

    // Nothing leads to the server yet.
    owner.request(Method::PUT, DOMAIN, Some(&set), 200).await;
    let refused = wait("a refusal", &|d| d["problem"] != Value::Null).await;
    assert_eq!(refused["name"], NAME);
    assert_eq!(refused["problem"], "refused");
    assert_eq!(refused["detail"], "nobody is at port 443");
    assert_eq!(refused["ready"], false);

    authority.now.lock().unwrap().port = Some(port);
    assert_eq!(proof_at(port).await, None, "no proof without an order");
    owner.request(Method::PUT, DOMAIN, Some(&set), 200).await;
    let ready = wait("a certificate", &|d| d["ready"] == true).await;
    assert_eq!(ready["problem"], Value::Null);

    let client = reqwest::Client::builder()
        .no_proxy()
        // A change counts from the next connection on.
        .pool_max_idle_per_host(0)
        .tls_certs_only([
            reqwest::Certificate::from_pem(authority.issuer.pem().as_bytes()).unwrap(),
        ])
        .resolve(NAME, ([127, 0, 0, 1], port).into())
        .build()
        .unwrap();
    let live = format!("https://{NAME}:{port}/health/live");
    assert!(
        client
            .get(&live)
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );

    // The authority asks for a new one, for instance after a mistake of its own.
    let look = async || {
        sqlx::query("UPDATE server_domain SET next_at=now()")
            .execute(&db)
            .await
            .unwrap();
        let busy = "SELECT busy_until IS NULL AND next_at>now() FROM server_domain";
        for _ in 0..120 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if sqlx::query_scalar(busy).fetch_one(&db).await.unwrap() {
                return;
            }
        }
        panic!("the server did not look again");
    };
    look().await;
    assert_eq!(
        authority.now.lock().unwrap().issued,
        1,
        "not before its time"
    );
    authority.now.lock().unwrap().renew_now = true;
    look().await;
    {
        let now = authority.now.lock().unwrap();
        assert_eq!((now.issued, now.accounts), (2, 1));
    }
    let open: bool = sqlx::query_scalar(
        "SELECT sealed_account LIKE '%key%' OR sealed_key LIKE '%PRIVATE%'
         FROM server_domain, server_certificates",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!open);

    let none = owner.request(Method::DELETE, DOMAIN, None, 200).await;
    assert_eq!(none, json!({"domain":null}));
    assert!(client.get(&live).send().await.is_err());
}
