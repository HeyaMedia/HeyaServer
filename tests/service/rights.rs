//! What an account may do, per route family.

use reqwest::Method;
use serde_json::{Value, json};

use super::support::{Api, Postgres, Service};

fn text(value: &Value) -> &str {
    value.as_str().expect("string")
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_account_with_all_libraries_gets_new_ones() {
    let pg = Postgres::start().await;
    let (url, _) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner).await;
    let viewer = Api::login(&service, &server, &viewer).await;
    let id = text(&viewer.get("/v1/sessions/current").await["id"]).to_owned();
    let path = format!("/v1/admin/users/{id}");
    let folders = tempfile::tempdir().unwrap();
    let add = async |name: &str| {
        let folder = folders.path().join(name);
        std::fs::create_dir(&folder).unwrap();
        service
            .cli(&["library", "add", name, "movies", folder.to_str().unwrap()])
            .await;
    };
    let names = async || {
        let rows = viewer.get("/v1/libraries").await;
        let mut names: Vec<String> = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|row| text(&row["name"]).to_owned())
            .collect();
        names.sort();
        names
    };
    add("one").await;

    let both = json!({"all_libraries":true,"library_ids":[]});
    owner.request(Method::PATCH, &path, Some(&both), 400).await;
    let all = json!({"all_libraries":true});
    owner.request(Method::PATCH, &path, Some(&all), 204).await;
    assert_eq!(names().await, ["one"]);
    add("two").await;
    assert_eq!(names().await, ["one", "two"]);

    // Taking one away ends it: later libraries stay out.
    service.cli(&["user", "revoke", "viewer", "one"]).await;
    add("three").await;
    assert_eq!(names().await, ["two"]);
    let users = owner.get("/v1/admin/users").await;
    let row = users.as_array().unwrap();
    let row = row.iter().find(|row| row["username"] == "viewer").unwrap();
    assert_eq!(row["all_libraries"], false);
    server.stop().await;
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
