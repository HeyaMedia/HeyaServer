use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{Api, Postgres, Service, eventually};

const TOKENS: &str = "/v1/account/tokens";

fn text(value: &Value) -> &str {
    value.as_str().expect("string")
}

fn ids(rows: &Value) -> Vec<&str> {
    rows.as_array()
        .expect("list")
        .iter()
        .map(|row| text(&row["id"]))
        .collect()
}

async fn create(api: &Api<'_>, body: Value) -> Value {
    api.request(Method::POST, TOKENS, Some(&body), 201).await
}

/// The token no longer authenticates.
async fn ended(api: &Api<'_>) {
    api.request(Method::GET, "/v1/libraries", None, 401).await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn personal_api_tokens() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner_login = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let bearer = |token: &Value| Api::bearer(&service, &server, text(&token["token"]));
    let owner = Api::login(&service, &server, &owner_login).await;

    for body in [
        json!({"name":"   "}),
        json!({"name":"x".repeat(81)}),
        json!({"name":"line\nbreak"}),
        json!({"name":"script","days":0}),
        json!({"name":"script","days":3651}),
    ] {
        owner.request(Method::POST, TOKENS, Some(&body), 400).await;
    }
    let lasting = create(&owner, json!({"name":"  Backup script  "})).await;
    assert_eq!(lasting["name"], "Backup script");
    assert_eq!(text(&lasting["token"]).len(), 64);
    assert_eq!(lasting["expires_at"], Value::Null);
    assert_eq!(lasting["last_used_at"], Value::Null);
    let short = create(&owner, json!({"name":"x".repeat(80),"days":30})).await;
    let lifetime: bool = sqlx::query_scalar(
        "SELECT expires_at=created_at+interval '30 days' FROM account_sessions WHERE id=$1",
    )
    .bind(Uuid::parse_str(text(&short["id"])).unwrap())
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(lifetime);
    let listed = owner.get(TOKENS).await;
    assert_eq!(ids(&listed), [text(&short["id"]), text(&lasting["id"])]);
    assert!(!listed.to_string().contains(text(&lasting["token"])));
    assert!(listed[0]["expires_at"].is_string());

    // A token reads like a sign-in, and its first use is recorded at once.
    let script = bearer(&lasting);
    assert_eq!(script.get("/v1/libraries").await, json!([]));
    assert_eq!(script.get("/v1/sessions/current").await["admin"], true);
    script.get("/v1/admin/libraries").await;
    let listed = owner.get(TOKENS).await;
    assert!(listed[1]["last_used_at"].is_string());
    assert_eq!(listed[0]["last_used_at"], Value::Null);

    // Credentials stay out of reach, even for the token of an administrator.
    let sign_in = text(&owner.get("/v1/sessions").await[0]["id"]).to_owned();
    let me = text(&owner.get("/v1/sessions/current").await["id"]).to_owned();
    let password = json!({"current_password":owner_login["password"],"password":"replacement"});
    let user = format!("/v1/admin/users/{me}");
    for (method, path, body) in [
        (Method::GET, TOKENS.to_owned(), None),
        (
            Method::POST,
            TOKENS.to_owned(),
            Some(json!({"name":"more"})),
        ),
        (
            Method::DELETE,
            format!("{TOKENS}/{}", text(&short["id"])),
            None,
        ),
        (Method::PUT, "/v1/account/password".into(), Some(password)),
        (Method::GET, "/v1/sessions".into(), None),
        (Method::DELETE, format!("/v1/sessions/{sign_in}"), None),
        (Method::DELETE, "/v1/sessions/others".into(), None),
        (Method::DELETE, "/v1/sessions/current".into(), None),
        (Method::GET, "/v1/admin/users".into(), None),
        (
            Method::POST,
            "/v1/admin/users".into(),
            Some(json!({"username":"intruder","password":"intruder"})),
        ),
        (
            Method::PATCH,
            user.clone(),
            Some(json!({"password":"taken"})),
        ),
        (Method::DELETE, user.clone(), None),
        (Method::GET, "/v1/admin/sessions".into(), None),
        (
            Method::DELETE,
            format!("/v1/admin/sessions/{sign_in}"),
            None,
        ),
        (
            Method::PUT,
            "/v1/admin/translation/deepl/key".into(),
            Some(json!({"key":"aaaaaaaaaaaaaaaa"})),
        ),
        (
            Method::DELETE,
            "/v1/admin/translation/deepl/key".into(),
            None,
        ),
        (
            Method::PUT,
            "/v1/admin/subtitles".into(),
            Some(json!({"api_key":"aaaaaaaaaa","username":"a","password":"b"})),
        ),
        (Method::DELETE, "/v1/admin/subtitles".into(), None),
        (
            Method::PUT,
            "/v1/admin/network/router".into(),
            Some(json!({"enabled":true,"outside_port":443})),
        ),
        (
            Method::PUT,
            "/v1/admin/network/addresses".into(),
            Some(json!({"own":[],"revision":0})),
        ),
        (
            Method::PUT,
            "/v1/admin/lastfm".into(),
            Some(json!({"api_key":"a".repeat(32),"secret":"b".repeat(32)})),
        ),
        (Method::DELETE, "/v1/admin/lastfm".into(), None),
    ] {
        let refused = script.request(method, &path, body.as_ref(), 403).await;
        assert_eq!(refused["code"], "sign_in_required", "{path}");
    }
    assert_eq!(ids(&owner.get(TOKENS).await).len(), 2);

    // Sign-in lists and counts leave tokens out. Administrators see and mark them.
    assert_eq!(ids(&owner.get("/v1/sessions").await), [sign_in.as_str()]);
    assert_eq!(owner.get("/v1/admin/users").await[0]["sessions"], 1);
    assert_eq!(
        owner.get("/v1/admin/overview").await["counts"]["sessions"],
        1
    );
    let all = owner.get("/v1/admin/sessions").await;
    let rows = all.as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows.iter().filter(|r| r["api_token"] == true).count(), 2);
    let row = rows.iter().find(|r| r["id"] == lasting["id"]).unwrap();
    assert_eq!(row["expires_at"], "9999-12-31T00:00:00Z");
    assert_eq!(row["client_name"], "Backup script");
    let printed = service.json(&["session", "list", "owner"]).await;
    let printed = printed.as_array().unwrap();
    assert_eq!(printed.len(), 3);
    assert_eq!(printed.iter().filter(|r| r["api_token"] == true).count(), 2);

    // Each revocation route matches only its own kind.
    owner
        .request(
            Method::DELETE,
            &format!("/v1/sessions/{}", text(&short["id"])),
            None,
            404,
        )
        .await;
    owner
        .request(Method::DELETE, &format!("{TOKENS}/{sign_in}"), None, 404)
        .await;
    let other = Api::login(&service, &server, &owner_login).await;
    let signed_out = owner
        .request(Method::DELETE, "/v1/sessions/others", None, 200)
        .await;
    assert_eq!(signed_out["revoked"], 1);
    ended(&other).await;
    script.get("/v1/libraries").await;

    // A token of another account cannot be revoked, not even by an administrator.
    let viewer_login = json!({"username":"viewer","password":"viewer-password"});
    let viewer_id = owner
        .request(Method::POST, "/v1/admin/users", Some(&viewer_login), 201)
        .await["id"]
        .take();
    let viewer_path = format!("/v1/admin/users/{}", text(&viewer_id));
    let viewer = Api::login(&service, &server, &viewer_login).await;
    let foreign = create(&viewer, json!({"name":"viewer script"})).await;
    owner
        .request(
            Method::DELETE,
            &format!("{TOKENS}/{}", text(&foreign["id"])),
            None,
            404,
        )
        .await;

    let short_api = bearer(&short);
    let short_path = format!("{TOKENS}/{}", text(&short["id"]));
    short_api.get("/v1/libraries").await;
    owner.request(Method::DELETE, &short_path, None, 204).await;
    ended(&short_api).await;
    owner.request(Method::DELETE, &short_path, None, 404).await;

    // Expiry ends a token. A token that nobody used for a long time still works,
    // and the cleanup task removes only the expired one.
    let expiring = create(&owner, json!({"name":"expiring","days":1})).await;
    let expired = Uuid::parse_str(text(&expiring["id"])).unwrap();
    sqlx::query(
        "UPDATE account_sessions SET created_at=now()-interval '2 days',
             last_seen_at=now()-interval '2 days', expires_at=now()-interval '1 day'
         WHERE id=$1",
    )
    .bind(expired)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE account_sessions SET created_at=now()-interval '900 days',
             last_seen_at=now()-interval '800 days' WHERE id=$1",
    )
    .bind(Uuid::parse_str(text(&lasting["id"])).unwrap())
    .execute(&db)
    .await
    .unwrap();
    ended(&bearer(&expiring)).await;
    assert_eq!(ids(&owner.get(TOKENS).await), [text(&lasting["id"])]);
    owner
        .request(Method::DELETE, &format!("{TOKENS}/{expired}"), None, 404)
        .await;
    owner
        .request(Method::POST, "/v1/admin/schedules/cleanup/runs", None, 202)
        .await;
    let worker = service.start("worker").await;
    eventually("expired token removed", async || {
        let kept: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT FROM account_sessions WHERE id=$1)")
                .bind(expired)
                .fetch_one(&db)
                .await
                .unwrap();
        (!kept).then_some(())
    })
    .await;
    worker.stop().await;
    script.get("/v1/libraries").await;

    // The limit counts live tokens of one account.
    let mut last = Value::Null;
    for number in 1..50 {
        last = create(&owner, json!({"name":format!("token {number}")})).await;
    }
    let full = owner
        .request(Method::POST, TOKENS, Some(&json!({"name":"extra"})), 409)
        .await;
    assert_eq!(full["code"], "token_limit");
    owner
        .request(
            Method::DELETE,
            &format!("{TOKENS}/{}", text(&last["id"])),
            None,
            204,
        )
        .await;
    create(&owner, json!({"name":"extra"})).await;

    // Changing your own password keeps tokens unless the request revokes them.
    let change = |current: &str, next: &str, revoke: Option<bool>| {
        let mut body = json!({"current_password":current,"password":next});
        if let Some(revoke) = revoke {
            body["revoke_api_tokens"] = json!(revoke);
        }
        body
    };
    let foreign_api = bearer(&foreign);
    let phone = Api::login(&service, &server, &viewer_login).await;
    let body = change("viewer-password", "second-password", None);
    viewer
        .request(Method::PUT, "/v1/account/password", Some(&body), 204)
        .await;
    ended(&phone).await;
    foreign_api.get("/v1/libraries").await;
    let body = change("second-password", "third-password", Some(true));
    viewer
        .request(Method::PUT, "/v1/account/password", Some(&body), 204)
        .await;
    ended(&foreign_api).await;
    viewer.get("/v1/libraries").await;
    assert_eq!(viewer.get(TOKENS).await, json!([]));
    script.get("/v1/libraries").await;

    // An administrator reset, disabling and deleting stop tokens at once.
    let reset = create(&viewer, json!({"name":"before reset"})).await;
    let reset_api = bearer(&reset);
    reset_api.get("/v1/libraries").await;
    let body = json!({"password":"fourth-password"});
    owner
        .request(Method::PATCH, &viewer_path, Some(&body), 204)
        .await;
    ended(&reset_api).await;

    let login = json!({"username":"viewer","password":"fourth-password"});
    let viewer = Api::login(&service, &server, &login).await;
    let disabled = create(&viewer, json!({"name":"before disabling"})).await;
    let disabled_api = bearer(&disabled);
    disabled_api.get("/v1/libraries").await;
    for enabled in [false, true] {
        let body = json!({"enabled":enabled});
        owner
            .request(Method::PATCH, &viewer_path, Some(&body), 204)
            .await;
        ended(&disabled_api).await;
    }

    let viewer = Api::login(&service, &server, &login).await;
    let deleted = create(&viewer, json!({"name":"before deleting"})).await;
    let deleted_api = bearer(&deleted);
    deleted_api.get("/v1/libraries").await;
    owner.request(Method::DELETE, &viewer_path, None, 204).await;
    ended(&deleted_api).await;

    // An administrator can revoke one token from the session list.
    let path = format!("/v1/admin/sessions/{}", text(&lasting["id"]));
    owner.request(Method::DELETE, &path, None, 204).await;
    ended(&script).await;
    server.stop().await;
}
