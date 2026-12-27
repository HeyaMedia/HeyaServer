//! A certificate authority on this computer. It checks the server at its port,
//! as Let's Encrypt does, and signs what the server asks for. It does not check
//! the signatures of the requests.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderName, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, head, patch, post},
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
    /// The names of the order, and whether each is proven.
    names: Vec<(String, Option<bool>)>,
    /// The records at Cloudflare.
    records: Vec<Value>,
    next_record: usize,
    /// What heya.media tells the server.
    address: &'static str,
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
            .route("/part/{number}", post(part))
            .route("/check/{number}/{kind}", post(check))
            .route("/finish", post(finish))
            .route("/chain", post(chain))
            .route("/renewal/{id}", get(renewal))
            .route("/reach", post(reach))
            .route("/zones", get(zones))
            .route("/zones/zone-1/dns_records", get(records).post(add_record))
            .route(
                "/zones/zone-1/dns_records/{id}",
                patch(change_record).delete(delete_record),
            )
            .with_state(authority.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        authority
    }

    fn order(&self) -> Value {
        let now = self.now.lock().unwrap();
        let any = |state| now.names.iter().any(|name| name.1 == state);
        let status = match &now.chain {
            Some(_) => "valid",
            None if any(Some(false)) => "invalid",
            None if any(None) => "pending",
            None => "ready",
        };
        let parts = 0..now.names.len();
        let parts: Vec<_> = parts.map(|i| format!("{}/part/{i}", self.root)).collect();
        let names = now.names.iter();
        let names: Vec<_> = names.map(|n| json!({"type":"dns","value":n.0})).collect();
        json!({"status":status,"identifiers":names,"authorizations":parts,
            "finalize":format!("{}/finish", self.root),
            "certificate":now.chain.as_ref().map(|_| format!("{}/chain", self.root))})
    }

    fn check_state(&self, number: usize, kind: &str) -> Value {
        let proven = self.now.lock().unwrap().names[number].1;
        let status = match proven {
            None => "pending",
            Some(true) => "valid",
            Some(false) => "invalid",
        };
        let mut check = json!({"type":kind,"url":format!("{}/check/{number}/{kind}", self.root),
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
    let names = wish["identifiers"].as_array().unwrap().iter();
    let names = names.map(|name| (name["value"].as_str().unwrap().to_owned(), None));
    {
        let mut now = a.now.lock().unwrap();
        now.names = names.collect();
        now.chain = None;
    }
    let location = format!("{}/order/1", a.root);
    with_nonce(StatusCode::CREATED, &location, Json(a.order()))
}

async fn order(State(a): Shared) -> Response {
    with_nonce(StatusCode::OK, "", Json(a.order()))
}

async fn part(State(a): Shared, Path(number): Path<usize>) -> Response {
    let checks = ["tls-alpn-01", "dns-01"].map(|kind| a.check_state(number, kind));
    let name = a.now.lock().unwrap().names[number].0.clone();
    let part = json!({"status":checks[0]["status"],"challenges":checks,
        "identifier":{"type":"dns","value":name}});
    with_nonce(StatusCode::OK, "", Json(part))
}

async fn check(State(a): Shared, Path((number, kind)): Path<(usize, String)>) -> Response {
    let (port, wanted, record) = {
        let now = a.now.lock().unwrap();
        let wanted = Sha256::digest(format!("{TOKEN}.{}", now.thumbprint));
        let name = format!("_acme-challenge.{}", now.names[number].0);
        let text = format!("\"{}\"", BASE64.encode(wanted));
        let mut records = now.records.iter();
        let record =
            records.any(|r| r["type"] == "TXT" && r["name"] == name && r["content"] == text);
        (now.port, wanted, record)
    };
    let proven = match (kind.as_str(), port) {
        ("dns-01", _) => record,
        (_, Some(port)) => proof_at(port)
            .await
            .is_some_and(|found| found == wanted[..]),
        _ => false,
    };
    a.now.lock().unwrap().names[number].1 = Some(proven);
    with_nonce(StatusCode::OK, "", Json(a.check_state(number, &kind)))
}

async fn finish(State(a): Shared, body: Bytes) -> Response {
    let proven = |now: &Now| now.names.iter().all(|name| name.1 == Some(true));
    assert!(proven(&a.now.lock().unwrap()));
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

async fn reach(State(a): Shared, Json(ask): Json<Value>) -> Json<Value> {
    let address = a.now.lock().unwrap().address;
    let named = ask.get("name").map(|name| name == NAME);
    Json(json!({"address":address,"open":named,"same_address":null,
        "leads_here":named,"secure":named}))
}

fn fine(result: Value) -> Response {
    Json(json!({"success":true,"errors":[],"messages":[],"result":result})).into_response()
}

async fn zones(headers: HeaderMap) -> Response {
    let zone = |n: usize, name: &str| json!({"id":format!("zone-{n}"),"name":name});
    match headers[header::AUTHORIZATION].to_str().unwrap() {
        "Bearer one-zone" => fine(json!([zone(1, "example.com")])),
        "Bearer two-zones" => fine(json!([zone(1, "example.com"), zone(2, "example.org")])),
        _ => {
            let no = json!({"success":false,"errors":[{"code":1000,"message":"no"}],"result":null});
            (StatusCode::FORBIDDEN, Json(no)).into_response()
        }
    }
}

async fn records(State(a): Shared, Query(query): Query<HashMap<String, String>>) -> Response {
    let now = a.now.lock().unwrap();
    assert!(query.contains_key("name.exact"));
    // As if Cloudflare did not know the filter any more.
    fine(json!(now.records))
}

async fn add_record(State(a): Shared, Json(mut record): Json<Value>) -> Response {
    let mut now = a.now.lock().unwrap();
    now.next_record += 1;
    record["id"] = json!(format!("record-{}", now.next_record));
    now.records.push(record.clone());
    fine(record)
}

async fn change_record(
    State(a): Shared,
    Path(id): Path<String>,
    Json(record): Json<Value>,
) -> Response {
    let mut now = a.now.lock().unwrap();
    let own = now.records.iter_mut().find(|r| r["id"] == id).unwrap();
    for (key, value) in record.as_object().unwrap() {
        own[key] = value.clone();
    }
    fine(own.clone())
}

async fn delete_record(State(a): Shared, Path(id): Path<String>) -> Response {
    a.now.lock().unwrap().records.retain(|r| r["id"] != id);
    fine(json!({"id":id}))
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
        format!("{}/directory", authority.root),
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

    assert_eq!(
        owner.get(DOMAIN).await,
        json!({"domain":null,"cloudflare":null,"left":[]})
    );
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
    assert_eq!(none, json!({"domain":null,"cloudflare":null,"left":[]}));
    assert!(client.get(&live).send().await.is_err());
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_domain_at_cloudflare_follows_the_server() {
    const CLOUDFLARE: &str = "/v1/admin/network/domain/cloudflare";
    let authority = Authority::start().await;
    let other = json!({"id":"theirs","type":"CNAME","name":NAME,"content":"shop.example.net",
        "proxied":true,"comment":null});
    let mail = json!({"id":"mail","type":"MX","name":NAME,"content":"mail.example.net",
        "proxied":false,"comment":null});
    let heya = json!({"id":"heya","type":"A","name":NAME,"content":"9.9.9.1",
        "proxied":false,"comment":"made by Heya (another)"});
    let shop = json!({"id":"shop","type":"CNAME","name":"shop.example.com",
        "content":"shop.example.net","proxied":false,"comment":null});
    {
        let mut now = authority.now.lock().unwrap();
        now.records = vec![other, heya, mail.clone(), shop.clone()];
        now.address = "8.8.8.8";
    }
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.setting(
        "HEYA_TEST_ACME_URL",
        format!("{}/directory", authority.root),
    );
    service.setting("HEYA_TEST_CLOUDFLARE_URL", authority.root.clone());
    service.setting("HEYA_TEST_REACH_URL", format!("{}/reach", authority.root));
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner).await;
    let addresses = || {
        let now = authority.now.lock().unwrap();
        let own = now.records.iter().filter(|r| r["type"] == "A");
        let mut own: Vec<_> = own
            .map(|r| {
                format!(
                    "{} {}",
                    r["name"].as_str().unwrap(),
                    r["content"].as_str().unwrap()
                )
            })
            .collect();
        own.sort();
        own
    };
    let wait = async |what: &str, done: &dyn Fn(&Value) -> bool| {
        for _ in 0..120 {
            let all = owner.get(DOMAIN).await;
            if done(&all) {
                return all;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        panic!("{what}: {}", owner.get(DOMAIN).await);
    };

    let refuse = async |body: Value, status: u16, code: &str| {
        let problem = owner
            .request(Method::PUT, CLOUDFLARE, Some(&body), status)
            .await;
        assert_eq!(problem["code"], code, "{problem}");
        problem
    };
    refuse(json!({"token":"one-zone"}), 409, "no_domain").await;
    let set = json!({"name":NAME,"terms_agreed":true});
    owner.request(Method::PUT, DOMAIN, Some(&set), 200).await;
    refuse(json!({"token":"wrong"}), 400, "token_refused").await;
    refuse(json!({"token":"two-zones"}), 400, "token_too_wide").await;
    let far = json!({"token":"one-zone","home_address":"8.8.4.4"});
    refuse(far, 400, "invalid_home_address").await;
    let taken = refuse(json!({"token":"one-zone"}), 409, "name_taken").await;
    assert_eq!(
        taken["value"],
        format!("{NAME}: CNAME shop.example.net, A 9.9.9.1")
    );
    assert_eq!(authority.now.lock().unwrap().records.len(), 4);

    let mut body = json!({"token":"one-zone","take_over":true,"home_address":"192.168.1.5"});
    owner
        .request(Method::PUT, CLOUDFLARE, Some(&body), 200)
        .await;
    let ready = wait("records and a certificate", &|all| {
        all["domain"]["ready"] == true && all["cloudflare"]["records"][1] != Value::Null
    });
    let ready = ready.await;
    assert_eq!(ready["cloudflare"]["address"], "8.8.8.8");
    assert_eq!(ready["cloudflare"]["problem"], Value::Null);
    assert!(!ready.to_string().contains("one-zone"));
    let home = format!("home.{NAME} 192.168.1.5");
    assert_eq!(addresses(), [format!("{NAME} 8.8.8.8"), home.clone()]);
    let certificate = owner.get("/v1/admin/network/certificate").await;
    let names = &certificate["certificate"]["names"];
    assert_eq!(names, &json!([NAME, format!("home.{NAME}")]));
    let quiet = |now: &Now| now.records.iter().all(|r| r["type"] != "TXT");
    assert!(quiet(&authority.now.lock().unwrap()), "a proof stayed");

    let all = json!({"port":443,"domain":true});
    let seen = owner
        .request(Method::POST, "/v1/admin/network/reach", Some(&all), 200)
        .await;
    assert_eq!(
        (&seen["leads_here"], &seen["secure"]),
        (&json!(true), &json!(true))
    );

    // The home gets another address.
    authority.now.lock().unwrap().address = "9.9.9.9";
    sqlx::query("UPDATE server_cloudflare SET next_at=now()")
        .execute(&db)
        .await
        .unwrap();
    wait("the new address", &|all| {
        all["cloudflare"]["address"] == "9.9.9.9"
    })
    .await;
    wait("the new record", &|all| {
        all["cloudflare"]["records"][0]["content"] == "9.9.9.9"
    })
    .await;
    assert_eq!(addresses(), [format!("{NAME} 9.9.9.9"), home]);

    // Without the token in the request, the stored one stays.
    body = json!({});
    owner
        .request(Method::PUT, CLOUDFLARE, Some(&body), 200)
        .await;
    wait("one record", &|all| {
        all["cloudflare"]["records"][1] == Value::Null
    })
    .await;
    let gone = owner.request(Method::DELETE, CLOUDFLARE, None, 200).await;
    assert_eq!(gone["cloudflare"], Value::Null);
    assert_eq!(gone["left"], json!([]));
    assert_eq!(authority.now.lock().unwrap().records, [mail, shop]);
}
