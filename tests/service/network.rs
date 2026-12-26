use reqwest::Method;
use serde_json::json;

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
