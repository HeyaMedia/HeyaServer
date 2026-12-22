use chrono::{DateTime, TimeDelta, Timelike, Utc};
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::support::{Api, Postgres, Service};

const ROUTE: &str = "/v1/admin/work-hours";
const ALL: [&str; 4] = ["sonic", "markers", "audio_preparation", "video_preparation"];

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn work_hours() {
    let postgres = Postgres::start().await;
    let (url, db) = postgres.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_CRON", "false");
    service.cli(&["migrate"]).await;
    let credentials = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &credentials).await;

    // The scheduler time is injected. Windows for the API, which reads the real
    // time, lie two hours to either side of it.
    let now = Utc::now();
    let minute = now.hour() * 60 + now.minute();
    let from_now = |offset: u32| (minute + 1440 + offset - 120) % 1440;
    let open = settings(true, from_now(0), from_now(240), &ALL);
    let closed = settings(true, from_now(240), from_now(360), &ALL);

    let initial = api.get(ROUTE).await;
    assert_eq!(
        initial,
        json!({"enabled":false,"start":60,"end":420,"queues":ALL,"open":true,"held":[],
            "next_change":null})
    );
    for queue in ALL {
        register(&db, queue).await;
    }
    for bad in [
        settings(true, 60, 60, &ALL),
        settings(true, 1440, 60, &ALL),
        settings(true, 60, 1440, &ALL),
        settings(true, 60, 120, &[]),
        settings(true, 60, 120, &["default"]),
        json!({"enabled":true,"start":-1,"end":60,"queues":ALL}),
    ] {
        api.request(Method::PUT, ROUTE, Some(&bad), 400).await;
    }
    assert_eq!(api.get(ROUTE).await, initial);

    pause(&api, "markers", true).await;
    let report = put(&api, &open).await;
    assert_eq!(report["open"], true);
    assert_eq!(report["held"], json!([]));
    assert_eq!(paused(&db).await, ["markers"]);

    // Closing pauses only the running queues.
    let close: DateTime<Utc> = report["next_change"].as_str().unwrap().parse().unwrap();
    let minute_after = |hours| close + TimeDelta::hours(hours) + TimeDelta::minutes(1);
    tick(&service, minute_after(0)).await;
    assert_eq!(
        held(&api).await,
        ["sonic", "audio_preparation", "video_preparation"]
    );
    assert_eq!(paused(&db).await.len(), 4);

    // A repeated tick writes nothing.
    let before = snapshot(&db).await;
    tick(&service, minute_after(1)).await;
    assert_eq!(snapshot(&db).await, before);

    // A manual resume survives the rest of the closed period.
    pause(&api, "sonic", false).await;
    assert_eq!(held(&api).await, ["audio_preparation", "video_preparation"]);
    tick(&service, minute_after(2)).await;
    assert!(!paused(&db).await.contains(&"sonic".to_owned()));

    // The window is four hours long. Opening resumes only what it paused.
    tick(&service, minute_after(20)).await;
    assert_eq!(held(&api).await, Vec::<String>::new());
    assert_eq!(paused(&db).await, ["markers"]);

    // The next closing takes the resumed queue again.
    tick(&service, minute_after(24)).await;
    assert_eq!(
        held(&api).await,
        ["sonic", "audio_preparation", "video_preparation"]
    );

    // So does a closing after an opening that no process saw.
    pause(&api, "video_preparation", false).await;
    tick(&service, minute_after(48)).await;
    assert_eq!(paused(&db).await.len(), 4);
    assert_eq!(held(&api).await.len(), 3);

    // Disabling releases the held queues and leaves the manual pause.
    let report = put(&api, &settings(false, 60, 420, &ALL)).await;
    assert_eq!(report["held"], json!([]));
    assert_eq!(report["next_change"], Value::Null);
    assert_eq!(paused(&db).await, ["markers"]);

    // A change applies before the answer.
    let report = put(&api, &closed).await;
    assert_eq!(report["open"], false);
    assert_eq!(
        report["held"],
        json!(["sonic", "audio_preparation", "video_preparation"])
    );

    // Changed settings leave a manual resume alone and release uncovered queues.
    pause(&api, "sonic", false).await;
    let narrow = ["sonic", "audio_preparation"];
    let report = put(&api, &settings(true, from_now(240), from_now(420), &narrow)).await;
    assert_eq!(report["queues"], json!(narrow));
    assert_eq!(report["held"], json!(["audio_preparation"]));
    assert_eq!(paused(&db).await, ["audio_preparation", "markers"]);

    // A queue that a worker registers later is held from then on.
    sqlx::query("DELETE FROM river_queue WHERE name='video_preparation'")
        .execute(&db)
        .await
        .unwrap();
    let report = put(&api, &closed).await;
    assert_eq!(report["held"], json!(["audio_preparation"]));
    register(&db, "video_preparation").await;
    service.cli(&["cron", "once"]).await;
    assert_eq!(
        paused(&db).await,
        ["audio_preparation", "markers", "video_preparation"]
    );
    assert_eq!(held(&api).await, ["audio_preparation", "video_preparation"]);

    let report = put(&api, &open).await;
    assert_eq!(report["held"], json!([]));
    assert_eq!(paused(&db).await, ["markers"]);
    let audited: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='work_hours.configured'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(audited, 6);
    server.stop().await;
}

fn settings(enabled: bool, start: u32, end: u32, queues: &[&str]) -> Value {
    json!({"enabled":enabled,"start":start,"end":end,"queues":queues})
}

async fn put(api: &Api<'_>, body: &Value) -> Value {
    api.request(Method::PUT, ROUTE, Some(body), 200).await
}

async fn pause(api: &Api<'_>, queue: &str, paused: bool) {
    let path = format!("/v1/admin/queues/{queue}");
    api.request(Method::PUT, &path, Some(&json!({"paused":paused})), 204)
        .await;
}

async fn held(api: &Api<'_>) -> Vec<String> {
    serde_json::from_value(api.get(ROUTE).await["held"].take()).unwrap()
}

async fn tick(service: &Service, at: DateTime<Utc>) {
    service
        .cli(&["cron", "once", "--at", &at.to_rfc3339()])
        .await;
}

async fn register(db: &PgPool, queue: &str) {
    sqlx::query("INSERT INTO river_queue(name,updated_at) VALUES($1,now())")
        .bind(queue)
        .execute(db)
        .await
        .unwrap();
}

async fn paused(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT name FROM river_queue WHERE paused_at IS NOT NULL ORDER BY name")
        .fetch_all(db)
        .await
        .unwrap()
}

/// Every row that work hours can write, with its change time.
async fn snapshot(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT concat_ws(' ',key,value,updated_at) FROM config WHERE key LIKE 'work_hours_%'
         UNION ALL SELECT concat_ws(' ',name,paused_at,updated_at) FROM river_queue
         ORDER BY 1",
    )
    .fetch_all(db)
    .await
    .unwrap()
}
