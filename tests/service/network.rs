use reqwest::Method;
use serde_json::{Value, json};

use super::support::{Api, Postgres, Service};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_administrator_turns_the_apps_on_and_off() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner).await;
    let viewer = Api::login(&service, &server, &viewer).await;

    for (app, call) in [
        ("jellyfin", "/system/info/public"),
        ("subsonic", "/rest/getOpenSubsonicExtensions"),
    ] {
        let switch = format!("/v1/admin/apps/{app}");
        let state = |enabled: bool| json!({"enabled":enabled,"sign_ins":0});
        let open = async || {
            let answer = reqwest::get(server.url(call)).await.unwrap();
            answer.status().as_u16()
        };
        assert_eq!(owner.get(&switch).await, state(false));
        assert_eq!(open().await, 404, "{app} before");
        let on = json!({"enabled":true});
        viewer.request(Method::PUT, &switch, Some(&on), 403).await;
        assert_eq!(open().await, 404, "{app} after a refusal");
        let answer = owner.request(Method::PUT, &switch, Some(&on), 200).await;
        assert_eq!(answer, state(true));
        assert_eq!(open().await, 200, "{app} on");
        let off = json!({"enabled":false});
        let answer = owner.request(Method::PUT, &switch, Some(&off), 200).await;
        assert_eq!(answer, state(false));
        assert_eq!(open().await, 404, "{app} off");
    }
    let written: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_log WHERE action LIKE '%.enabled' OR action LIKE '%.disabled'
         ORDER BY id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        written,
        [
            "jellyfin.enabled",
            "jellyfin.disabled",
            "subsonic.enabled",
            "subsonic.disabled"
        ]
    );
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn only_a_trusted_proxy_tells_who_asks() {
    const NETWORK: &str = "/v1/admin/network";
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner).await;
    let viewer = Api::login(&service, &server, &viewer).await;
    let http = reqwest::Client::new();
    let behind = async |sent: Option<&str>| {
        let mut ask = http
            .get(server.url(NETWORK))
            .bearer_auth(owner.session_token());
        if let Some(sent) = sent {
            ask = ask.header("x-forwarded-for", sent);
        }
        let answer = ask.send().await.unwrap().error_for_status().unwrap();
        answer.json::<Value>().await.unwrap()
    };
    let guess = async |name: &str| {
        let wrong = json!({"username":name,"password":"wrong"});
        let ask = http.post(server.url("/v1/sessions")).json(&wrong);
        let ask = ask.header("x-forwarded-for", "8.8.8.8");
        ask.send().await.unwrap().status().as_u16()
    };
    let refused = async |expected: usize| {
        // The 401 can arrive before the background task records the refusal.
        // Wait for this attempt, then check its address exactly once.
        super::support::eventually("the new refused sign-in", async || {
            let traffic = owner.get("/v1/admin/traffic").await;
            let recent = traffic["sign_ins"]["recent"].as_array().unwrap();
            (recent.len() >= expected).then(|| recent[0]["address"].clone())
        })
        .await
    };

    viewer.request(Method::GET, NETWORK, None, 403).await;
    let first = behind(None).await;
    assert_eq!(
        (&first["home"], &first["proxies"]),
        (&json!([]), &json!([]))
    );
    let usual = first["home_usual"].as_array().unwrap();
    assert!(usual.contains(&json!("192.168.0.0/16")), "{usual:?}");
    let here = json!({"address":"127.0.0.1","home":true,"proxy":null});
    assert_eq!(first["you"], here);
    assert_eq!(first["ignored_proxy"], Value::Null);

    // Nobody is trusted yet.
    let claimed = behind(Some("192.168.1.5")).await;
    assert_eq!(claimed["you"]["address"], "127.0.0.1");
    assert_eq!(claimed["you"]["home"], false);
    assert_eq!(claimed["ignored_proxy"]["address"], "127.0.0.1");
    assert_eq!(guess("nobody").await, 401);
    assert_eq!(refused(1).await, "127.0.0.1");

    let set = |home: &[&str], proxies: &[&str], revision: &Value| json!({"home":home,"proxies":proxies,"revision":revision});
    let start = &first["revision"];
    for (home, proxies, code, value) in [
        (vec!["home"], vec![], "invalid_network", json!("home")),
        (
            vec![],
            vec!["0.0.0.0/0"],
            "invalid_network",
            json!("0.0.0.0/0"),
        ),
        (vec!["10.0.0.1"; 65], vec![], "too_many", Value::Null),
    ] {
        let body = set(&home, &proxies, start);
        let problem = owner.request(Method::PUT, NETWORK, Some(&body), 400).await;
        assert_eq!(
            (&problem["code"], &problem["value"]),
            (&json!(code), &value)
        );
    }
    let body = set(&["192.168.1.7/24", "192.168.1.0/24"], &["127.0.0.1"], start);
    viewer.request(Method::PUT, NETWORK, Some(&body), 403).await;
    let saved = owner.request(Method::PUT, NETWORK, Some(&body), 200).await;
    assert_eq!(saved["home"], json!(["192.168.1.0/24"]));
    assert_eq!(saved["proxies"], json!(["127.0.0.1/32"]));
    let stale = owner.request(Method::PUT, NETWORK, Some(&body), 409).await;
    assert_eq!(stale["code"], "changed_meanwhile");

    // From now on the proxy is believed, and what stands left of a stranger is not.
    let you =
        |address: &str, home: bool| json!({"address":address,"home":home,"proxy":"127.0.0.1"});
    assert_eq!(
        behind(Some("192.168.1.5")).await["you"],
        you("192.168.1.5", true)
    );
    assert_eq!(
        behind(Some("192.168.2.5")).await["you"],
        you("192.168.2.5", false)
    );
    let forged = behind(Some("192.168.1.5, 8.8.8.8")).await;
    assert_eq!(forged["you"], you("8.8.8.8", false));
    assert_eq!(guess("nobody").await, 401);
    assert_eq!(refused(2).await, "8.8.8.8");

    let body = set(&[], &[], &saved["revision"]);
    let cleared = owner.request(Method::PUT, NETWORK, Some(&body), 200).await;
    assert_eq!(&cleared["revision"], start);
    assert_eq!(
        behind(Some("192.168.1.5")).await["you"]["address"],
        "127.0.0.1"
    );
    let written: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='network.configured'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(written, 2);
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_client_can_tell_that_another_address_is_the_same_server() {
    use base64::{Engine, prelude::BASE64_STANDARD};
    const OWN: &str = "/v1/admin/network/addresses";
    const LIST: &str = "/v1/server/addresses";
    let pg = Postgres::start().await;
    let (url, _db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner_account = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner_account).await;
    let viewer = Api::login(&service, &server, &viewer).await;
    let http = reqwest::Client::new();

    // The server of a test listens on this computer only.
    let first = owner.get(OWN).await;
    assert_eq!((&first["found"], &first["own"]), (&json!([]), &json!([])));
    viewer.request(Method::GET, OWN, None, 403).await;
    let start = &first["revision"];
    let set = |own: Value, revision: &Value| json!({"own":own,"revision":revision});
    let home = json!({"url":"http://192.168.1.5:3070","place":"home"});
    let outside = json!({"url":"https://heya.example.com","place":"outside"});
    for (own, code, value) in [
        (
            json!([{"url":"https://a.example.com/heya","place":"home"}]),
            "invalid_address",
            json!("https://a.example.com/heya"),
        ),
        (json!([home, home]), "invalid_address", home["url"].clone()),
        (json!(vec![&home; 33]), "too_many", Value::Null),
    ] {
        let problem = owner
            .request(Method::PUT, OWN, Some(&set(own, start)), 400)
            .await;
        assert_eq!(
            (&problem["code"], &problem["value"]),
            (&json!(code), &value)
        );
    }
    let typed = json!([home, {"url":"https://Heya.example.com:443/","place":"outside"}]);
    let saved = owner
        .request(Method::PUT, OWN, Some(&set(typed.clone(), start)), 200)
        .await;
    assert_eq!(saved["own"], json!([home, outside]));
    let stale = owner
        .request(Method::PUT, OWN, Some(&set(typed, start)), 409)
        .await;
    assert_eq!(stale["code"], "changed_meanwhile");

    let list = viewer.get(LIST).await;
    assert_eq!(list["addresses"], json!([home, outside]));
    let unknown = http.get(server.url(LIST)).send().await.unwrap();
    assert_eq!(unknown.status(), 401);

    // Without a sign-in, because a client must not show its token before.
    let challenge = "0f".repeat(32);
    let prove = async |url: &Value, challenge: &str, from: Option<&str>| {
        let mut ask = http
            .post(server.url("/v1/server/proof"))
            .json(&json!({"challenge":challenge,"url":url}));
        if let Some(from) = from {
            ask = ask.header("x-forwarded-for", from);
        }
        let answer = ask.send().await.unwrap();
        (
            answer.status().as_u16(),
            answer.json::<Value>().await.unwrap(),
        )
    };
    let key = BASE64_STANDARD
        .decode(list["key"].as_str().unwrap())
        .unwrap();
    let key = ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key);
    let id = list["server_id"].as_str().unwrap();
    for address in [&home, &outside] {
        let url = address["url"].as_str().unwrap();
        let (status, proof) = prove(&address["url"], &challenge, None).await;
        assert_eq!((status, &proof["server_id"]), (200, &list["server_id"]));
        let signature = BASE64_STANDARD
            .decode(proof["signature"].as_str().unwrap())
            .unwrap();
        let text = format!("heya-server-proof-v1\n{id}\n{challenge}\n{url}");
        key.verify(text.as_bytes(), &signature).unwrap();
        let other = text
            .replace("heya.example.com", "x.example.com")
            .replace("192.", "193.");
        key.verify(other.as_bytes(), &signature).unwrap_err();
    }
    let elsewhere = json!("https://other.example.com");
    for (url, from) in [(&elsewhere, None), (&home["url"], Some("192.168.1.9"))] {
        let (status, problem) = prove(url, &challenge, from).await;
        assert_eq!((status, &problem["code"]), (403, &json!("not_here")));
    }
    assert_eq!(
        prove(&outside["url"], &challenge, Some("8.8.8.8")).await.0,
        200
    );
    assert_eq!(prove(&outside["url"], "0F", None).await.0, 400);

    // Another start with the same data directory is the same server.
    drop(server);
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner_account).await;
    let again = owner.get(LIST).await;
    assert_eq!(
        (&again["server_id"], &again["key"]),
        (&list["server_id"], &list["key"])
    );
    drop(server);
    service.clear_setting("HEYA_DATA_DIR");
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner_account).await;
    let other = owner.get(LIST).await;
    assert_ne!(other["server_id"], list["server_id"]);
    assert_ne!(other["key"], list["key"]);
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_administrator_tries_a_port_from_outside() {
    use sha2::{Digest, Sha256};
    const TRY: &str = "/v1/admin/network/reach";
    /// What heya.media does, but on this computer.
    async fn knock(axum::Json(ask): axum::Json<Value>) -> axum::Json<Value> {
        let challenge = "0f".repeat(32);
        let port = ask["port"].as_u64().unwrap();
        let url = format!("http://127.0.0.1:{port}/v1/server/reach?challenge={challenge}");
        let mut open = false;
        if let Ok(answer) = reqwest::get(url).await {
            assert_eq!(answer.headers()["content-length"], "64");
            let mut hash = Sha256::new();
            hash.update(b"heya-reach-v1");
            hash.update(hex::decode(ask["secret"].as_str().unwrap()).unwrap());
            hash.update(hex::decode(challenge).unwrap());
            open = answer.text().await.unwrap() == hex::encode(hash.finalize());
        }
        axum::Json(json!({"address":"203.0.113.7","open":open,"same_address":false}))
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service_at = listener.local_addr().unwrap();
    let outside = axum::Router::new().route("/v1/reach", axum::routing::post(knock));
    tokio::spawn(async move { axum::serve(listener, outside).await.unwrap() });

    let pg = Postgres::start().await;
    let (url, _db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting(
        "HEYA_TEST_REACH_URL",
        format!("http://{service_at}/v1/reach"),
    );
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner).await;
    let viewer = Api::login(&service, &server, &viewer).await;
    let question = server.url(&format!("/v1/server/reach?challenge={}", "0f".repeat(32)));
    let silent = async || reqwest::get(&question).await.unwrap().status().as_u16();
    let port = reqwest::Url::parse(&server.url("/"))
        .unwrap()
        .port()
        .unwrap();

    assert_eq!(silent().await, 404);
    viewer
        .request(Method::POST, TRY, Some(&json!({"port":port})), 403)
        .await;
    let problem = owner
        .request(Method::POST, TRY, Some(&json!({"port":22})), 400)
        .await;
    assert_eq!(problem["code"], "invalid_port");
    let seen = owner
        .request(Method::POST, TRY, Some(&json!({"port":port})), 200)
        .await;
    assert_eq!(
        seen,
        json!({"address":"203.0.113.7","open":true,"same_address":false,
            "leads_here":null,"secure":null})
    );
    let free = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let seen = owner
        .request(Method::POST, TRY, Some(&json!({"port":free})), 200)
        .await;
    assert_eq!(seen["open"], false);
    // It answers nobody once the check is over.
    assert_eq!(silent().await, 404);
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_own_certificate_turns_on_https_at_the_same_port() {
    const FILES: &str = "/v1/admin/network/certificate";
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner_account = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner_account).await;
    let viewer = Api::login(&service, &server, &viewer).await;
    let made = rcgen::generate_simple_self_signed(["heya.test".to_owned()]).unwrap();
    let (chain, key) = (made.cert.pem(), made.signing_key.serialize_pem());
    let other = rcgen::generate_simple_self_signed(["heya.test".to_owned()]).unwrap();
    let secure = async |url: String| {
        let at = reqwest::Url::parse(&url).unwrap().port().unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([reqwest::Certificate::from_pem(chain.as_bytes()).unwrap()])
            .resolve("heya.test", ([127, 0, 0, 1], at).into())
            .build()
            .unwrap();
        let ask = client.get(format!("https://heya.test:{at}/System/Info/Public"));
        let answer = ask.send().await.ok()?.json::<Value>().await.unwrap();
        Some((at, answer["LocalAddress"].clone()))
    };

    let nothing = json!({"certificate":null,"problem":null});
    assert_eq!(owner.get(FILES).await, nothing);
    viewer.request(Method::GET, FILES, None, 403).await;
    assert!(secure(server.url("/")).await.is_none());
    let wrong = json!({"chain":chain,"key":other.signing_key.serialize_pem()});
    let problem = owner.request(Method::PUT, FILES, Some(&wrong), 400).await;
    assert_eq!(problem["code"], "key_mismatch");
    // Some tools write the key and the certificate into one file.
    let files = json!({"chain":format!("{key}{chain}"),"key":key});
    let set = owner.request(Method::PUT, FILES, Some(&files), 200).await;
    assert_eq!(set["certificate"]["names"], json!(["heya.test"]));
    assert!(!set.to_string().contains("PRIVATE"));

    owner
        .request(
            Method::PUT,
            "/v1/admin/apps/jellyfin",
            Some(&json!({"enabled":true})),
            200,
        )
        .await;
    // An app that comes over TLS is told an address with TLS.
    let (port, told) = secure(server.url("/")).await.unwrap();
    assert_eq!(told, format!("https://heya.test:{port}"));
    assert_eq!(owner.get(FILES).await, set);
    let stored: String = sqlx::query_scalar("SELECT chain||sealed_key FROM server_certificates")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(!stored.contains("PRIVATE"));

    drop(server);
    let server = service.start("serve").await;
    assert!(secure(server.url("/")).await.is_some());
    let owner = Api::login(&service, &server, &owner_account).await;
    assert_eq!(
        owner.request(Method::DELETE, FILES, None, 200).await,
        nothing
    );
    assert!(secure(server.url("/")).await.is_none());
}

/// A router that speaks NAT-PMP. It keeps the ports that it was asked for.
async fn pretend_router() -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::Mutex<Vec<(u16, u32)>>>,
) {
    let asked = std::sync::Arc::<std::sync::Mutex<Vec<(u16, u32)>>>::default();
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let at = socket.local_addr().unwrap();
    let list = asked.clone();
    tokio::spawn(async move {
        let mut text = [0; 100];
        while let Ok((_, from)) = socket.recv_from(&mut text).await {
            let answer = match text[..2] {
                // It does not know the newer protocol.
                [2, _] => vec![0, 129, 0, 1, 0, 0, 0, 1],
                [0, 0] => vec![0, 128, 0, 0, 0, 0, 0, 1, 8, 8, 4, 4],
                _ => {
                    let outside = u16::from_be_bytes([text[6], text[7]]);
                    let seconds = u32::from_be_bytes([text[8], text[9], text[10], text[11]]);
                    list.lock().unwrap().push((outside, seconds));
                    [&[0, 130, 0, 0, 0, 0, 0, 1], &text[4..12]].concat()
                }
            };
            let _ = socket.send_to(&answer, from).await;
        }
    });
    (at, asked)
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_port_opens_only_with_https_for_everybody_outside() {
    const SECURE: &str = "/v1/admin/network/secure";
    const PORT: &str = "/v1/admin/network/router";
    let (router, asked) = pretend_router().await;
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.setting("HEYA_TEST_ROUTER", router.to_string());
    service.cli(&["migrate"]).await;
    let owner_account = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner_account).await;
    let viewer = Api::login(&service, &server, &viewer).await;
    for path in [SECURE, PORT] {
        viewer.request(Method::GET, path, None, 403).await;
    }
    let open = json!({"enabled":true,"outside_port":443,"inside_address":"192.168.1.10","inside_port":3070});
    let required = json!({"secure":"required"});

    // Nothing opens, and nobody is locked out, without a certificate.
    let problem = owner
        .request(Method::PUT, SECURE, Some(&required), 409)
        .await;
    assert_eq!(problem["code"], "https_missing");
    let problem = owner.request(Method::PUT, PORT, Some(&open), 409).await;
    assert_eq!(problem["code"], "not_ready");
    assert_eq!(
        owner.get(PORT).await["missing"],
        json!(["https", "required"])
    );

    let made = rcgen::generate_simple_self_signed(["heya.test".to_owned()]).unwrap();
    let files = json!({"chain":made.cert.pem(),"key":made.signing_key.serialize_pem()});
    owner
        .request(
            Method::PUT,
            "/v1/admin/network/certificate",
            Some(&files),
            200,
        )
        .await;
    let now = owner
        .request(Method::PUT, SECURE, Some(&required), 200)
        .await;
    assert_eq!(now, json!({"secure":"required","possible":true,"you":true}));

    // Somebody whom an unknown proxy passes on over HTTP counts as outside.
    let outside = async |scheme: &str, path: &str| {
        let ask = reqwest::Client::new()
            .get(server.url(path))
            .header("x-forwarded-for", "8.8.8.8")
            .header("x-forwarded-proto", scheme);
        ask.send().await.unwrap().status().as_u16()
    };
    assert_eq!(outside("http", "/v1/server/addresses").await, 403);
    assert_eq!(outside("https", "/v1/server/addresses").await, 401);
    assert_eq!(outside("http", "/health/live").await, 200);
    // At home everything goes on.
    owner.get(SECURE).await;

    let wrong = json!({"enabled":true,"outside_port":22,"inside_address":null,"inside_port":null});
    let problem = owner.request(Method::PUT, PORT, Some(&wrong), 400).await;
    assert_eq!(problem["code"], "invalid_port");
    assert!(asked.lock().unwrap().is_empty());
    owner.request(Method::PUT, PORT, Some(&open), 200).await;
    let until = async |done: &dyn Fn(&Value) -> bool| {
        for _ in 0..100 {
            let now = owner.get(PORT).await;
            if done(&now) {
                return now;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("the port did not change: {}", owner.get(PORT).await);
    };
    let now = until(&|now| !now["open"].is_null()).await;
    assert_eq!(now["open"]["way"], "nat_pmp");
    assert_eq!(now["open"]["port"], 443);
    assert_eq!(now["open"]["address"], "8.8.4.4");
    assert_eq!(now["problem"], Value::Null);
    assert_eq!(*asked.lock().unwrap(), [(443, 3600)]);

    // Without HTTPS for everybody the port closes by itself.
    let off = json!({"secure":"off"});
    owner.request(Method::PUT, SECURE, Some(&off), 200).await;
    let now = until(&|now| now["open"].is_null()).await;
    assert_eq!(now["missing"], json!(["required"]));
    assert_eq!(asked.lock().unwrap().last(), Some(&(0, 0)));
    let kept: Option<String> = sqlx::query_scalar("SELECT made_way FROM router_port")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(kept, None);
}
