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
    let refused = async || {
        let traffic = owner.get("/v1/admin/traffic").await;
        traffic["sign_ins"]["recent"][0]["address"].clone()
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
    assert_eq!(refused().await, "127.0.0.1");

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
    assert_eq!(refused().await, "8.8.8.8");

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
