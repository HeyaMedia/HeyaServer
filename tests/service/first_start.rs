//! An empty server takes its administrator and libraries from the environment.
use serde_json::json;
use sqlx::PgPool;

use super::support::{Api, Postgres, Service};

async fn made(db: &PgPool) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM accounts),(SELECT count(*) FROM libraries),
                (SELECT count(*) FROM river_job WHERE args->>'id' IN (SELECT id::text FROM libraries))",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_empty_server_is_made_from_the_environment_once() {
    const SECRET: &str = "a quiet invented password";
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let files = tempfile::tempdir().unwrap();
    let folder = |name: &str| files.path().join(name).to_str().unwrap().to_owned();
    std::fs::create_dir(folder("films")).unwrap();
    std::fs::write(folder("password"), format!("{SECRET}\n")).unwrap();
    let mut service = Service::new(url);
    service.setting("HEYA_OFFLINE", "true");
    service.cli(&["migrate"]).await;
    let serve = ["serve", "--listen", "127.0.0.1:0"];

    // A mistake stops the start in words, and leaves nothing half made.
    service.setting("HEYA_ADMIN_NAME", "anna");
    service
        .failure(&serve, "HEYA_ADMIN_PASSWORD_FILE too")
        .await;
    service.setting("HEYA_ADMIN_PASSWORD_FILE", folder("password"));
    let both = format!(
        "Films=movies:{};Songs=music:{}",
        folder("films"),
        folder("songs")
    );
    service.setting("HEYA_LIBRARIES", both);
    service
        .failure(&serve, "Is it passed to the container?")
        .await;
    assert_eq!(made(&db).await, (0, 0, 0));

    std::fs::create_dir(folder("songs")).unwrap();
    let running = service.start("serve").await;
    assert_eq!(made(&db).await, (1, 2, 2));
    let account = json!({"username": "anna", "password": SECRET});
    let anna = Api::login(&service, &running, &account).await;
    let libraries = anna.get("/v1/admin/libraries").await.to_string();
    assert!(libraries.contains("Films") && libraries.contains("Songs"));
    assert_eq!(
        libraries.matches(r#""watch":true"#).count(),
        2,
        "{libraries}"
    );
    let log = running.log();
    assert!(
        !log.contains(SECRET) && !log.contains("one-time code"),
        "{log}"
    );
    running.stop().await;

    // Another start with other values changes nothing, not even with a mistake.
    service.setting("HEYA_ADMIN_NAME", "berta");
    service.setting("HEYA_LIBRARIES", "Books=books:/nowhere");
    let running = service.start("serve").await;
    assert_eq!(made(&db).await, (1, 2, 2));
    Api::login(&service, &running, &account).await;
    running.stop().await;
}
