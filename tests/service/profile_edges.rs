use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{Api, Media, Postgres, Profile, Service, catalog, rows, text};
use crate::{
    listen::{episode, snapshot},
    support::eventually_within,
};

const SESSIONS: &str = "/v1/sessions";

fn current(sessions: &Value) -> Uuid {
    serde_json::from_value(
        rows(sessions)
            .iter()
            .find(|row| row["current"] == true)
            .unwrap()["id"]
            .clone(),
    )
    .unwrap()
}

fn named(credentials: &Value, name: &str) -> Value {
    let mut credentials = credentials.clone();
    credentials["client_name"] = json!(name);
    credentials
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn session_expiry_revocation_and_ticket_scope() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let sources = tempfile::tempdir().unwrap();
    let media = catalog(&db, sources.path()).await;
    let owner = service.account("alice-session", "spoken").await;
    let outsider = service.account("bob-session", "spoken").await;
    let server = service.start("serve").await;
    let guest = Api::public(&service, &server);
    guest.request(Method::GET, SESSIONS, None, 401).await;
    let alice = Api::login(&service, &server, &owner).await;
    let device = Api::login(&service, &server, &named(&owner, "Living room")).await;
    let phone = Api::login(&service, &server, &named(&owner, "Phone")).await;
    let expired = Api::login(&service, &server, &named(&owner, "Expired")).await;
    let bob = Api::login(&service, &server, &outsider).await;
    let expired_id = current(&expired.get(SESSIONS).await);
    sqlx::query("UPDATE account_sessions SET created_at=now()-interval '2 hours',expires_at=now()-interval '1 minute' WHERE id=$1")
        .bind(expired_id).execute(&db).await.unwrap();
    expired.request(Method::GET, SESSIONS, None, 401).await;
    let sessions = alice.get(SESSIONS).await;
    assert_eq!(
        rows(&sessions)
            .iter()
            .map(|row| row["client_name"].as_str())
            .collect::<Vec<_>>(),
        [Some("Phone"), Some("Living room"), None]
    );
    for row in rows(&sessions) {
        let fields = row
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            fields,
            BTreeSet::from([
                "id",
                "client_name",
                "app",
                "created_at",
                "expires_at",
                "current",
                "valid_tickets"
            ])
        );
        let date = |key| chrono::DateTime::parse_from_rfc3339(text(&row[key])).unwrap();
        assert!(date("created_at") < date("expires_at"));
        assert_eq!(row["valid_tickets"], 0);
        // Only the apps of other servers have a kind.
        assert_eq!(row["app"], Value::Null);
    }
    let alice_id = current(&sessions);
    let device_id = current(&device.get(SESSIONS).await);
    let phone_id = current(&phone.get(SESSIONS).await);
    let stranger = bob.get(SESSIONS).await;
    let bob_id = current(&stranger);
    assert_eq!(rows(&stranger).len(), 1);
    assert_eq!(
        BTreeSet::from([alice_id, device_id, phone_id, bob_id]).len(),
        4
    );
    for (api, id, code) in [
        (&alice, bob_id, 404),
        (&bob, phone_id, 404),
        (&guest, phone_id, 401),
        (&alice, Uuid::new_v4(), 404),
    ] {
        api.request(Method::DELETE, &format!("{SESSIONS}/{id}"), None, code)
            .await;
    }
    let ticket = format!("/v1/files/{}/ticket", media.id("chapter_file"));
    phone.request(Method::POST, &ticket, None, 200).await;
    sqlx::query("UPDATE playback_sessions SET created_at=now()-interval '2 hours',expires_at=now()-interval '1 minute' WHERE account_session_id=$1")
        .bind(phone_id).execute(&db).await.unwrap();
    let active = phone.request(Method::POST, &ticket, None, 200).await;
    alice.request(Method::POST, &ticket, None, 200).await;
    let tickets: BTreeMap<Uuid, i64> = rows(&alice.get(SESSIONS).await)
        .iter()
        .map(|row| {
            (
                serde_json::from_value(row["id"].clone()).unwrap(),
                row["valid_tickets"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        tickets,
        BTreeMap::from([(alice_id, 1), (device_id, 0), (phone_id, 1)])
    );
    let revoke = format!("{SESSIONS}/{phone_id}");
    alice.request(Method::DELETE, &revoke, None, 204).await;
    alice.request(Method::DELETE, &revoke, None, 404).await;
    phone.request(Method::GET, SESSIONS, None, 401).await;
    guest
        .request(Method::GET, text(&active["url"]), None, 404)
        .await;
    let retained: Vec<Uuid> =
        sqlx::query_scalar("SELECT account_session_id FROM playback_sessions")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(retained, [alice_id]);
    assert_eq!(bob.get(SESSIONS).await, stranger);
    device
        .request(
            Method::DELETE,
            &format!("{SESSIONS}/{device_id}"),
            None,
            204,
        )
        .await;
    device.request(Method::GET, SESSIONS, None, 401).await;
    assert_eq!(rows(&alice.get(SESSIONS).await).len(), 1);
    unauthenticated_without_database(&db, &alice, &guest).await;
    server.stop().await;
}

async fn unauthenticated_without_database(db: &PgPool, signed_in: &Api<'_>, guest: &Api<'_>) {
    let mut tx = db.begin().await.unwrap();
    sqlx::query("LOCK TABLE account_sessions IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .unwrap();
    let waiting = async {
        let responses =
            futures_util::future::join_all((0..12).map(|_| signed_in.get("/v1/profile/changes")))
                .await;
        assert!(responses.iter().all(|body| body["sections"].is_object()));
    };
    let verify = async {
        eventually_within(Duration::from_secs(4),Duration::from_millis(20),"profile requests waiting on session rows",async || {
            let count:i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE '%SELECT s.id AS session,%'").fetch_one(db).await.unwrap();
            (count>=12).then_some(())
        }).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            assert_eq!(
                guest
                    .request(Method::GET, "/v1/profile/changes", None, 401)
                    .await["code"],
                "invalid_session"
            );
            let body = json!({"op_id":Uuid::now_v7(),"op":"add","items":[]});
            assert_eq!(
                guest
                    .request(Method::POST, "/v1/profile/loved/ops", Some(&body), 401)
                    .await["code"],
                "invalid_session"
            );
        })
        .await
        .expect("unauthenticated requests must terminate while the session pool is occupied");
        tx.rollback().await.unwrap();
    };
    tokio::join!(waiting, verify);
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn podcast_bookmarks_are_account_owned_and_survive_other_media_changes() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let media = catalog(&db, data.path()).await;
    let owner = service.account("bookmark-owner", "spoken").await;
    let other = service.account("bookmark-other", "spoken").await;
    sqlx::query("INSERT INTO podcast_state(account_id,feed_key,feed_url,subscribed)
        SELECT id,$1,'https://8.8.8.8/fixture.xml',true FROM accounts WHERE username='bookmark-owner'")
        .bind(format!("{:064x}",1)).execute(&db).await.unwrap();
    snapshot(
        &db,
        1,
        "https://8.8.8.8/fixture.xml",
        "Test podcast",
        &[episode(1, "Episode one", "2026-07-12T12:00:00Z", 60)],
    )
    .await;
    let server = service.start("serve").await;
    let alice = Profile {
        api: Api::login(&service, &server, &owner).await,
    };
    let bob = Profile {
        api: Api::login(&service, &server, &other).await,
    };
    let shows = alice.api.get("/v1/podcasts").await;
    let show = text(&shows["items"][0]["id"]);
    let items = alice
        .api
        .get(&format!("/v1/podcasts/{show}/episodes"))
        .await;
    let item = text(&items["items"][0]["id"]);
    assert_eq!(items["items"][0]["title"], "Episode one");
    bookmarks(&alice, &bob, &media, show, item).await;
    server.stop().await;
}

async fn bookmarks(alice: &Profile<'_>, bob: &Profile<'_>, media: &Media, show: &str, item: &str) {
    let key = format!("{item}@12");
    let mark = json!({"parent":show,"item":item,"title":"Episode one","at":12});
    assert_eq!(
        alice
            .change("audio_bookmarks", "0", json!({(&key):mark}), 200)
            .await["revision"],
        "1"
    );
    assert_eq!(alice.entries("audio_bookmarks").await, json!({(&key):mark}));
    bob.change("audio_bookmarks", "0", json!({(&key):mark}), 404)
        .await;
    let mut forged = mark.clone();
    forged["parent"] = json!(Uuid::new_v4());
    alice
        .change("audio_bookmarks", "1", json!({(&key):forged}), 404)
        .await;
    let chapter = media.id("chapter");
    let local_key = format!("{chapter}@12");
    let local =
        json!({"parent":media.id("audiobook"),"item":chapter,"title":"Local chapter","at":12});
    assert_eq!(
        alice
            .change("audio_bookmarks", "1", json!({(&local_key):local}), 200)
            .await["revision"],
        "2"
    );
    alice
        .api
        .request(Method::DELETE, &format!("/v1/podcasts/{show}"), None, 204)
        .await;
    assert_eq!(
        alice.entries("audio_bookmarks").await,
        json!({(&local_key):local})
    );
}
