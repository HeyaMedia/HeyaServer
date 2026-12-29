use serde_json::Value;
use sqlx::PgPool;

use super::support::{Postgres, Service, eventually, framework};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn scheduler_roles() {
    let postgres = Postgres::start().await;
    let (url, db) = postgres.empty_database("backend").await;
    let mut service = Service::new(url);
    framework(&service, &db).await;

    for args in [
        &["cron", "set", "cleanup", "0 0 0 * * *"][..],
        &["cron", "set", "cleanup", "77 * * * *"],
        &["cron", "run", "missing"],
    ] {
        service.cli_result(args, false).await;
    }
    assert_eq!(cleanup(&service).await["expression"], "17 * * * *");

    // Independent cron processes must dispatch one job across all missed slots.
    overdue(&db).await;
    let once = || service.cli(&["cron", "once"]);
    tokio::join!(once(), once(), once(), once());
    assert_eq!(history(&service).await.len(), 1);
    assert!(next_run_in_future(&service).await);
    service.cli_result(&["cron", "run", "cleanup"], false).await;
    overdue(&db).await;
    service.cli(&["cron", "once"]).await;
    assert_eq!(history(&service).await.len(), 1);
    // The slot stays due until the running delivery clears.
    assert!(!next_run_in_future(&service).await);

    // A missing River job must not prevent the next delivery. Let another
    // schedule fall due at the same time, as it can at minute 23.
    let lost = history(&service).await[0]["job_id"].as_i64().unwrap();
    let deleted = sqlx::query("DELETE FROM river_job WHERE kind='maintenance' AND id=$1")
        .bind(lost)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(deleted.rows_affected(), 1);
    sqlx::query(
        "UPDATE config SET updated_at=now()-interval '70 minutes'
         WHERE account_id IS NULL AND key IN ('edges_schedule','edges_enabled')",
    )
    .execute(&db)
    .await
    .unwrap();
    overdue(&db).await;
    let cron = service.start("cron").await;
    eventually("cron recovery", async || {
        (history(&service).await.len() == 2).then_some(())
    })
    .await;
    cron.stop().await;
    let runs = history(&service).await;
    assert_eq!(runs[0]["state"], "available");
    assert_eq!(runs[1]["state"], "interrupted");
    assert_eq!(runs[1]["job_id"], lost);
    assert_ne!(runs[0]["job_id"], lost);
    let expired = sqlx::query(
        "UPDATE task_runs SET queued_at=now()-interval '31 days', started_at=now()-interval '31 days',
            finished_at=now()-interval '31 days'
         WHERE record_type='task' AND task='cleanup' AND job_key=$1 AND outcome='interrupted'",
    )
    .bind(lost)
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(expired.rows_affected(), 1);

    sqlx::query(
        "INSERT INTO task_runs(record_type,finished_at) VALUES ('backup',now()-interval '31 days')",
    )
    .execute(&db)
    .await
    .unwrap();
    let worker = service.start("worker").await;
    let completed = completed_cleanup(&service, 1).await;
    assert_eq!(completed["affected"], 1);
    let receipts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task_runs WHERE record_type='backup'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(receipts, 1);
    service.cli(&["cron", "pause", "cleanup"]).await;
    service.cli(&["cron", "once"]).await;
    assert_eq!(history(&service).await.len(), 1);
    service.cli(&["cron", "run", "cleanup"]).await;
    assert!(completed_cleanup(&service, 2).await["next_run"].is_null());
    worker.stop().await;
    service.cli(&["cron", "resume", "cleanup"]).await;
    assert!(!cleanup(&service).await["next_run"].is_null());
    service.cli(&["cron", "set", "cleanup", "0 0 * * *"]).await;
    assert!(
        cleanup(&service).await["next_run"]
            .as_str()
            .unwrap()
            .ends_with("T00:00:00Z")
    );

    service.setting("HEYA_CRON", "true");
    overdue(&db).await;
    let worker = service.start("worker").await;
    completed_cleanup(&service, 3).await;
    worker.stop().await;

    service.setting("HEYA_WORKER", "true");
    overdue(&db).await;
    let server = service.start("serve").await;
    completed_cleanup(&service, 4).await;
    assert_eq!(
        service.json(&["stats", "--json"]).await["schedules"],
        service.json(&["cron", "list"]).await
    );
    service.cli(&["queue-ping"]).await;
    eventually("both queue probes complete", async || {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM river_job WHERE kind='probe' AND state='completed'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        (count == 2).then_some(())
    })
    .await;
    service.get(&server.url("/health/ready"), 200).await;
    server.stop().await;
}

async fn cleanup(service: &Service) -> Value {
    let schedules = service.json(&["cron", "list"]).await;
    let mut rows = schedules.as_array().unwrap().iter();
    rows.find(|row| row["name"] == "cleanup").unwrap().clone()
}

async fn history(service: &Service) -> Vec<Value> {
    let mut runs: Vec<Value> =
        serde_json::from_str(&service.cli(&["cron", "history"]).await).unwrap();
    runs.retain(|run| run["name"] == "cleanup");
    runs
}

async fn overdue(db: &PgPool) {
    sqlx::query("UPDATE config SET updated_at=now()-interval '10 days' WHERE account_id IS NULL AND key IN ('cleanup_schedule','cleanup_enabled')")
        .execute(db).await.unwrap();
    sqlx::query("UPDATE task_runs SET queued_at=least(queued_at,now()-interval '10 days') WHERE record_type='task' AND task='cleanup' AND library_id IS NULL AND NOT manual")
        .execute(db).await.unwrap();
}

async fn next_run_in_future(service: &Service) -> bool {
    let next = cleanup(service).await["next_run"].take();
    chrono::DateTime::parse_from_rfc3339(next.as_str().unwrap()).unwrap() > chrono::Utc::now()
}

async fn completed_cleanup(service: &Service, run_count: usize) -> Value {
    eventually("cleanup completion", async || {
        let task = cleanup(service).await;
        (task["state"] == "completed" && history(service).await.len() == run_count).then_some(task)
    })
    .await
}
