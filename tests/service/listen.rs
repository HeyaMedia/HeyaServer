use reqwest::Method;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    profile::ops::{event, socket},
    support::{Api, Postgres, Service},
};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn private_radio_and_podcasts() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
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
    podcast(&alice, &bob, &db).await;
    arrivals(&alice, &bob, &db).await;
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
    // A home page may name a logo, which is read when a client asks for it.
    assert_eq!(jazz["items"][0]["image_url"], Value::Null);
    sqlx::query("UPDATE radio_catalog SET homepage='https://8.8.8.8/' WHERE name='Kanran'")
        .execute(db)
        .await
        .unwrap();
    let jazz = api.get(&format!("{route}?tag=jazz")).await;
    let logo = jazz["items"][0]["image_url"].as_str().unwrap();
    assert!(logo.starts_with("/v1/pictures/artwork/cover?"));
    sqlx::query(
        "INSERT INTO radio_icons(homepage,due_at)
         VALUES ('https://8.8.8.8/',now()+interval '1 day')",
    )
    .execute(db)
    .await
    .unwrap();
    api.request(Method::GET, logo, None, 404).await;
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
    api.request(Method::GET, &names, None, 403).await;

    let administrator = async |value: bool| {
        sqlx::query("UPDATE accounts SET is_admin=$1 WHERE username='alice'")
            .bind(value)
            .execute(db)
            .await
            .unwrap();
    };
    administrator(true).await;
    let found = format!("{route}?q=naerradio");
    let before = api.get(&found).await["total"].as_i64().unwrap();
    for _ in 0..2 {
        api.request(Method::POST, &names, Some(&other), 204).await;
        assert_eq!(api.get(&names).await, json!(["Aalborg Nærradio"]));
        assert_eq!(api.get(&found).await["total"], json!(before + 1));
    }
    let removed = format!("{names}?name=Aalborg%20N%C3%A6rradio");
    api.request(Method::DELETE, &removed, None, 204).await;
    assert_eq!(api.get(&names).await, json!([]));
    assert_eq!(api.get(&found).await["total"], json!(before));
    let unknown = format!("{route}/{}/names", Uuid::new_v4());
    api.request(Method::GET, &unknown, None, 404).await;
    administrator(false).await;
}

const ALICE_FEED: &str = "https://8.8.8.8/feed.xml";
const BOB_FEED: &str = "https://8.8.8.8/other.xml";

/// A key, title, date and length in seconds.
pub(super) type Fixture = (u32, String, &'static str, i32);

pub(super) fn episode(key: u32, title: &str, published: &'static str, seconds: i32) -> Fixture {
    (key, title.into(), published, seconds)
}

/// The ID that the server gives an episode.
fn episode_id(feed: &str, episode: &str) -> Uuid {
    let mut hash = Sha256::new();
    hash.update(b"heya:podcast-episode:");
    hash.update((feed.len() as u64).to_be_bytes());
    hash.update(feed.as_bytes());
    hash.update(episode.as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash.finalize()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// A feed that was just read, so nothing asks its host.
pub(super) async fn snapshot(db: &PgPool, key: u32, url: &str, title: &str, episodes: &[Fixture]) {
    let feed = format!("{key:064x}");
    sqlx::query(
        "INSERT INTO podcast_feeds(feed_key,feed_url,title,publisher,summary,categories,website,
             checked_at,whole_at,due_at)
         VALUES ($1,$2,$3,'Fixture','Synthetic feed','{News}','https://show.example.com/',now(),
             now(),now()+interval '1 day')
         ON CONFLICT DO NOTHING",
    )
    .bind(&feed)
    .bind(url)
    .bind(title)
    .execute(db)
    .await
    .unwrap();
    for (key, title, published, seconds) in episodes {
        let key = format!("{key:064x}");
        sqlx::query(
            "INSERT INTO podcast_episodes(id,feed_key,episode_key,title,published_at,
                 duration_seconds,audio_url)
             VALUES ($1,$2,$3,$4,$5::text::timestamptz,$6,'https://8.8.8.8/placeholder.mp3')
             ON CONFLICT DO NOTHING",
        )
        .bind(episode_id(&feed, &key))
        .bind(&feed)
        .bind(&key)
        .bind(title)
        .bind(published)
        .bind(seconds)
        .execute(db)
        .await
        .unwrap();
    }
}

async fn podcast(alice: &Api<'_>, bob: &Api<'_>, db: &PgPool) {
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
    snapshot(db, 1, ALICE_FEED, "Alice Feed", &fixture).await;
    snapshot(
        db,
        2,
        BOB_FEED,
        "Bob Feed",
        &[episode(3, "Private", "2026-07-10T12:00:00Z", 80)],
    )
    .await;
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
            .request(Method::GET, &format!("{episodes}?offset=100001"), None, 400)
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

    browse(alice, bob, show, newest, oldest).await;

    // Bulk updates include multiple pages. Undo preserves the device's newer position.
    fixture.extend(
        (10..=120).map(|key| episode(key, &format!("Extra {key}"), "2026-07-01T12:00:00Z", 60)),
    );
    snapshot(db, 1, ALICE_FEED, "Alice Feed", &fixture).await;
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
    preview(alice, bob, db).await;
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
    closed(alice, bob, db).await;
}

/// Categories, search, order, and episodes of every show at once.
async fn browse(alice: &Api<'_>, bob: &Api<'_>, show: Uuid, newest: Uuid, oldest: Uuid) {
    let shows = alice.get("/v1/podcasts?category=news").await;
    let first = &shows["items"][0];
    assert_eq!(first["id"], json!(show));
    assert_eq!(first["categories"], json!(["News"]));
    assert_eq!(first["website"], "https://show.example.com/");
    assert!(first["last_checked"].is_string());
    let none = alice.get("/v1/podcasts?category=comedy").await;
    assert_eq!(none["items"], json!([]));

    let route = format!("/v1/podcasts/{show}/episodes");
    let ids = |page: &Value| -> Vec<Value> {
        let items = page["items"].as_array().unwrap();
        items.iter().map(|item| item["id"].clone()).collect()
    };
    let found = alice.get(&format!("{route}?q=new")).await;
    assert_eq!(
        (ids(&found), &found["total"]),
        (vec![json!(newest)], &json!(1))
    );
    let nothing = alice.get(&format!("{route}?q=%25")).await;
    assert_eq!(nothing["total"], 0);
    let reversed = alice.get(&format!("{route}?order=oldest")).await;
    assert_eq!(ids(&reversed), [json!(oldest), json!(newest)]);

    // The newest one is played, and a followed show of another account is not here.
    let unplayed = alice.get("/v1/podcasts/episodes?filter=unplayed").await;
    assert_eq!(ids(&unplayed), [json!(oldest)]);
    assert_eq!(unplayed["items"][0]["podcast"]["title"], "Alice Feed");
    assert_eq!(unplayed["items"][0]["podcast"]["id"], json!(show));
    let started = alice.get("/v1/podcasts/episodes?filter=in_progress").await;
    assert_eq!(started["total"], 0);
    assert_eq!(bob.get("/v1/podcasts/episodes").await["total"], 1);
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

/// What another account follows stays its own, and an account with an age limit
/// gets nothing explicit.
async fn closed(alice: &Api<'_>, bob: &Api<'_>, db: &PgPool) {
    let all = "/v1/podcasts/episodes";
    let shows = bob.get("/v1/podcasts").await;
    let bobs = shows["items"].as_array().unwrap().iter();
    let bobs = bobs
        .clone()
        .find(|show| show["title"] == "Bob Feed")
        .unwrap();
    let route = format!("/v1/podcasts/{}/episodes", text(&bobs["id"]));
    let episode = bob.get(&route).await["items"][0].clone();
    let title = text(&episode["title"]).split(' ').next_back().unwrap();
    assert_ne!(bob.get(&format!("{all}?q={title}")).await["total"], 0);
    for item in alice.get(&format!("{all}?q={title}")).await["items"]
        .as_array()
        .unwrap()
    {
        assert_ne!(item["id"], episode["id"]);
    }
    alice.request(Method::GET, &route, None, 404).await;

    let limit = async |age: Option<i16>, unrated: bool| {
        sqlx::query("UPDATE accounts SET max_age=$1,show_unrated=$2 WHERE username='bob'")
            .bind(age)
            .bind(unrated)
            .execute(db)
            .await
            .unwrap();
    };
    let explicit = async |value: Option<bool>| {
        sqlx::query("UPDATE podcast_feeds SET explicit=$1 WHERE feed_url=$2")
            .bind(value)
            .bind(BOB_FEED)
            .execute(db)
            .await
            .unwrap();
    };
    let progress = format!("{route}/{}/progress", text(&episode["id"]));
    let position = json!({"position_ms":1000,"finished":false});
    for (value, unrated, open) in [
        (None, false, false),
        (None, true, true),
        (Some(true), true, false),
        (Some(false), false, true),
    ] {
        limit(Some(12), unrated).await;
        explicit(value).await;
        let status = if open { 200 } else { 404 };
        bob.request(Method::GET, &route, None, status).await;
        bob.request(Method::PUT, &progress, Some(&position), status)
            .await;
        let listed = bob.get("/v1/podcasts?limit=100").await;
        let listed = listed["items"].as_array().unwrap();
        assert_eq!(listed.iter().any(|show| show["id"] == bobs["id"]), open);
        let found = bob.get(all).await;
        let found = found["items"].as_array().unwrap();
        assert_eq!(found.iter().any(|item| item["id"] == episode["id"]), open);
    }
    // One explicit episode of a show that is not.
    sqlx::query("UPDATE podcast_episodes SET explicit=true WHERE id=$1::text::uuid")
        .bind(text(&episode["id"]))
        .execute(db)
        .await
        .unwrap();
    assert_eq!(bob.get(&route).await["total"], 0);
    bob.request(Method::PUT, &progress, Some(&position), 404)
        .await;
    limit(None, false).await;
    assert_eq!(bob.get(&route).await["total"], 1);
}

/// A show that the account does not follow has the same shape as one it does.
async fn preview(alice: &Api<'_>, bob: &Api<'_>, db: &PgPool) {
    let url = "https://8.8.8.8/preview.xml";
    let key = hex::encode(Sha256::digest(url.as_bytes()));
    sqlx::query(
        "INSERT INTO podcast_feeds(feed_key,feed_url,title,checked_at,whole_at,due_at)
         VALUES ($1,$2,'Preview',now(),now(),now()+interval '1 day')",
    )
    .bind(&key)
    .bind(url)
    .execute(db)
    .await
    .unwrap();
    for number in 1..=3 {
        let episode = format!("{number:064x}");
        sqlx::query(
            "INSERT INTO podcast_episodes(id,feed_key,episode_key,title,audio_url)
             VALUES ($1,$2,$3,'Episode','https://8.8.8.8/a.mp3')",
        )
        .bind(episode_id(&key, &episode))
        .bind(&key)
        .bind(episode)
        .execute(db)
        .await
        .unwrap();
    }
    let route = "/v1/podcasts/preview?feed_url=https%3A%2F%2F8.8.8.8%2Fpreview.xml";
    let page = alice.get(&format!("{route}&limit=2")).await;
    assert_eq!(page["title"], "Preview");
    assert_eq!(page["saved"], Value::Null);
    assert_eq!(page["subscribed"], false);
    assert_eq!(
        (&page["total"], &page["next_offset"]),
        (&json!(3), &json!(2))
    );
    assert_eq!(page["episodes"].as_array().unwrap().len(), 2);
    let followed = write(
        bob,
        "/v1/podcasts",
        Method::POST,
        json!({"feed_url":url}),
        200,
    )
    .await;
    assert_eq!(followed["id"], page["id"]);
    assert_eq!(bob.get(route).await["saved"], page["id"]);
}

/// Save episodes as a reading of the feed does, and tell the sockets.
async fn found(db: &PgPool, feed: &str, titles: &[(&str, Option<bool>)]) {
    let mut tx = db.begin().await.unwrap();
    let (key, at): (String, chrono::DateTime<chrono::Utc>) =
        sqlx::query_as("SELECT feed_key,now() FROM podcast_feeds WHERE feed_url=$1")
            .bind(feed)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    for (title, explicit) in titles {
        let episode = hex::encode(Sha256::digest(title.as_bytes()));
        sqlx::query(
            "INSERT INTO podcast_episodes(id,feed_key,episode_key,title,audio_url,published_at,
                 explicit,found_at)
             VALUES ($1,$2,$3,$4,'https://8.8.8.8/a.mp3',clock_timestamp(),$5,now())",
        )
        .bind(episode_id(&key, &episode))
        .bind(&key)
        .bind(episode)
        .bind(title)
        .bind(explicit)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    sqlx::query("SELECT pg_notify('heya_live_events_v1',$1)")
        .bind(json!({"type":"podcast","feed_key":key,"found_at":at}).to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// Accounts hear of the episodes that come after they began to follow a show.
async fn arrivals(alice: &Api<'_>, bob: &Api<'_>, db: &PgPool) {
    const FEED: &str = "https://8.8.8.8/preview.xml";
    let all = "/v1/podcasts/episodes?filter=new";
    let show = async |api: &Api<'_>, title: &str| {
        let shows = api.get("/v1/podcasts?limit=100").await;
        let shows = shows["items"].as_array().unwrap();
        let show = shows.iter().find(|show| show["title"] == title).unwrap();
        text(&show["id"]).to_owned()
    };
    let follow = async |api: &Api<'_>, id: &str, value: bool| {
        let path = format!("/v1/podcasts/{id}/subscription");
        write(api, &path, Method::PUT, json!({"subscribed":value}), 200).await;
    };
    let preview = show(bob, "Preview").await;
    // She removed it, and the fixture has no key that importing would find.
    sqlx::query(
        "INSERT INTO podcast_state(account_id,feed_key,feed_url)
         SELECT a.id,f.feed_key,f.feed_url FROM accounts a,podcast_feeds f
         WHERE a.username='alice' AND f.feed_url=$1",
    )
    .bind(ALICE_FEED)
    .execute(db)
    .await
    .unwrap();
    let own = show(alice, "Alice Feed").await;
    follow(alice, &own, true).await;
    assert_eq!(bob.get(all).await["total"], 0);

    let mut bobs = socket(bob).await;
    let mut others = socket(alice).await;
    event(&mut bobs, "resync").await;
    event(&mut others, "resync").await;
    // The first socket starts the listener, which takes a moment.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let titles = ["One", "Two", "Three", "Four"].map(|title| (title, None));
    found(db, FEED, &titles).await;
    let heard = event(&mut bobs, "podcasts").await;
    let shows = heard["shows"].as_array().unwrap();
    assert_eq!(shows.len(), 1);
    assert_eq!(
        (&shows[0]["id"], &shows[0]["count"]),
        (&json!(preview), &json!(4))
    );
    assert_eq!(shows[0]["episodes"].as_array().unwrap().len(), 3);
    assert_eq!(shows[0]["episodes"][0]["title"], "Four");
    // Alice does not follow it, so her first word is of her own show.
    found(db, ALICE_FEED, &[("Hers", None)]).await;
    let heard = event(&mut others, "podcasts").await;
    assert_eq!(heard["shows"].as_array().unwrap().len(), 1);
    assert_eq!(heard["shows"][0]["id"], json!(own));

    let page = bob.get(all).await;
    assert_eq!(page["total"], 4);
    assert_eq!(page["items"][0]["new"], true);
    let route = format!("/v1/podcasts/{preview}");
    assert_eq!(bob.get(&route).await["new_count"], 4);
    let old = bob.get(&format!("{route}/episodes?q=Episode")).await;
    assert_eq!(old["items"][0]["new"], false);
    // One is started and one is heard.
    for (index, finished) in [(0, false), (1, true)] {
        let episode = text(&page["items"][index]["id"]);
        let path = format!("{route}/episodes/{episode}/progress");
        let body = json!({"position_ms":1000,"finished":finished});
        write(bob, &path, Method::PUT, body, 200).await;
    }
    let browse = bob.get("/v1/podcasts?browse=true").await;
    assert_eq!(browse["podcasts"]["new"], 2);

    // A loopback URL is refused by the podcast reader. Only the notes can
    // supply chapters, without trying to download audio from the public feed.
    let episode = text(&page["items"][0]["id"]);
    sqlx::query(
        "UPDATE podcast_episodes SET audio_url='http://127.0.0.1:1/test.mp3' WHERE id=$1::uuid",
    )
    .bind(episode)
    .execute(db)
    .await
    .unwrap();
    let path = format!("{route}/episodes/{episode}/chapters");
    assert_eq!(bob.get(&path).await, json!({"items":[]}));
    sqlx::query("UPDATE podcast_episodes SET summary='0:00 Intro 1:05 News' WHERE id=$1::uuid")
        .bind(&episode)
        .execute(db)
        .await
        .unwrap();
    let chapters = json!([{"start_ms":0,"title":"Intro"},{"start_ms":65000,"title":"News"}]);
    assert_eq!(bob.get(&path).await["items"], chapters);
    alice.request(Method::GET, &path, None, 404).await;

    sqlx::query("UPDATE podcast_feeds SET explicit=false WHERE feed_url=$1")
        .bind(FEED)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE accounts SET max_age=12,show_unrated=false WHERE username='bob'")
        .execute(db)
        .await
        .unwrap();
    assert_eq!(event(&mut bobs, "resync").await["reason"], "scope_changed");
    found(db, FEED, &[("Closed", Some(true))]).await;
    found(db, FEED, &[("Open", Some(false))]).await;
    let heard = event(&mut bobs, "podcasts").await;
    assert_eq!(heard["shows"].as_array().unwrap().len(), 1);
    assert_eq!(heard["shows"][0]["episodes"][0]["title"], "Open");

    // Following again begins anew.
    follow(bob, &preview, false).await;
    assert_eq!(bob.get(all).await["total"], 0);
    follow(bob, &preview, true).await;
    assert_eq!(bob.get(all).await["total"], 0);
}
