use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Postgres, Service, eventually_within};

const WAIT_FOR_SCALE: Duration = Duration::from_secs(300);
const POLL: Duration = Duration::from_millis(250);

#[tokio::test]
#[ignore = "opt-in inventory measurement, requires Docker and disposable PostgreSQL"]
async fn inventory_and_processing_scale() {
    let count = std::env::var("HEYA_INVENTORY_FILES").map_or(8000, |value| {
        value
            .parse::<u64>()
            .expect("HEYA_INVENTORY_FILES must be a whole number")
    });
    assert!(
        (3..=400_000).contains(&count),
        "choose between 3 and 400000 files"
    );
    let pg = Postgres::with_storage("2500m").await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    for start in (0..count).step_by(100) {
        let folder = root.join(format!("Directory {:05}", start / 100));
        fs::create_dir(&folder).unwrap();
        for number in start..(start + 100).min(count) {
            fs::File::create(folder.join(format!("Film {number:07} (2024).mkv"))).unwrap();
        }
    }
    let library = service
        .json(&["library", "add", "scale", "movies", root.to_str().unwrap()])
        .await;
    let library = Uuid::parse_str(library.as_str().unwrap()).unwrap();
    sqlx::query("INSERT INTO river_queue(name,paused_at) VALUES('library_processing',now())")
        .execute(&db)
        .await
        .unwrap();
    let worker = service.start("worker").await;
    inventory(&service, &db, "Initial", count, &[("added", count)]).await;
    inventory(&service, &db, "Unchanged", count, &[("unchanged", count)]).await;
    let first = root.join("Directory 00000");
    fs::write(first.join("Film 0000000 (2024).mkv"), "edited").unwrap();
    fs::rename(
        first.join("Film 0000001 (2024).mkv"),
        first.join("Moved (2024).mkv"),
    )
    .unwrap();
    fs::File::create(first.join("Added (2024).mkv")).unwrap();
    fs::remove_file(first.join("Film 0000002 (2024).mkv")).unwrap();
    inventory(
        &service,
        &db,
        "Incremental",
        count,
        &[("added", 1), ("moved", 1), ("updated", 1), ("held", 1)],
    )
    .await;
    worker.stop().await;
    if count <= 20_000 {
        drain(&service, &db, library, root, count).await;
    }
}

async fn inventory(
    service: &Service,
    db: &PgPool,
    label: &str,
    count: u64,
    changes: &[(&str, u64)],
) {
    let started = Instant::now();
    let job = service.json(&["library", "scan", "scale", "--queue"]).await["job_id"]
        .as_i64()
        .unwrap();
    eventually_within(
        WAIT_FOR_SCALE,
        POLL,
        &format!("{label} inventory"),
        async || {
            let state: String = sqlx::query_scalar("SELECT state::text FROM river_job WHERE id=$1")
                .bind(job)
                .fetch_one(db)
                .await
                .unwrap();
            match state.as_str() {
                "completed" => Some(()),
                "retryable" | "discarded" | "cancelled" => {
                    let errors: String =
                        sqlx::query_scalar("SELECT errors::text FROM river_job WHERE id=$1")
                            .bind(job)
                            .fetch_one(db)
                            .await
                            .unwrap();
                    panic!("{label} inventory {state}: {errors}");
                }
                _ => None,
            }
        },
    )
    .await;
    let (library, summary, added, changed, missing): (Uuid, String, i64, i64, i64) =
        sqlx::query_as(
            "SELECT library_id,summary,added_count,changed_count,missing_count FROM task_runs
         WHERE record_type='task' AND job_key=$1 AND task='library_scan' AND outcome='completed'",
        )
        .bind(job)
        .fetch_one(db)
        .await
        .unwrap();
    let expected = |key| {
        changes
            .iter()
            .find(|(name, _)| *name == key)
            .map_or(0, |(_, value)| *value as i64)
    };
    // A file that is gone waits for an administrator and is not marked missing.
    let held = expected("held") as u64;
    let mut wanted = format!(
        "{count} files observed, {} awaiting processing",
        count + held
    );
    if held > 0 {
        wanted += &format!(", {held} files not found and not marked");
    }
    assert_eq!(summary, wanted);
    assert_eq!(added, expected("added"));
    assert_eq!(changed, expected("updated") + expected("moved"));
    assert_eq!(missing, 0);
    let (active, probed): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER(WHERE status='ok'),count(*) FILTER(WHERE probed_at IS NOT NULL)
         FROM library_files WHERE library_id=$1",
    )
    .bind(library)
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(active as u64, count + held);
    assert_eq!(probed, 0);
    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM river_job WHERE kind='library_process' AND state='available'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(queued, 1);
    println!(
        "{label} inventory completed in {} ms for {count} files with one processing job",
        started.elapsed().as_millis()
    );
}

async fn drain(service: &Service, db: &PgPool, library: Uuid, root: &Path, count: u64) {
    sqlx::query("UPDATE river_queue SET paused_at=NULL WHERE name='library_processing'")
        .execute(db)
        .await
        .unwrap();
    let start = Instant::now();
    let worker = service.start("worker").await;
    eventually_within(WAIT_FOR_SCALE, POLL, "library publishing", async || {
        let processed: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM river_job WHERE kind='library_process' AND args->>'id'=$1::uuid::text AND state='completed')
            AND NOT EXISTS(SELECT FROM river_job WHERE kind='library_process' AND args->>'id'=$1::uuid::text
                AND state IN ('available','scheduled','running','retryable','pending'))").bind(library).fetch_one(db).await.unwrap();
        processed.then_some(())
    }).await;
    worker.stop().await;
    let published: i64 =
        sqlx::query_scalar("SELECT count(*) FROM entities WHERE available AND library_id=$1")
            .bind(library)
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(u64::try_from(published).unwrap(), count);
    println!(
        "Processing and publishing {count} items took {:.2} s",
        start.elapsed().as_secs_f64()
    );
    let scan = || async {
        let output = service
            .cli_timeout(&["library", "scan", "scale"], true, Duration::from_secs(60))
            .await;
        serde_json::from_str::<Value>(&output).unwrap()
    };
    let unchanged = scan().await;
    assert_eq!(unchanged["unchanged"], count, "{unchanged}");
    assert_eq!(unchanged["probes"], 0, "{unchanged}");
    fs::File::create(root.join("New (2025).mkv")).unwrap();
    let added = scan().await;
    assert_eq!(added["unchanged"], count, "{added}");
    assert_eq!(added["added"], 1, "{added}");
    assert_eq!(added["processing_pending"], 0, "{added}");
    assert!(added["probes"].as_u64().unwrap() <= 1, "{added}");
    for (name, report) in [("Unchanged", unchanged), ("One addition", added)] {
        println!(
            "{name} took {} ms for inventory and {} ms to publish",
            report["inventory_ms"], report["processing_ms"]
        );
    }
}
