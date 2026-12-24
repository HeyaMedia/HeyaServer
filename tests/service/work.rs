//! The background work answer, and pausing several queues together.

use reqwest::Method;
use serde_json::{Value, json};

use super::support::{Api, Postgres, Service, eventually};

const QUEUES: &str = "/v1/admin/queues";

fn queue<'a>(work: &'a Value, name: &str) -> &'a Value {
    work["queues"]
        .as_array()
        .expect("queues")
        .iter()
        .find(|row| row["queue"] == name)
        .expect("queue")
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn several_queues_pause_and_resume_together() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    // A worker registers the queues.
    let worker = service.start("worker").await;
    eventually("queues registered", async || {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM river_queue WHERE name IN ('artwork','sonic','markers')",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        (count == 3).then_some(())
    })
    .await;
    worker.stop().await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner).await;
    let viewer = Api::login(&service, &server, &viewer).await;
    viewer
        .request(Method::GET, "/v1/admin/work", None, 403)
        .await;

    let one = format!("{QUEUES}/sonic");
    let body = json!({"paused":true});
    owner.request(Method::PUT, &one, Some(&body), 204).await;

    // All or none.
    let unknown = json!({"queues":["artwork","all"],"paused":true});
    owner
        .request(Method::PUT, QUEUES, Some(&unknown), 404)
        .await;
    let work = owner.get("/v1/admin/work").await;
    assert_eq!(queue(&work, "artwork")["paused"], false);

    let all = json!({"queues":["artwork","sonic","markers"],"paused":true,"all":true});
    let changed = owner.request(Method::PUT, QUEUES, Some(&all), 200).await;
    assert_eq!(changed["queues"], json!(["artwork", "markers"]));
    let work = owner.get("/v1/admin/work").await;
    for (name, with_all) in [("artwork", true), ("markers", true), ("sonic", false)] {
        let row = queue(&work, name);
        assert_eq!(row["paused"], true, "{name}");
        assert_eq!(row["paused_by"], "owner", "{name}");
        assert_eq!(row["paused_with_all"], with_all, "{name}");
        assert!(row["paused_since"].is_string(), "{name}");
    }

    let resume = json!({"queues":["artwork","markers"],"paused":false});
    let refused = owner.request(Method::PUT, QUEUES, Some(&resume), 400).await;
    assert_eq!(refused["code"], "confirmation_required");
    let resume = json!({"queues":["artwork","markers"],"paused":false,"confirm_resume":true});
    owner.request(Method::PUT, QUEUES, Some(&resume), 200).await;
    let work = owner.get("/v1/admin/work").await;
    assert_eq!(queue(&work, "artwork")["paused"], false);
    assert_eq!(queue(&work, "artwork")["paused_by"], Value::Null);
    assert_eq!(queue(&work, "sonic")["paused"], true);
    server.stop().await;
}
