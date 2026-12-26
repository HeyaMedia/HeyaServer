//! A television signs in with a code that somebody allows in Heya.
use reqwest::Method;
use serde_json::{Value, json};

use super::support::{Api, Postgres, Service};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_television_signs_in_with_a_code() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    sqlx::query("INSERT INTO config(key,value) VALUES ('jellyfin_api','true')")
        .execute(&db)
        .await
        .unwrap();
    let owner = service.create_account("code-owner", false).await;
    let running = service.start("serve").await;
    let alice = Api::login(&service, &running, &owner).await;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let app =
        r#"MediaBrowser Client="Wholphin", Device="Living Room", DeviceId="tv-1", Version="1.1.2""#;
    let ask = async |method: Method, path: &str, token: Option<&str>, body: Option<Value>| {
        let sent = match token {
            Some(token) => format!("{app}, Token=\"{token}\""),
            None => app.to_owned(),
        };
        let mut request = http
            .request(method, running.url(path))
            .header("authorization", sent);
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        let text = response.bytes().await.unwrap();
        (status, serde_json::from_slice(&text).unwrap_or(Value::Null))
    };
    let sign_in = async |secret: &Value| {
        let path = "/Users/AuthenticateWithQuickConnect";
        ask(Method::POST, path, None, Some(json!({"Secret": secret}))).await
    };

    let (status, on) = ask(Method::GET, "/QuickConnect/Enabled", None, None).await;
    assert_eq!((status, on), (200, json!(true)));
    let (status, asked) = ask(Method::POST, "/QuickConnect/Initiate", None, None).await;
    assert_eq!(status, 200, "{asked}");
    assert_eq!(asked["Authenticated"], false);
    let (secret, code) = (&asked["Secret"], asked["Code"].as_str().unwrap());
    let state = format!("/QuickConnect/Connect?secret={}", secret.as_str().unwrap());
    let (status, waiting) = ask(Method::GET, &state, None, None).await;
    assert_eq!((status, &waiting["Authenticated"]), (200, &json!(false)));
    // Neither the code nor a secret that nobody allowed signs in.
    assert_eq!(sign_in(secret).await.0, 401);
    assert_eq!(sign_in(&json!(code)).await.0, 401);

    // The account sees who asks, and then allows it.
    let path = format!("/v1/devices/codes/{code}");
    let stranger = Api::public(&service, &running);
    stranger.request(Method::GET, &path, None, 401).await;
    stranger.request(Method::POST, &path, None, 401).await;
    let device = alice.get(&path).await;
    assert_eq!(device["app"], "Wholphin");
    assert_eq!(device["device"], "Living Room");
    assert_eq!(device["address"], "127.0.0.1");
    assert_eq!(device["home"], true);
    alice.request(Method::POST, &path, None, 204).await;
    alice.request(Method::POST, &path, None, 404).await;

    let (_, allowed) = ask(Method::GET, &state, None, None).await;
    assert_eq!(allowed["Authenticated"], true);
    let (status, signed) = sign_in(secret).await;
    assert_eq!(status, 200, "{signed}");
    assert_eq!(signed["User"]["Name"], "code-owner");
    let token = signed["AccessToken"].as_str().unwrap();
    assert_eq!(
        ask(Method::GET, "/Users/Me", Some(token), None).await.0,
        200
    );
    // An app that failed can send its log.
    let report = Some(json!("it broke"));
    let path = "/ClientLog/Document";
    assert_eq!(ask(Method::POST, path, None, report.clone()).await.0, 401);
    let (status, kept) = ask(Method::POST, path, Some(token), report).await;
    assert_eq!(status, 200, "{kept}");
    assert!(kept["FileName"].as_str().unwrap().ends_with(".log"));
    // The secret works once, and the television stands among the devices.
    assert_eq!(sign_in(secret).await.0, 401);
    let devices = alice.get("/v1/sessions").await.to_string();
    assert!(devices.contains("Wholphin, Living Room"), "{devices}");

    // A sign-in that ended cannot let a device in any more.
    let (_, late) = ask(Method::POST, "/QuickConnect/Initiate", None, None).await;
    let path = format!("/v1/devices/codes/{}", late["Code"].as_str().unwrap());
    alice.request(Method::POST, &path, None, 204).await;
    alice
        .request(Method::DELETE, "/v1/sessions/current", None, 204)
        .await;
    assert_eq!(sign_in(&late["Secret"]).await.0, 401);
    assert!(!running.log().contains(secret.as_str().unwrap()));
    running.stop().await;
}
