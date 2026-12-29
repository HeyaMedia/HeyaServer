//! What an administrator does at the machine, without a server or a sign-in.
use std::fs;

use serde_json::Value;
use sqlx::PgPool;

use super::support::{Postgres, Service};

#[tokio::test]
async fn help_and_version_identify_the_server() {
    let service = Service::new("postgres://127.0.0.1:1/unreachable".into());
    let version = service.cli(&["--version"]).await;
    assert_eq!(version.trim(), concat!("heya ", env!("CARGO_PKG_VERSION")));
    let help = service.cli(&["--help"]).await;
    assert_eq!(help.lines().next(), Some(env!("CARGO_PKG_DESCRIPTION")));
}

async fn marked(db: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM library_files WHERE status='missing'")
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn missing_files_are_confirmed_at_the_machine_only_as_shown() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let folder = base.join("Films");
    let away = base.join("Away");
    fs::create_dir(&folder).unwrap();
    let film = |number: u32| folder.join(format!("Film {number:02} (2001).mkv"));
    for number in 0..24 {
        fs::write(film(number), number.to_string()).unwrap();
    }
    let path = folder.to_str().unwrap();
    service
        .cli(&["library", "add", "films", "movies", path])
        .await;
    let scan = ["library", "scan", "films", "--probe-limit", "0"];
    service.cli(&scan).await;
    // More than half of them at once is a question.
    for number in 0..13 {
        fs::remove_file(film(number)).unwrap();
    }
    let list = ["library", "missing", "list", "films"];
    let mut held = Value::Null;
    for _ in 0..4 {
        service.cli(&scan).await;
        held = serde_json::from_str(&service.cli(&list).await).unwrap();
        if held["total"] == 13 {
            break;
        }
    }
    assert_eq!(held["total"], 13, "{held}");

    let as_of = held["as_of"].as_str().unwrap().to_owned();
    let confirm = |count: &'static str| {
        [
            "library", "missing", "confirm", "films", count, "--as-of", &as_of,
        ]
    };
    service
        .failure(&confirm("14"), "the list is not as given")
        .await;
    assert_eq!(marked(&db).await, 0);

    // A file that is held after the list was made is not confirmed with it.
    fs::remove_file(film(13)).unwrap();
    let mut now = Value::Null;
    for _ in 0..4 {
        service.cli(&scan).await;
        now = serde_json::from_str(&service.cli(&list).await).unwrap();
        if now["total"] == 14 {
            break;
        }
    }
    assert_eq!(now["total"], 14, "{now}");
    // The new count does not fit the old time.
    service
        .failure(&confirm("14"), "the list is not as given")
        .await;

    // A disk that is gone leaves no folder, or an empty mount point.
    fs::rename(&folder, &away).unwrap();
    service
        .failure(&confirm("13"), "cannot check the storage")
        .await;
    fs::create_dir(&folder).unwrap();
    service
        .failure(&confirm("13"), "cannot check the storage")
        .await;
    assert_eq!(marked(&db).await, 0);
    fs::remove_dir(&folder).unwrap();
    fs::rename(&away, &folder).unwrap();

    let done: Value = serde_json::from_str(&service.cli(&confirm("13")).await).unwrap();
    assert_eq!(done["marked"], 13, "{done}");
    assert_eq!(marked(&db).await, 13);
    let entry: (Option<uuid::Uuid>, String) = sqlx::query_as(
        "SELECT account_id,summary FROM audit_log WHERE action='library.missing_confirmed'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(entry, (None, "films · command line".to_owned()));

    let status = service.cli(&["library", "scan-status"]).await;
    let status: Value = serde_json::from_str(&status).unwrap();
    assert_eq!(status[0]["library"], "films", "{status}");
    service
        .cli(&["library", "scan", "films", "--queue", "--reprobe"])
        .await;
    let stopped = service.cli(&["library", "scan-stop", "films"]).await;
    let stopped: Value = serde_json::from_str(&stopped).unwrap();
    assert_eq!(stopped["cancelled"], 1, "{stopped}");
    let queues: Value = serde_json::from_str(&service.cli(&["queues", "list"]).await).unwrap();
    assert!(
        queues
            .as_array()
            .unwrap()
            .iter()
            .any(|queue| queue["name"] == "library"),
        "{queues}"
    );
}
