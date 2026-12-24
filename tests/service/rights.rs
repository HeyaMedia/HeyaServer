//! What an account may do, per route family.

use reqwest::Method;
use serde_json::{Value, json};

use super::support::{Api, Postgres, Service};

fn text(value: &Value) -> &str {
    value.as_str().expect("string")
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn one_administrator_stays() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let one = service.create_account("one", true).await;
    let two = service.create_account("two", true).await;
    let server = service.start("serve").await;
    let first = Api::login(&service, &server, &one).await;
    let second = Api::login(&service, &server, &two).await;
    let path = async |api: &Api<'_>| {
        format!(
            "/v1/admin/users/{}",
            text(&api.get("/v1/sessions/current").await["id"])
        )
    };
    let (first_path, second_path) = (path(&first).await, path(&second).await);
    let body = json!({"admin":false});

    // Each demotes the other at the same moment. Only one change happens.
    let (a, b) = tokio::join!(
        first.send_status(Method::PATCH, &second_path, Some(&body)),
        second.send_status(Method::PATCH, &first_path, Some(&body)),
    );
    assert_eq!(
        [a, b].iter().filter(|&&code| code == 204).count(),
        1,
        "{a} {b}"
    );
    let left: Vec<String> =
        sqlx::query_scalar("SELECT username FROM accounts WHERE is_admin AND NOT disabled")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(left.len(), 1);
    service
        .cli_result(&["user", "disable", &left[0]], false)
        .await;
    server.stop().await;
}
