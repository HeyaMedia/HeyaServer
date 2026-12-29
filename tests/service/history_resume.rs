//! A history import goes on after its server is killed, and only one server
//! runs it.
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    routing::get,
};
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::watch;

use super::support::{Api, Postgres, Service, eventually, eventually_within};

const LISTENBRAINZ: &str = "/v1/account/scrobbling/listenbrainz";
const IMPORT: &str = "/v1/account/scrobbling/listenbrainz/import";
const NEWEST: i64 = 1_600_000_000;
/// Pages that reach below this wait while the gate is shut.
const GATE: i64 = NEWEST - 4_000;

#[derive(Clone)]
struct StandIn {
    open: watch::Receiver<bool>,
    waited: Arc<AtomicUsize>,
    /// Pages answered, and which of those requests find the service away.
    asked: Arc<AtomicUsize>,
    away: Arc<Mutex<Vec<usize>>>,
}

/// Fifteen listens, ten minutes apart, and one reported twice.
fn all() -> Vec<(i64, String)> {
    let mut all: Vec<(i64, String)> = (0..15)
        .map(|i| (NEWEST - i * 600, format!("Song {i}")))
        .collect();
    all.insert(6, (NEWEST - 5 * 600 - 5, "Song 5".into()));
    all
}

async fn listens(
    State(mut stand_in): State<StandIn>,
    Query(query): Query<HashMap<String, i64>>,
) -> Result<Json<Value>, StatusCode> {
    let asked = stand_in.asked.fetch_add(1, Ordering::SeqCst);
    if stand_in.away.lock().unwrap().contains(&asked) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let before = query["max_ts"];
    if before <= GATE && !*stand_in.open.borrow() {
        stand_in.waited.fetch_add(1, Ordering::SeqCst);
        let _ = stand_in.open.wait_for(|open| *open).await;
    }
    let listens: Vec<Value> = all()
        .into_iter()
        .filter(|(at, _)| *at < before)
        .take(3)
        .map(|(at, title)| {
            json!({"listened_at": at,
                "track_metadata": {"artist_name": "Other", "track_name": title}})
        })
        .collect();
    Ok(Json(json!({"payload": {"listens": listens}})))
}

async fn kept(db: &PgPool, account: &str) -> Vec<(String, i64)> {
    sqlx::query_as(
        "SELECT o.title,extract(epoch FROM o.started_at)::bigint FROM outside_listens o
         JOIN accounts a ON a.id=o.account_id WHERE a.username=$1 ORDER BY 2,1",
    )
    .bind(account)
    .fetch_all(db)
    .await
    .unwrap()
}

async fn finished(api: &Api<'_>, state: &str) -> Value {
    eventually_within(
        Duration::from_secs(60),
        Duration::from_millis(250),
        "the import ended",
        async || {
            let import = api.get(IMPORT).await["import"].take();
            (import["state"] == state).then_some(import)
        },
    )
    .await
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn history_import_goes_on_after_a_kill() {
    let (gate, open) = watch::channel(true);
    let stand_in = StandIn {
        open,
        waited: Default::default(),
        asked: Default::default(),
        away: Default::default(),
    };
    let waited = stand_in.waited.clone();
    let (asked, away) = (stand_in.asked.clone(), stand_in.away.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new()
        .route(
            "/1/validate-token",
            get(|| async { Json(json!({"code": 200, "valid": true, "user_name": "listens"})) }),
        )
        .route(
            "/1/user/{name}/listen-count",
            get(|| async { Json(json!({"payload": {"count": 16}})) }),
        )
        .route("/1/user/{name}/listens", get(listens))
        .with_state(stand_in);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_LISTENBRAINZ_URL", format!("http://{address}"));
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let calm = service.create_account("calm", false).await;
    let broken = service.create_account("broken", false).await;
    let owner = service.create_account("owner", true).await;
    let first = service.start("serve").await;
    let token = json!({"token": "good"});

    // An undisturbed run, to compare with.
    let api = Api::login(&service, &first, &calm).await;
    api.request(Method::PUT, LISTENBRAINZ, Some(&token), 200)
        .await;
    api.request(Method::POST, IMPORT, None, 202).await;
    let undisturbed = finished(&api, "done").await;
    assert_eq!(undisturbed["read"], 16, "{undisturbed}");
    assert_eq!(undisturbed["repeated"], 1, "{undisturbed}");

    gate.send(false).unwrap();
    let api = Api::login(&service, &first, &broken).await;
    api.request(Method::PUT, LISTENBRAINZ, Some(&token), 200)
        .await;
    api.request(Method::POST, IMPORT, None, 202).await;
    eventually("the import stands at the gate", async || {
        (waited.load(Ordering::SeqCst) == 1).then_some(())
    })
    .await;
    let done_before = api.get(IMPORT).await["import"]["read"].as_u64().unwrap();
    assert!(done_before > 0);
    let admin = Api::login(&service, &first, &owner).await;
    let running = admin.get("/v1/admin/overview").await["imports"].take();
    assert_eq!(running[0]["username"], "broken", "{running}");
    assert_eq!(running[0]["source"], "listenbrainz", "{running}");
    assert_eq!(running[0]["read"], done_before, "{running}");
    assert_eq!(running.as_array().unwrap().len(), 1, "{running}");
    drop(admin);
    // A second server leaves the run to the first.
    let second = service.start("serve").await;
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert_eq!(waited.load(Ordering::SeqCst), 1);
    // Kill the first one in the middle of storing a page.
    let mut blocked = db.begin().await.unwrap();
    sqlx::query("LOCK TABLE outside_listens IN EXCLUSIVE MODE")
        .execute(&mut *blocked)
        .await
        .unwrap();
    gate.send(true).unwrap();
    eventually("a page waits for the table", async || {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks
             WHERE NOT granted AND relation='outside_listens'::regclass
               AND database=(SELECT oid FROM pg_database WHERE datname=current_database())",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        (waiting > 0).then_some(())
    })
    .await;
    drop(api);
    first.crash();
    blocked.rollback().await.unwrap();

    let api = Api::login(&service, &second, &broken).await;
    let resumed = finished(&api, "done").await;
    assert_eq!(resumed, undisturbed);
    assert_eq!(kept(&db, "broken").await, kept(&db, "calm").await);

    // One that brought its server down five times without progress is given up.
    let row = "UPDATE account_imports SET state='running',starts=5 WHERE source='listenbrainz'
        AND account_id=(SELECT id FROM accounts WHERE username='broken')";
    sqlx::query(row).execute(&db).await.unwrap();
    let given_up = finished(&api, "failed").await;
    assert_eq!(given_up["error"], "interrupted", "{given_up}");

    // A place that this version cannot read ends the run, and no other way.
    let row = "UPDATE account_imports SET state='running',starts=0,place='{\"x\":1}'
        WHERE source='listenbrainz'
        AND account_id=(SELECT id FROM accounts WHERE username='broken')";
    sqlx::query(row).execute(&db).await.unwrap();
    let unreadable = finished(&api, "failed").await;
    assert_eq!(unreadable["error"], "interrupted", "{unreadable}");

    // Unlinked while it runs: it ends with that reason.
    gate.send(false).unwrap();
    api.request(Method::POST, IMPORT, None, 202).await;
    eventually("the import stands at the gate again", async || {
        (waited.load(Ordering::SeqCst) == 2).then_some(())
    })
    .await;
    api.request(Method::DELETE, LISTENBRAINZ, None, 204).await;
    gate.send(true).unwrap();
    let unlinked = finished(&api, "failed").await;
    assert_eq!(unlinked["error"], "not_connected", "{unlinked}");

    api.request(Method::PUT, LISTENBRAINZ, Some(&token), 200)
        .await;
    let forget = async || {
        sqlx::query(
            "DELETE FROM outside_listens WHERE account_id=
                 (SELECT id FROM accounts WHERE username='broken')",
        )
        .execute(&db)
        .await
        .unwrap();
    };

    // The service is away for two pages: it is asked again, and nothing is lost.
    forget().await;
    let next = asked.load(Ordering::SeqCst);
    *away.lock().unwrap() = vec![next + 1, next + 4];
    api.request(Method::POST, IMPORT, None, 202).await;
    assert_eq!(finished(&api, "done").await, undisturbed);
    assert_eq!(kept(&db, "broken").await, kept(&db, "calm").await);
    assert!(asked.load(Ordering::SeqCst) >= next + 6);

    // The database is away for a moment: the server lives on and goes on.
    forget().await;
    gate.send(false).unwrap();
    api.request(Method::POST, IMPORT, None, 202).await;
    eventually("the import stands at the gate a third time", async || {
        (waited.load(Ordering::SeqCst) == 3).then_some(())
    })
    .await;
    let rename = async |from: &str, to: &str| {
        let sql = format!("ALTER TABLE {from} RENAME TO {to}");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&db)
            .await
            .unwrap();
    };
    rename("account_imports", "away").await;
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
         WHERE datname=current_database() AND pid<>pg_backend_pid()
           AND (query LIKE '%account_imports%' OR query LIKE '%heya.import.%')",
    )
    .execute(&db)
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_secs(7)).await;
    rename("away", "account_imports").await;

    // An ordered stop is quick, does not count, and the next server goes on.
    drop(api);
    let began = std::time::Instant::now();
    second.stop().await;
    let took = began.elapsed();
    assert!(took < Duration::from_secs(2), "{took:?}");
    let starts: i32 = sqlx::query_scalar(
        "SELECT starts FROM account_imports i JOIN accounts a ON a.id=i.account_id
         WHERE a.username='broken' AND i.state='running'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(starts <= 1, "{starts}");
    gate.send(true).unwrap();
    let third = service.start("serve").await;
    let api = Api::login(&service, &third, &broken).await;
    assert_eq!(finished(&api, "done").await, undisturbed);
    assert_eq!(kept(&db, "broken").await, kept(&db, "calm").await);
}
