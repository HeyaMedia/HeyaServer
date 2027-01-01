//! Passwords, names and the audit list of accounts.
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_wrong_current_password_counts_like_a_wrong_sign_in() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let credentials = service.create_account("viewer", false).await;
    let server = service.start("serve").await;
    let viewer = Api::login(&service, &server, &credentials).await;
    let phone = Api::login(&service, &server, &credentials).await;
    let password = credentials["password"].as_str().unwrap();
    let change = async |current: &str, status: u16| {
        let body = json!({"current_password":current,"password":"second-password"});
        viewer
            .request(Method::PUT, "/v1/account/password", Some(&body), status)
            .await
    };

    for _ in 0..5 {
        assert_eq!(change("wrong", 403).await["code"], "wrong_password");
    }
    // Wrong tries sign nobody out.
    phone.get("/v1/sessions/current").await;
    // The right password clears the count, as a sign-in does.
    change(password, 204).await;
    for _ in 0..10 {
        change("wrong", 403).await;
    }
    for current in ["wrong", "second-password"] {
        assert_eq!(change(current, 429).await["code"], "too_many_attempts");
    }
    // One count for both ways to try a password.
    let body = json!({"username":"viewer","password":"second-password"});
    let refused = Api::public(&service, &server)
        .request(Method::POST, "/v1/sessions", Some(&body), 429)
        .await;
    assert_eq!(refused["code"], "too_many_attempts");
    viewer.get("/v1/sessions/current").await;

    // Each wrong password that was tried stays on record. A refusal for too
    // many attempts tried none.
    let recorded: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log l JOIN accounts a ON a.id=l.account_id
         WHERE l.action='account.password_refused' AND a.username='viewer'
           AND l.object_key=a.id::text",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(recorded, 15);
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn one_name_rule_for_new_accounts_and_older_names_keep_working() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    for name in ["x".repeat(101).as_str(), "tab\there", " spaced"] {
        service
            .failure(
                &["user", "add", name, "--password-stdin"],
                "A name has 1 to 100 characters",
            )
            .await;
    }

    // An account that an older command made.
    service.create_account("older", false).await;
    let name = format!("tab\t{}", "x".repeat(90));
    sqlx::query("UPDATE accounts SET username=$1 WHERE username='older'")
        .bind(&name)
        .execute(&db)
        .await
        .unwrap();
    service
        .cli_input(&["user", "password", &name, "--password-stdin"], "changed")
        .await;
    service.cli(&["user", "disable", &name]).await;
    service.cli(&["user", "enable", &name]).await;
    let server = service.start("serve").await;
    let body = json!({"username":name,"password":"changed"});
    Api::login(&service, &server, &body).await;
}

async fn written(db: &PgPool) -> Vec<(String, Uuid, Option<String>, Option<Uuid>)> {
    sqlx::query("SELECT action,object_key,summary,account_id FROM audit_log ORDER BY id")
        .fetch_all(db)
        .await
        .unwrap()
        .iter()
        .map(|row| {
            let key: String = row.get("object_key");
            (
                row.get("action"),
                Uuid::parse_str(&key).unwrap_or_default(),
                row.get("summary"),
                row.get("account_id"),
            )
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn account_commands_are_listed_without_passwords() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().canonicalize().unwrap();
    service
        .cli(&["library", "add", "films", "movies", path.to_str().unwrap()])
        .await;
    let before = written(&db).await.len();

    let credentials: Value = service.create_account("member", false).await;
    let id: Uuid = sqlx::query_scalar("SELECT id FROM accounts WHERE username='member'")
        .fetch_one(&db)
        .await
        .unwrap();
    service.cli(&["user", "grant", "member", "films"]).await;
    service.cli(&["user", "revoke", "member", "films"]).await;
    service
        .cli_input(
            &["user", "password", "member", "--password-stdin"],
            "very-private-password",
        )
        .await;
    service.cli(&["user", "disable", "member"]).await;
    service.cli(&["user", "enable", "member"]).await;
    service.cli(&["user", "promote", "member"]).await;
    service.cli(&["user", "list"]).await;

    let rows = written(&db).await.split_off(before);
    let actions: Vec<&str> = rows.iter().map(|row| row.0.as_str()).collect();
    assert_eq!(
        actions,
        [
            "user.created",
            "user.grants",
            "user.grants",
            "user.password",
            "user.status",
            "user.status",
            "user.role",
        ]
    );
    for (action, account, summary, actor) in &rows {
        assert_eq!(*account, id, "{action}");
        assert_eq!(
            summary.as_deref(),
            Some("member · command line"),
            "{action}"
        );
        assert_eq!(*actor, None, "{action}");
    }
    let text: String =
        sqlx::query_scalar("SELECT coalesce(string_agg(a::text,' '),'') FROM audit_log a")
            .fetch_one(&db)
            .await
            .unwrap();
    for secret in [
        "very-private-password",
        credentials["password"].as_str().unwrap(),
        "argon2",
    ] {
        assert!(!text.contains(secret));
    }
}

#[path = "accounts/two_step.rs"]
mod two_step;
