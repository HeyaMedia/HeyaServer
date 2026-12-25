//! What an administrator does at the machine, without a server or a sign-in.
use std::fs;

use serde_json::Value;
use sqlx::PgPool;

use super::support::{Postgres, Service};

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
    for name in [
        "Alpha (2001).mkv",
        "Beta (2002).mkv",
        "Gamma (2003).mkv",
        "Delta (2004).mkv",
    ] {
        fs::write(folder.join(name), name).unwrap();
    }
    let path = folder.to_str().unwrap();
    service
        .cli(&["library", "add", "films", "movies", path])
        .await;
    let scan = ["library", "scan", "films", "--probe-limit", "0"];
    service.cli(&scan).await;
    fs::remove_file(folder.join("Alpha (2001).mkv")).unwrap();
    fs::remove_file(folder.join("Beta (2002).mkv")).unwrap();
    let list = ["library", "missing", "list", "films"];
    let mut held = Value::Null;
    for _ in 0..4 {
        service.cli(&scan).await;
        held = serde_json::from_str(&service.cli(&list).await).unwrap();
        if held["total"] == 2 {
            break;
        }
    }
    assert_eq!(held["total"], 2, "{held}");

    let as_of = held["as_of"].as_str().unwrap().to_owned();
    let confirm = |count: &'static str| {
        [
            "library", "missing", "confirm", "films", count, "--as-of", &as_of,
        ]
    };
    service
        .failure(&confirm("3"), "the list is not as given")
        .await;
    assert_eq!(marked(&db).await, 0);

    // A file that is held after the list was made is not confirmed with it.
    fs::remove_file(folder.join("Gamma (2003).mkv")).unwrap();
    let mut now = Value::Null;
    for _ in 0..4 {
        service.cli(&scan).await;
        now = serde_json::from_str(&service.cli(&list).await).unwrap();
        if now["total"] == 3 {
            break;
        }
    }
    assert_eq!(now["total"], 3, "{now}");
    // The new count does not fit the old time.
    service
        .failure(&confirm("3"), "the list is not as given")
        .await;

    // A disk that is gone leaves no folder, or an empty mount point.
    fs::rename(&folder, &away).unwrap();
    service
        .failure(&confirm("2"), "cannot check the storage")
        .await;
    fs::create_dir(&folder).unwrap();
    service
        .failure(&confirm("2"), "cannot check the storage")
        .await;
    assert_eq!(marked(&db).await, 0);
    fs::remove_dir(&folder).unwrap();
    fs::rename(&away, &folder).unwrap();

    let done: Value = serde_json::from_str(&service.cli(&confirm("2")).await).unwrap();
    assert_eq!(done["marked"], 2, "{done}");
    assert_eq!(marked(&db).await, 2);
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

/// A scan only holds the files that it did not find. Mark them missing, as an
/// administrator does.
pub(super) async fn confirm_missing(service: &Service, library: &str, count: u64) {
    let held = service.json(&["library", "missing", "list", library]).await;
    assert_eq!(held["total"], count, "{held}");
    let count = count.to_string();
    let as_of = held["as_of"].as_str().unwrap();
    service
        .cli(&[
            "library", "missing", "confirm", library, &count, "--as-of", as_of,
        ])
        .await;
}
