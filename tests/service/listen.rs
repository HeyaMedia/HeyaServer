use std::{fs, io::Write, path::Path};

use flate2::{Compression, write::GzEncoder};
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn private_radio_and_podcasts() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let cache = tempfile::tempdir().unwrap();
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", cache.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let alice = service.create_account("alice", false).await;
    let bob = service.create_account("bob", false).await;
    let server = service.start("serve").await;
    let guest = Api::public(&service, &server);
    for path in ["/v1/radio", "/v1/podcasts"] {
        guest.request(Method::GET, path, None, 401).await;
    }
    let alice = Api::login(&service, &server, &alice).await;
    let bob = Api::login(&service, &server, &bob).await;
    radio(&alice, &bob, &db).await;
    directory(&alice, &db).await;
    podcast(&alice, &bob, &db, cache.path()).await;
    server.stop().await;
}

async fn write(api: &Api<'_>, path: &str, method: Method, body: Value, code: u16) -> Value {
    api.request(method, path, Some(&body), code).await
}

async fn radio(alice: &Api<'_>, bob: &Api<'_>, db: &PgPool) {
    let empty = json!({"items":[],"next_offset":null});
    let route = "/v1/radio";
    assert_eq!(alice.get(route).await, empty);
    let inputs = json!({"title":"Station","stream_url":"https://8.8.8.8/radio.mp3","genre":"Talk",
        "country":"Denmark","image_url":"https://radio.example.com/logo.png"});
    // Literal addresses exercise URL validation and persistence without DNS.
    let station = write(alice, route, Method::POST, inputs.clone(), 200).await;
    let id = station["id"].as_str().unwrap();
    let path = format!("{route}/{id}");
    let favorite = format!("{path}/favorite");
    assert_eq!(station["stream_url"], inputs["stream_url"]);
    assert_eq!(station["country"], inputs["country"]);
    // The client reads the picture from this server.
    let picture = station["image_url"].as_str().unwrap();
    assert!(picture.starts_with("/v1/pictures/artwork/cover?"));
    assert_eq!(station["favorite"], false);
    assert_eq!(bob.get(route).await, empty);
    assert_eq!(
        write(bob, &favorite, Method::PUT, json!({"favorite":true}), 404).await,
        json!({"code":"not_found"})
    );
    bob.request(Method::DELETE, &path, None, 404).await;
    assert_eq!(
        write(alice, &favorite, Method::PUT, json!({"favorite":true}), 200).await["favorite"],
        true
    );
    assert_eq!(
        write(alice, route, Method::POST, inputs.clone(), 200).await["favorite"],
        true
    );
    assert_eq!(
        write(alice, route, Method::POST, inputs.clone(), 200).await["id"],
        id
    );
    assert_ne!(
        write(bob, route, Method::POST, inputs.clone(), 200).await["id"],
        id
    );
    for rejected in [
        "ftp://8.8.8.8/radio",
        "http://8.8.8.8:22/radio",
        "https://name:password@8.8.8.8/radio",
    ] {
        let mut payload = inputs.clone();
        payload["stream_url"] = json!(rejected);
        assert_eq!(
            write(alice, route, Method::POST, payload, 400).await,
            json!({"code":"invalid_source_url"})
        );
    }
    sqlx::query(
        "INSERT INTO radio_stations(account_id,stream_url,name)
        SELECT id,'https://8.8.8.8/radio/'||n,'Station '||n
        FROM accounts CROSS JOIN generate_series(1,127) n WHERE username='alice'",
    )
    .execute(db)
    .await
    .unwrap();
    // A station can lack HTTPS, and one that a person types can be at home.
    for accepted in ["http://8.8.8.8:8000/radio", "http://192.168.1.9:8000/live"] {
        let mut payload = inputs.clone();
        payload["stream_url"] = json!(accepted);
        let own = write(bob, route, Method::POST, payload, 200).await;
        assert_eq!(own["stream_url"], accepted);
    }
    // The server itself never opens the one at home.
    let home = "/v1/radio/now-playing?url=http%3A%2F%2F127.0.0.1%3A8000%2Flive";
    bob.request(Method::GET, home, None, 400).await;
    let first = alice.get("/v1/radio?limit=1").await;
    assert_eq!(first["items"][0]["id"], id);
    assert_eq!(first["next_offset"], 1);
    assert_eq!(
        alice
            .request(Method::GET, "/v1/radio?limit=0", None, 400)
            .await["code"],
        "invalid_page"
    );
    let mut additional = inputs.clone();
    additional["stream_url"] = json!("https://8.8.8.8/new.mp3");
    assert_eq!(
        write(alice, route, Method::POST, additional, 409).await["code"],
        "source_limit"
    );
    assert_eq!(
        write(alice, route, Method::POST, inputs, 200).await["id"],
        id
    );
    alice.request(Method::DELETE, &path, None, 204).await;
    alice.request(Method::DELETE, &path, None, 404).await;
}

async fn directory(api: &Api<'_>, db: &PgPool) {
    sqlx::raw_sql(
        "INSERT INTO radio_catalog(id,name,search,listed_url,stream_url,country,country_name,
             languages,genres,clicks,working,same_as)
         SELECT uuidv7(),'Station '||n,'station '||n||E'\\n','https://8.8.8.8/'||n,
             'https://8.8.8.8/'||n,'DK','Denmark','{Danish}','{Pop}',n,true,NULL
         FROM generate_series(1,70) n;
         INSERT INTO radio_catalog(id,name,search,listed_url,stream_url,country,country_name,
             languages,genres,clicks,working,same_as) VALUES
         ('00000000-0000-0000-0000-0000000000a1','ANR',E'anr\\nanr dk nordjylland',
          'http://8.8.8.8/anr','https://8.8.8.8/anr','DK','Denmark','{Danish}','{}',5,true,NULL),
         ('00000000-0000-0000-0000-0000000000a2','Kanran',E'kanran\\n','https://8.8.8.8/k',
          'https://8.8.8.8/k','SE','Sweden','{Swedish}','{Jazz,Pop}',90,true,NULL),
         ('00000000-0000-0000-0000-0000000000a3','ANR (AAC)',E'anr aac\\n','http://8.8.8.8/b',
          'http://8.8.8.8/b','DK','Denmark','{}','{}',1,true,'00000000-0000-0000-0000-0000000000a1'),
         ('00000000-0000-0000-0000-0000000000a4','ANR Gone',E'anr gone\\n','http://8.8.8.8/c',
          'http://8.8.8.8/c','DK','Denmark','{}','{}',1,false,NULL)",
    )
    .execute(db)
    .await
    .unwrap();
    let route = "/v1/radio/directory";
    let titles = |page: &Value| -> Vec<String> {
        let items = page["items"].as_array().unwrap();
        let title = |item: &Value| item["title"].as_str().unwrap().to_owned();
        items.iter().map(title).collect()
    };
    // The best name comes before the most played, and a copy never shows.
    let found = api.get(&format!("{route}?q=anr")).await;
    assert_eq!(titles(&found), ["ANR", "Kanran"]);
    assert_eq!(found["total"], 2);
    assert_eq!(found["items"][0]["stream_url"], "https://8.8.8.8/anr");
    let danish = api
        .get(&format!("{route}?country=dk&language=danish"))
        .await;
    assert_eq!(danish["total"], 71);
    assert_eq!(danish["next_offset"], 60);
    assert_eq!(danish["items"][0]["title"], "Station 70");
    let rest = api.get(&format!("{route}?country=DK&offset=60")).await;
    assert_eq!(rest["items"].as_array().unwrap().len(), 11);
    assert_eq!(rest["next_offset"], Value::Null);
    let jazz = api.get(&format!("{route}?tag=jazz")).await;
    assert_eq!(titles(&jazz), ["Kanran"]);
    let countries = api.get(&format!("{route}/countries")).await;
    assert_eq!(
        countries[0],
        json!({"code":"DK","name":"Denmark","stations":71})
    );
    let genres = api.get(&format!("{route}/genres?country=SE")).await;
    assert_eq!(genres.as_array().unwrap().len(), 2);
    let languages = api.get(&format!("{route}/languages")).await;
    assert_eq!(languages[0], json!({"name":"Danish","stations":71}));
    let names = format!("{route}/00000000-0000-0000-0000-0000000000a1/names");
    let other = json!({"name":"Aalborg Nærradio"});
    let refused = api.request(Method::POST, &names, Some(&other), 403).await;
    assert_eq!(refused["code"], "admin_required");
}

const ALICE_FEED: &str = "https://8.8.8.8/feed.xml";
const BOB_FEED: &str = "https://8.8.8.8/other.xml";

pub(super) fn episode(key: u32, title: &str, published: &str, seconds: u32) -> String {
    format!(
        "<entry><key>{key:064x}</key><title>{title}</title><audio>https://8.8.8.8/placeholder.mp3</audio><date>{published}</date><duration>{seconds}</duration></entry>"
    )
}

pub(super) fn snapshot(data: &Path, key: u32, title: &str, episodes: &[String]) {
    let dir = data.join("listen/feeds/v1");
    fs::create_dir_all(&dir).unwrap();
    let file = fs::File::create(dir.join(format!("{key:064x}.xml.gz"))).unwrap();
    let mut archive = GzEncoder::new(file, Compression::fast());
    write!(archive, "<feed><title>{title}</title><publisher>Fixture</publisher><summary>Synthetic feed</summary>").unwrap();
    for episode in episodes {
        archive.write_all(episode.as_bytes()).unwrap();
    }
    archive.write_all(b"</feed>").unwrap();
    archive.finish().unwrap();
}

async fn podcast(alice: &Api<'_>, bob: &Api<'_>, db: &PgPool, data: &Path) {
    for (user, key, feed) in [("alice", 1, ALICE_FEED), ("bob", 2, BOB_FEED)] {
        sqlx::query(
            "INSERT INTO podcast_state(account_id,feed_key,feed_url,subscribed)
            SELECT id,$2,$3,true FROM accounts WHERE username=$1",
        )
        .bind(user)
        .bind(format!("{key:064x}"))
        .bind(feed)
        .execute(db)
        .await
        .unwrap();
    }
    let mut fixture = vec![
        episode(1, "Newest", "2026-07-12T12:00:00Z", 300),
        episode(2, "Oldest", "2026-07-11T12:00:00Z", 60),
    ];
    snapshot(data, 1, "Alice Feed", &fixture);
    snapshot(
        data,
        2,
        "Bob Feed",
        &[episode(3, "Private", "2026-07-10T12:00:00Z", 80)],
    );
    let route = "/v1/podcasts";
    let show: Uuid =
        serde_json::from_value(alice.get(route).await["items"][0]["id"].clone()).unwrap();
    let other: Uuid =
        serde_json::from_value(bob.get(route).await["items"][0]["id"].clone()).unwrap();
    let rows = alice.get(&format!("{route}/{show}/episodes")).await;
    assert_eq!(rows["items"][0]["title"], "Newest");
    assert_eq!(rows["items"][1]["title"], "Oldest");
    let newest: Uuid = serde_json::from_value(rows["items"][0]["id"].clone()).unwrap();
    let oldest: Uuid = serde_json::from_value(rows["items"][1]["id"].clone()).unwrap();
    let private: Uuid = serde_json::from_value(
        bob.get(&format!("{route}/{other}/episodes")).await["items"][0]["id"].clone(),
    )
    .unwrap();
    let path = format!("{route}/{show}");
    for (api, id) in [(alice, show), (bob, other)] {
        let shows = api.get(route).await;
        let ids = shows["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].clone())
            .collect::<Vec<_>>();
        assert_eq!(ids, [json!(id)]);
    }
    let play = format!("{path}/episodes/{newest}/progress");
    let subscribe = format!("{path}/subscription");
    let episodes = format!("{path}/episodes");
    let refresh = format!("{path}/refresh");
    for (method, endpoint, data) in [
        (Method::GET, &episodes, None),
        (Method::POST, &refresh, None),
        (Method::DELETE, &path, None),
        (Method::PUT, &subscribe, Some(json!({"subscribed":false}))),
        (
            Method::PUT,
            &play,
            Some(json!({"position_ms":1,"finished":false})),
        ),
    ] {
        assert_eq!(
            bob.request(method, endpoint, data.as_ref(), 404).await["code"],
            "not_found"
        );
    }
    assert_eq!(
        alice
            .request(Method::GET, &format!("{episodes}?offset=501"), None, 400)
            .await["code"],
        "invalid_page"
    );
    let page = alice.get(&format!("{episodes}?limit=1")).await;
    assert_eq!(page["next_offset"], 1);
    assert_eq!(page["items"][0]["id"], json!(newest));
    assert!(page["items"][0]["progress"].is_null());
    bob.request(Method::GET, &path, None, 404).await;
    assert_eq!(alice.get(&path).await["next_episode"], page["items"][0]);
    let last = alice.get(&format!("{episodes}?limit=1&offset=1")).await;
    assert!(last["next_offset"].is_null());
    assert_eq!(last["items"][0]["id"], json!(oldest));
    assert_eq!(
        write(
            alice,
            &play,
            Method::PUT,
            json!({"position_ms":-1,"finished":false}),
            400
        )
        .await["code"],
        "invalid_progress"
    );
    let saved = write(
        alice,
        &play,
        Method::PUT,
        json!({"position_ms":125000,"finished":true}),
        200,
    )
    .await;
    assert_eq!(saved["position_ms"], 125_000);
    assert_eq!(saved["finished"], true);
    assert!(
        saved["updated_at"]
            .as_str()
            .is_some_and(|time| !time.is_empty())
    );
    assert_eq!(alice.get(&episodes).await["items"][0]["progress"], saved);
    write(
        alice,
        &format!("{episodes}/{private}/progress"),
        Method::PUT,
        json!({"position_ms":1,"finished":false}),
        404,
    )
    .await;

    // Bulk updates include multiple pages. Undo preserves the device's newer position.
    fixture.extend(
        (10..=120).map(|key| episode(key, &format!("Extra {key}"), "2026-07-01T12:00:00Z", 60)),
    );
    snapshot(data, 1, "Alice Feed", &fixture);
    let bulk = format!("{path}/played");
    let bulk_detailed = format!("{bulk}?return_item=true");
    let undo_path = format!("{bulk}/undo");
    write(bob, &bulk, Method::PUT, json!({"finished":true}), 404).await;
    let mut result = write(
        alice,
        &bulk_detailed,
        Method::PUT,
        json!({"finished":true}),
        200,
    )
    .await;
    assert_eq!(result["changed"], 112);
    assert_eq!(result["total_count"], 113);
    assert_eq!(result["watch_state"], "watched");
    assert_eq!(result["watched_count"], 113);
    assert!(result["next"].is_null() && result["next_episode"].is_null());
    let token = result.as_object_mut().unwrap().remove("undo").unwrap();
    assert!(!token.is_null());
    result.as_object_mut().unwrap().remove("changed");
    assert_eq!(alice.get(&path).await, result);
    let undo = json!({"undo":token});
    write(bob, &undo_path, Method::POST, undo.clone(), 404).await;
    assert_eq!(
        write(alice, &bulk, Method::PUT, json!({"finished":true}), 200).await,
        json!({"changed":0,"undo":null})
    );
    write(
        alice,
        &format!("{episodes}/{oldest}/progress"),
        Method::PUT,
        json!({"position_ms":11000,"finished":false}),
        200,
    )
    .await;
    assert_eq!(
        write(alice, &undo_path, Method::POST, undo.clone(), 200).await,
        json!({"restored":111,"skipped":1})
    );
    assert_eq!(
        write(alice, &undo_path, Method::POST, undo, 200).await,
        json!({"restored":0,"skipped":0})
    );
    let progress: i64 = sqlx::query_scalar("SELECT p.position_ms FROM podcast_state p JOIN accounts a ON a.id=p.account_id WHERE a.username='alice' AND p.feed_url=$1 AND p.episode_key=$2")
        .bind(ALICE_FEED).bind(format!("{:064x}", 2)).fetch_one(db).await.unwrap();
    assert_eq!(progress, 11_000);
    let result = write(
        alice,
        &bulk_detailed,
        Method::PUT,
        json!({"finished":false}),
        200,
    )
    .await;
    assert_eq!(result["changed"], 2);
    assert_eq!(result["watch_state"], "unwatched");
    assert_eq!(result["next"], json!(newest));
    assert_eq!(
        write(
            alice,
            &undo_path,
            Method::POST,
            json!({"undo":result["undo"]}),
            200
        )
        .await["restored"],
        2
    );
    assert_eq!(alice.get(&episodes).await["items"][0]["progress"], saved);
    let mut deep = alice.get(&format!("{episodes}?offset=102&limit=1")).await["items"][0].take();
    let later = format!("{episodes}/{}/progress", deep["id"].as_str().unwrap());
    deep["progress"] = write(
        alice,
        &later,
        Method::PUT,
        json!({"position_ms":21000,"finished":false}),
        200,
    )
    .await;
    let state = alice.get(&path).await;
    assert_eq!(state["next_episode"], deep);
    assert_eq!(state["next"], deep["id"]);
    assert_eq!(state["started_count"], 2);
    assert_eq!(state["watched_count"], 1);
    assert_eq!(state["watch_state"], "in_progress");
    assert_eq!(
        write(
            alice,
            &subscribe,
            Method::PUT,
            json!({"subscribed":false}),
            200
        )
        .await["subscribed"],
        false
    );
    let existing = write(
        alice,
        route,
        Method::POST,
        json!({"feed_url":"https://8.8.8.8/feed.xml"}),
        200,
    )
    .await;
    assert_eq!(existing["id"], json!(show));
    assert_eq!(existing["subscribed"], false);
    assert_eq!(
        alice.request(Method::POST, &refresh, None, 429).await["code"],
        "feed_recently_fetched"
    );
    assert_eq!(
        write(
            alice,
            route,
            Method::POST,
            json!({"feed_url":"https://localhost/feed"}),
            400
        )
        .await["code"],
        "invalid_source_url"
    );
    // All reads use cached fixtures. Importing an uncached feed would contact its origin.
    alice.request(Method::DELETE, &path, None, 204).await;
    alice.request(Method::GET, &episodes, None, 404).await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM podcast_state WHERE feed_url=$1")
        .bind(ALICE_FEED)
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(
        bob.get(&format!("{route}/{other}/episodes")).await["items"][0]["id"],
        json!(private)
    );
}
