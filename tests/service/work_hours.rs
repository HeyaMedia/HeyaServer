//! Work windows: the routes, and the release of held jobs.
use chrono::{Timelike, Utc};
use reqwest::Method;
use serde_json::{Value, json};

use super::support::{Api, Postgres, Service};

const ROUTE: &str = "/v1/admin/work-windows";

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn work_windows() {
    let postgres = Postgres::start().await;
    let (url, db) = postgres.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_CRON", "false");
    // The windows use local time.
    service.setting("TZ", "UTC");
    service.cli(&["migrate"]).await;
    let credentials = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &credentials).await;

    let initial = api.get(ROUTE).await;
    assert_eq!(initial["kinds"].as_array().unwrap().len(), 7);
    let artwork = kind(&initial, "artwork");
    assert_eq!(artwork["window"], Value::Null);
    assert_eq!(artwork["open"], true);

    let route = format!("{ROUTE}/artwork");
    for bad in [
        json!({"start":"01:00","end":"01:00"}),
        json!({"start":"24:00","end":"01:00"}),
        json!({"start":"1:00","end":"02:00"}),
    ] {
        api.request(Method::PUT, &route, Some(&bad), 400).await;
    }
    let other = format!("{ROUTE}/default");
    let window = json!({"start":"01:00","end":"02:00"});
    api.request(Method::PUT, &other, Some(&window), 404).await;

    // A closed window, two hours ahead of now.
    let minute = Utc::now().hour() * 60 + Utc::now().minute();
    let clock = |offset: u32| {
        let at = (minute + offset) % 1440;
        format!("{:02}:{:02}", at / 60, at % 60)
    };
    let closed = json!({"start":clock(120),"end":clock(240)});
    let report = api.request(Method::PUT, &route, Some(&closed), 200).await;
    let artwork = kind(&report, "artwork");
    assert_eq!(artwork["window"], closed);
    assert_eq!(artwork["open"], false);

    // A held job waits until a tick inside the window.
    let job: i64 = sqlx::query_scalar(
        "INSERT INTO river_job(state,queue,kind,args,max_attempts,scheduled_at,metadata)
         VALUES('scheduled','artwork','artwork_warm','{}',3,now()+interval '1 day','{\"window\":true}')
         RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let state = async || -> String {
        sqlx::query_scalar("SELECT state::text FROM river_job WHERE id=$1")
            .bind(job)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    service.cli(&["cron", "once"]).await;
    assert_eq!(state().await, "scheduled");
    let inside = Utc::now() + chrono::TimeDelta::minutes(180);
    service
        .cli(&["cron", "once", "--at", &inside.to_rfc3339()])
        .await;
    assert_eq!(state().await, "available");

    let report = api.request(Method::DELETE, &route, None, 200).await;
    assert_eq!(kind(&report, "artwork")["window"], Value::Null);
    server.stop().await;
}

fn kind<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["kinds"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["kind"] == name)
        .unwrap()
}
