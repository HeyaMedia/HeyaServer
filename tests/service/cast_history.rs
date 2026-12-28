use reqwest::Method;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::support::{Api, Postgres, Service};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn cast_history_tracks_home_sightings_without_sharing_addresses() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_TEST_CAST_STANDIN", "1");
    service.cli(&["migrate"]).await;
    let listener = service.create_account("listener", false).await;
    let visitor = service.create_account("visitor", false).await;
    let server = service.start("serve").await;
    let own = Api::login(&service, &server, &listener).await;
    let other = Api::login(&service, &server, &visitor).await;
    let cast = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let air = TcpListener::bind("127.0.0.1:0").await.unwrap();

    let report = json!({
        "server": server.url(""),
        "devices": [
            {"key":"den-cast","kind":"cast","name":"Den","model":"Test",
                "video":true,"address":"127.0.0.1","port":cast.local_addr().unwrap().port()},
            {"key":"den-air","kind":"airplay","name":"Den","model":"Test",
                "video":true,"address":"127.0.0.1","port":air.local_addr().unwrap().port()}
        ]
    });
    let nearby = "/v1/players/nearby";
    own.request(Method::PUT, nearby, Some(&report), 204).await;
    let plain = own.get("/v1/players").await;
    assert!(plain.get("cast_history").is_none());
    let devices = plain["players"].as_array().unwrap();
    let mode = |which: &str| {
        devices
            .iter()
            .find(|row| row["cast_protocol"] == which)
            .unwrap()
    };
    assert_eq!(mode("chromecast")["cast_alternate"], mode("airplay")["id"]);
    assert_eq!(mode("airplay")["cast_alternate"], mode("chromecast")["id"]);

    let history = "/v1/players?cast_history=true";
    assert_eq!(other.get(history).await["cast_history"], json!([]));
    let found = own.get(history).await["cast_history"].clone();
    assert_eq!(found.as_array().unwrap().len(), 1);
    for went in found.as_array().unwrap() {
        let row = went.as_object().unwrap();
        assert_eq!(row.len(), 2);
        assert_eq!(row["name"], "Den");
        assert!(row["seen_at"].is_string());
    }

    sqlx::query(
        "DELETE FROM cast_device_seen WHERE device_id=(SELECT id FROM cast_devices WHERE device_key='dencast')",
    )
    .execute(&db)
    .await
    .unwrap();
    let air_only = json!({
        "server": server.url(""), "check_known": true, "devices": [report["devices"][1].clone()]
    });
    own.request(Method::PUT, nearby, Some(&air_only), 204).await;
    assert!(
        own.get("/v1/players").await["players"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["cast_protocol"] == "chromecast" && row["cast_alternate"].is_string())
    );
    own.request(Method::PUT, nearby, Some(&report), 204).await;

    // Only the known port which answers remains available without an announcement.
    drop(air);
    let known = json!({"server":server.url(""),"devices":[],"check_known":true});
    own.request(Method::PUT, nearby, Some(&known), 204).await;
    let listed = own.get("/v1/players").await;
    let cast: Vec<&Value> = listed["players"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["kind"] == "cast")
        .collect();
    assert_eq!(cast.len(), 1);
    assert_eq!(cast[0]["cast_protocol"], "chromecast");

    let changed = sqlx::query(
        "UPDATE cast_devices SET name='Chromecast 127.0.0.1' WHERE device_key='dencast'",
    )
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(changed.rows_affected(), 1);
    let named = own.get(history).await["cast_history"].clone();
    assert!(
        named
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "Chromecast")
    );
    assert!(!named.to_string().contains("127.0.0.1"));

    sqlx::query("UPDATE cast_devices SET everyone=false")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(own.get(history).await["cast_history"], json!([]));
    server.stop().await;
}
