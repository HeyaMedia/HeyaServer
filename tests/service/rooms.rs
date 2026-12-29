//! Imitated apps in one room: each with a sign-in, a socket and its own rights.
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use super::{
    play_tracks::ffmpeg,
    support::{Api, Postgres, RunningService, Service, eventually},
};

/// An app: the routes with one sign-in, and the events of its socket.
struct App<'a> {
    api: Api<'a>,
    id: Uuid,
    socket: Option<reqwest::Upgraded>,
}

impl<'a> App<'a> {
    async fn open(service: &'a Service, server: &'a RunningService, who: &Value) -> Self {
        let api = Api::login(service, server, who).await;
        let me = api.get("/v1/sessions/current").await;
        let id = me["user_id"].as_str().or(me["id"].as_str()).unwrap();
        let mut app = Self {
            id: id.parse().unwrap(),
            api,
            socket: None,
        };
        app.connect().await;
        app
    }

    async fn connect(&mut self) {
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(self.api.url("/v1/events/ws"))
            .bearer_auth(self.api.session_token())
            .header("connection", "Upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", STANDARD.encode(Uuid::new_v4()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 101);
        self.socket = Some(response.upgrade().await.unwrap());
        // The first event comes when the server listens for the account.
        self.event("resync").await;
    }

    /// The next message of the server, answering its pings.
    async fn message(&mut self) -> Value {
        let socket = self.socket.as_mut().expect("connected");
        loop {
            let head = [
                socket.read_u8().await.unwrap(),
                socket.read_u8().await.unwrap(),
            ];
            let length = match head[1] {
                126 => u64::from(socket.read_u16().await.unwrap()),
                127 => socket.read_u64().await.unwrap(),
                short => u64::from(short),
            };
            let mut data = vec![0; length as usize];
            socket.read_exact(&mut data).await.unwrap();
            match head[0] {
                0x81 => return serde_json::from_slice(&data).unwrap(),
                0x89 => {
                    let mut pong = vec![0x8a, 0x80 | data.len() as u8, 0, 0, 0, 0];
                    pong.extend(data);
                    socket.write_all(&pong).await.unwrap();
                }
                other => panic!("frame {other:x}"),
            }
        }
    }

    /// The next event of this type. The ones before it are dropped.
    async fn event(&mut self, kind: &str) -> Value {
        self.event_where(kind, |_| true).await
    }

    async fn event_where(&mut self, kind: &str, fits: impl Fn(&Value) -> bool) -> Value {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let event = self.message().await;
                if event["type"] == kind && fits(&event) {
                    return event;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no event {kind}"))
    }

    /// Everything that arrives within the time.
    async fn all_events(&mut self, time: Duration) -> Vec<Value> {
        let mut events = Vec::new();
        let end = Instant::now() + time;
        while let Ok(event) = tokio::time::timeout_at(end.into(), self.message()).await {
            events.push(event);
        }
        events
    }

    async fn post(&self, path: &str, body: Value, status: u16) -> Value {
        self.api
            .request(Method::POST, path, Some(&body), status)
            .await
    }

    async fn delete(&self, path: &str, status: u16) -> Value {
        self.api.request(Method::DELETE, path, None, status).await
    }

    async fn room(&self) -> Value {
        self.api.get("/v1/rooms/current").await["room"].clone()
    }

    async fn report(&self, room: &str, entry: &Value, more: Value) {
        let mut body = json!({"device_id":"app","entry":entry,"ready":true,"place_ms":0,
            "at":chrono::Utc::now().timestamp_millis()});
        body.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        self.api
            .request(
                Method::PUT,
                &format!("/v1/rooms/{room}/output"),
                Some(&body),
                204,
            )
            .await;
    }
}

fn id(name: &str) -> Uuid {
    // As md5(name)::uuid in the fixture.
    let output = std::process::Command::new("sh")
        .args([
            "-c",
            "printf %s \"$0\" | (md5 -q 2>/dev/null || md5sum | cut -c1-32)",
            name,
        ])
        .output()
        .unwrap();
    String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// Films in two libraries, a third that only some may open, and songs of a few
/// seconds.
async fn titles(db: &PgPool) {
    sqlx::raw_sql(
        "INSERT INTO libraries(id,name,kind) VALUES
           (md5('films')::uuid,'Films','movies'),(md5('copies')::uuid,'Copies','movies'),
           (md5('secret')::uuid,'Secret','movies'),(md5('music')::uuid,'Music','music');
         INSERT INTO library_paths(library_id,path) SELECT id,'/none/'||name FROM libraries;
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind,min_age,parent_id)
         SELECT md5(key)::uuid,md5(library)::uuid,key,name,name,name,name,kind,age,md5(parent)::uuid FROM (VALUES
           ('band','music','Band','artist',0,NULL),('album','music','Album','album',0,'band'),
           ('one','music','One','track',0,'album'),('two','music','Two','track',0,'album'),
           ('three','music','Three','track',0,'album'),
           ('film','films','Film','movie',0,NULL),('other','films','Other','movie',0,NULL),
           ('old','films','Grown','movie',18,NULL),
           ('copy','copies','Film','movie',0,NULL),
           ('hidden','secret','Hidden Name','movie',0,NULL)) t(key,library,name,kind,age,parent);
         INSERT INTO library_files(id,library_id,library_path_id,path,class,size_bytes,modified_at,content_stamp,duration_ms,probed_at)
         SELECT md5('file '||file)::uuid,p.library_id,p.id,file,'primary',size,now(),file,length,now() FROM (VALUES
           ('one','music',10,3000),('two','music',10,3000),('three','music',10,600000),
           ('film','films',10,6000000),('film long','films',30,7000000),
           ('film 4k','films',20,6001000),
           ('other','films',10,5000000),('old','films',10,5000000),
           ('copy','copies',10,6002000),('hidden','secret',10,4000000)) f(file,library,size,length)
         JOIN library_paths p ON p.library_id=md5(library)::uuid;
         INSERT INTO entity_files(entity_id,file_id,library_id,part_number,edition_label)
         SELECT e.id,md5('file '||file)::uuid,e.library_id,1,label FROM (VALUES
           ('one','one',NULL),('two','two',NULL),('three','three',NULL),('film','film',NULL),
           ('film','film 4k',NULL),('film','film long','Extended'),('other','other',NULL),
           ('old','old',NULL),('copy','copy',NULL),('hidden','hidden',NULL)) f(entity,file,label)
         JOIN entities e ON e.id=md5(entity)::uuid;
         DELETE FROM entity_copies WHERE entity_id IN (md5('film')::uuid,md5('copy')::uuid);
         INSERT INTO entity_copies(entity_id,group_id,library_id,kind)
         SELECT id,md5('film')::uuid,library_id,kind FROM entities
         WHERE id IN (md5('film')::uuid,md5('copy')::uuid);",
    )
    .execute(db)
    .await
    .unwrap();
}

struct House {
    _pg: Postgres,
    db: PgPool,
    service: Service,
    anna: Value,
    bo: Value,
    cleo: Value,
}

/// Anna and Bo may open all but the copies, Cleo only copies and music.
async fn house() -> House {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    titles(&db).await;
    let mut people = Vec::new();
    for (name, libraries) in [
        ("anna", &["films", "secret", "music"][..]),
        ("bo", &["films", "secret", "music"]),
        ("cleo", &["copies", "music"]),
    ] {
        people.push(service.create_account(name, false).await);
        for library in libraries {
            sqlx::query(
                "INSERT INTO library_access(account_id,library_id)
                 SELECT id,md5($2)::uuid FROM accounts WHERE username=$1",
            )
            .bind(name)
            .bind(library)
            .execute(&db)
            .await
            .unwrap();
        }
    }
    let cleo = people.pop().unwrap();
    let bo = people.pop().unwrap();
    let anna = people.pop().unwrap();
    House {
        _pg: pg,
        db,
        service,
        anna,
        bo,
        cleo,
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

/// Start a room with these titles, and bring the others in by invitation.
async fn party(host: &App<'_>, others: &mut [&mut App<'_>], titles: &[&str]) -> String {
    let ids: Vec<Uuid> = titles.iter().map(|title| id(title)).collect();
    let room = host.post("/v1/rooms", json!({"item_ids":ids}), 200).await;
    let room = text(&room["id"]).to_owned();
    for other in others {
        let path = format!("/v1/rooms/{room}/members");
        host.post(&path, json!({"account_ids":[other.id]}), 200)
            .await;
        let invitation = other.event("room_invitation").await["invitation"].clone();
        assert_eq!(invitation["room_id"], room.as_str());
        assert_eq!(invitation["by"]["id"], json!(host.id));
        other
            .post(&format!("/v1/rooms/{room}/join"), json!({}), 200)
            .await;
    }
    room
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_room_plays_the_same_for_all() {
    let house = house().await;
    let server = house.service.start("serve").await;
    let anna = &mut App::open(&house.service, &server, &house.anna).await;
    let bo = &mut App::open(&house.service, &server, &house.bo).await;
    let cleo = &mut App::open(&house.service, &server, &house.cleo).await;

    // Three songs of which two are short. Bo is there, Cleo comes late.
    let room = party(anna, &mut [bo], &["one", "two", "three"]).await;
    let state = anna.room().await["state"].clone();
    let one = state["entry"].clone();
    assert_eq!(
        (&state["playing"], &state["place_ms"]),
        (&json!(false), &json!(0))
    );
    assert_eq!(state["next"]["item"]["id"], json!(id("two")));
    let played = bo
        .post(&format!("/v1/rooms/{room}/play"), json!({"entry":one}), 200)
        .await;
    let starts = played["state"]["at"].as_i64().unwrap();
    assert_eq!(played["state"]["next"]["at"], json!(starts + 3000));
    let heard = anna
        .event_where("room", |e| e["room"]["state"]["playing"] == true)
        .await;
    assert_eq!(heard["room"]["state"]["at"], json!(starts));
    assert_eq!(heard["room"]["revision"], played["revision"]);
    let again = bo
        .post(&format!("/v1/rooms/{room}/play"), json!({"entry":one}), 200)
        .await;
    assert_eq!(again["revision"], played["revision"], "it plays already");

    // The server goes on by itself, without a gap.
    let second = anna
        .event_where("room", |e| {
            e["room"]["state"]["item"]["id"] == json!(id("two"))
        })
        .await;
    assert_eq!(second["room"]["state"]["at"], json!(starts + 3000));
    let link = anna
        .post(&format!("/v1/rooms/{room}/link"), json!({}), 200)
        .await;
    let late = cleo.post("/v1/rooms/join", link, 200).await;
    assert_eq!(late["members"].as_array().unwrap().len(), 3);
    let third = cleo
        .event_where("room", |e| {
            e["room"]["state"]["item"]["id"] == json!(id("three"))
        })
        .await;
    assert_eq!(third["room"]["state"]["at"], json!(starts + 6000));
    assert_eq!(third["room"]["state"]["next"], Value::Null);

    // Two at once: the second one meets another state and gets it.
    let now = anna.room().await;
    let seek = |place: i64| json!({"revision":now["revision"],"entry":now["state"]["entry"],"place_ms":place});
    let path = format!("/v1/rooms/{room}/seek");
    let first = seek(100_000);
    let (a, b) = tokio::join!(
        anna.api
            .exchange(Method::POST, &path, Some(&first), None, 200),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            bo.post(&path, seek(200_000), 409).await
        }
    );
    let a: Value = serde_json::from_slice(&a.bytes().await.unwrap()).unwrap();
    assert_eq!(b["code"], "room_changed");
    assert_eq!(b["room"]["state"]["place_ms"], json!(100_000));
    assert_eq!(b["room"]["revision"], a["revision"]);
    assert_eq!(b["room"]["members"][1]["you"], json!(true), "made for Bo");
    let stale = json!({"entry":one});
    anna.post(&format!("/v1/rooms/{room}/pause"), stale, 409)
        .await;

    // The queue: add, move, take out what plays.
    let entries = format!("/v1/rooms/{room}/items");
    let added = anna
        .post(
            &entries,
            json!({"item_ids":[id("one"),id("film")],"after":one}),
            200,
        )
        .await;
    assert_eq!(added["closed_for"], json!(0), "Cleo has a copy of the film");
    let list = cleo.api.get(&entries).await;
    let named = |list: &Value| -> Vec<String> {
        let items = list["items"].as_array().unwrap();
        items
            .iter()
            .map(|e| text(&e["item"]["title"]).to_owned())
            .collect()
    };
    assert_eq!(named(&list), ["One", "One", "Film", "Two", "Three"]);
    assert_eq!(list["items"][2]["item"]["id"], json!(id("copy")));
    let last = &list["items"][4]["id"];
    let to_start = json!({"revision":list["revision"],"after":null});
    let path = format!("{entries}/{}", text(last));
    bo.api
        .request(Method::PUT, &path, Some(&to_start), 200)
        .await;
    bo.api
        .request(Method::PUT, &path, Some(&to_start), 409)
        .await;
    let list = cleo.api.get(&format!("{entries}?limit=2")).await;
    assert_eq!(
        (named(&list), &list["total"]),
        (vec!["Three".into(), "One".into()], &json!(5))
    );
    let after = cleo.delete(&path, 200).await;
    assert_eq!(
        after["state"]["item"]["title"], "One",
        "what follows plays on"
    );
    assert_eq!(after["state"]["playing"], json!(true));
    anna.post(
        &entries,
        json!({"item_ids":[id("hidden"),id("other")]}),
        200,
    )
    .await;
    cleo.post(&entries, json!({"item_ids":[id("other")]}), 404)
        .await;

    // A restart ends nothing.
    let before = anna.room().await;
    server.stop().await;
    let server = house.service.start("serve").await;
    let anna = App::open(&house.service, &server, &house.anna).await;
    let after = anna.room().await;
    assert_eq!(after["id"], before["id"]);
    assert_eq!(after["item_count"], before["item_count"]);
    let bo = App::open(&house.service, &server, &house.bo).await;
    eventually("both are back", || async {
        let members = anna.room().await["members"].clone();
        (members[0]["state"] == "here" && members[1]["state"] == "here").then_some(())
    })
    .await;
    // Nobody is left in it: it ends after ten minutes.
    for app in [&anna, &bo] {
        app.post(&format!("/v1/rooms/{room}/leave"), json!({}), 204)
            .await;
        assert_eq!(app.room().await, Value::Null);
        app.api.request(Method::GET, &entries, None, 404).await;
    }
    eventually("Cleo is away", || async {
        sqlx::query_scalar::<_, bool>("SELECT empty_since IS NOT NULL AND NOT playing FROM rooms")
            .fetch_one(&house.db)
            .await
            .unwrap()
            .then_some(())
    })
    .await;
    sqlx::query("UPDATE rooms SET empty_since=now()-interval '601 seconds'")
        .execute(&house.db)
        .await
        .unwrap();
    server.stop().await;
    let rooms = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM rooms")
            .fetch_one(&house.db)
            .await
            .unwrap()
    };
    let _server = house.service.start("serve").await;
    assert_eq!(rooms().await, 1, "the ten minutes count anew");
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_film_waits_for_those_who_can_play_it() {
    let house = house().await;
    let server = house.service.start("serve").await;
    let anna = &mut App::open(&house.service, &server, &house.anna).await;
    let bo = &mut App::open(&house.service, &server, &house.bo).await;
    let cleo = &mut App::open(&house.service, &server, &house.cleo).await;
    let room = party(anna, &mut [bo, cleo], &["other", "film"]).await;
    let cleo_id = cleo.id;
    let state = anna.room().await["state"].clone();
    let other = state["entry"].clone();
    anna.report(&room, &other, json!({})).await;
    let waiting = anna
        .post(
            &format!("/v1/rooms/{room}/play"),
            json!({"entry":other}),
            200,
        )
        .await["state"]
        .clone();
    assert_eq!(waiting["playing"], json!(true));
    let r#for = waiting["waiting"]["for"].as_array().unwrap();
    assert!(r#for.contains(&json!(bo.id)) && !r#for.contains(&json!(anna.id)));
    // Cleo cannot open this film, so nobody waits for Cleo.
    let asked = Instant::now();
    bo.report(&room, &other, json!({})).await;
    let going = |e: &Value| {
        e["room"]["state"]["waiting"].is_null() && e["room"]["state"]["playing"] == true
    };
    let started = bo.event_where("room", going).await;
    assert!(asked.elapsed() < Duration::from_secs(5));
    let lead =
        started["room"]["state"]["at"].as_i64().unwrap() - chrono::Utc::now().timestamp_millis();
    assert!((500..=2000).contains(&lead), "{lead}");
    // Bo stalls, and is ready again.
    bo.report(&room, &other, json!({"stalled":true})).await;
    anna.event_where("room", |e| !e["room"]["state"]["waiting"].is_null())
        .await;
    bo.report(&room, &other, json!({})).await;
    anna.event_where("room", going).await;

    // Cleo's app cannot hold up what Cleo may not open, nor ask where it is.
    let sees = |e: &Value| e["member"]["id"] == json!(cleo_id);
    let quiet = anna.all_events(Duration::from_millis(500)).await;
    drop(quiet);
    let lie = json!({"stalled":true,"place_ms":0});
    cleo.report(&room, &other, lie).await;
    let heard = anna.all_events(Duration::from_secs(1)).await;
    assert!(!heard.iter().any(sees), "{heard:#?}");
    let seen = cleo.room().await;
    assert_eq!(seen["state"]["waiting"], Value::Null);
    let me = seen["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["you"] == true)
        .unwrap()
        .clone();
    assert_eq!((&me["behind_ms"], &me["ready"]), (&json!(0), &json!(false)));
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM room_outputs WHERE account_id=$1")
        .bind(cleo_id)
        .fetch_one(&house.db)
        .await
        .unwrap();
    assert_eq!(kept, 0);

    // The room waits for Bo a second time, and then goes on without Bo.
    bo.report(&room, &other, json!({"stalled":true})).await;
    anna.event_where("room", |e| !e["room"]["state"]["waiting"].is_null())
        .await;
    bo.report(&room, &other, json!({})).await;
    anna.event_where("room", going).await;
    bo.report(&room, &other, json!({"stalled":true})).await;
    let behind = anna
        .event_where("room_member", |e| e["member"]["catching_up"] == true)
        .await;
    assert_eq!(behind["member"]["id"], json!(bo.id));
    assert_eq!(anna.room().await["state"]["waiting"], Value::Null);

    // The edition is fixed by who adds it: the common cut in any quality.
    let film = anna.room().await["state"]["next"].clone();
    assert_eq!(film["at"], Value::Null, "a film waits first");
    assert_ne!(film["file_id"], Value::Null, "not each file is this cut");
    assert_ne!(film["file_id"], json!(id("file film long")));
    let revision = anna.room().await["revision"].clone();
    let select = json!({"revision":revision,"entry":film["entry"]});
    anna.post(&format!("/v1/rooms/{room}/select"), select, 200)
        .await;
    let seen = cleo.room().await["state"].clone();
    assert_eq!(
        (&seen["item"]["id"], &seen["locked"]),
        (&json!(id("copy")), &Value::Null)
    );
    // Each reason that keeps an entry locked.
    let sql = async |text: &'static str| {
        sqlx::raw_sql(text).execute(&house.db).await.unwrap();
    };
    let mine = async |who: &App<'_>| who.room().await["state"].clone();
    sql("UPDATE library_files SET duration_ms=6100000 WHERE path='copy'").await;
    let seen = mine(cleo).await;
    assert_eq!(
        (&seen["locked"], &seen["item"]["id"]),
        (&json!("edition"), &json!(id("copy")))
    );
    sql("UPDATE library_files SET duration_ms=6002000,status='missing' WHERE path='copy'").await;
    assert_eq!(mine(cleo).await["locked"], json!("unavailable"));
    assert_eq!(mine(anna).await["locked"], Value::Null, "only for Cleo");
    sql("UPDATE library_files SET status='ok' WHERE path='copy';
         UPDATE entities SET available=true")
    .await;
    assert_eq!(mine(cleo).await["locked"], Value::Null);
    sql(
        "UPDATE entities SET min_age=18 WHERE entity_key IN ('copy','film');
         UPDATE accounts SET max_age=12 WHERE username='cleo'",
    )
    .await;
    let seen = mine(cleo).await;
    assert_eq!(
        (&seen["locked"], &seen["item"]),
        (&json!("rights"), &Value::Null)
    );
    assert_eq!(seen["place_ms"], json!(0));
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_forbidden_title_leaves_no_trace() {
    let house = house().await;
    let server = house.service.start("serve").await;
    let anna = &mut App::open(&house.service, &server, &house.anna).await;
    let cleo = &mut App::open(&house.service, &server, &house.cleo).await;
    let room = party(anna, &mut [cleo], &["hidden"]).await;
    let entry = anna.room().await["state"]["entry"].clone();
    let entries = format!("/v1/rooms/{room}/items");
    let messages = format!("/v1/rooms/{room}/messages");
    anna.post(
        &format!("/v1/rooms/{room}/play"),
        json!({"entry":entry}),
        200,
    )
    .await;
    anna.post(
        &messages,
        json!({"kind":"text","text":"look at this","entry":entry,"place_ms":2345678}),
        200,
    )
    .await;
    anna.post(
        &messages,
        json!({"kind":"reaction","text":"wow","entry":entry,"place_ms":2345678}),
        200,
    )
    .await;
    let revision = anna.room().await["revision"].clone();
    let seek = json!({"revision":revision,"entry":entry,"place_ms":1234567});
    anna.post(&format!("/v1/rooms/{room}/seek"), seek, 200)
        .await;
    let added = anna
        .post(&entries, json!({"item_ids":[id("hidden")]}), 200)
        .await;
    assert_eq!(added["closed_for"], json!(1));

    let mut told = cleo.all_events(Duration::from_secs(3)).await;
    let kinds = |kind: &str| told.iter().filter(|e| e["type"] == kind).count();
    assert!(
        kinds("room") >= 3 && kinds("room_message") >= 4,
        "{told:#?}"
    );
    let seen = cleo.room().await;
    assert_eq!(seen["state"]["locked"], "rights");
    told.push(seen);
    told.push(cleo.api.get(&entries).await);
    told.push(cleo.api.get(&messages).await);
    let told = serde_json::to_string(&told).unwrap();
    for trace in [
        "Hidden".into(),
        id("hidden").to_string(),
        id("file hidden").to_string(),
        id("secret").to_string(),
        "4000000".into(),
        "1234567".into(),
        // Long enough not to turn up in a time by chance.
        "2345678".into(),
    ] {
        assert!(!told.contains(trace.as_str()), "{trace} in {told}");
    }
    let read = cleo.api.get(&messages).await;
    for message in read["messages"].as_array().unwrap() {
        assert_eq!(
            (&message["entry"], &message["place_ms"]),
            (&Value::Null, &Value::Null)
        );
    }
    // A message cannot be used to ask about an entry of another room.
    let lie = json!({"kind":"text","text":"x","entry":Uuid::now_v7(),"place_ms":5});
    let sent = cleo.post(&messages, lie, 200).await;
    assert_eq!(
        (&sent["entry"], &sent["place_ms"]),
        (&Value::Null, &Value::Null)
    );
    cleo.post(&messages, json!({"kind":"action","text":"left"}), 400)
        .await;
    cleo.post(&messages, json!({"kind":"reaction","text":"boo"}), 400)
        .await;
    cleo.post(
        &messages,
        json!({"kind":"text","text":"x".repeat(501)}),
        400,
    )
    .await;
    // Bo joins now, and reads nothing from before. Others delete only their own.
    let bo = &mut App::open(&house.service, &server, &house.bo).await;
    let link = anna
        .post(&format!("/v1/rooms/{room}/link"), json!({}), 200)
        .await;
    bo.post("/v1/rooms/join", link, 200).await;
    let read = bo.api.get(&messages).await;
    assert_eq!(read["messages"].as_array().unwrap().len(), 1, "{read}");
    assert_eq!(read["messages"][0]["text"], "joined");
    let one = format!("{messages}/{}", sent["id"]);
    bo.delete(&one, 404).await;
    anna.delete(&one, 204).await;
    bo.event("room_message_removed").await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn who_is_in_a_room_is_for_its_people_to_say() {
    let house = house().await;
    let server = house.service.start("serve").await;
    let anna = &mut App::open(&house.service, &server, &house.anna).await;
    let bo = &mut App::open(&house.service, &server, &house.bo).await;
    let cleo = &mut App::open(&house.service, &server, &house.cleo).await;
    let boss = house.service.create_account("boss", true).await;
    let boss = App::open(&house.service, &server, &boss).await;
    let room = party(anna, &mut [bo], &["one"]).await;
    let at = |part: &str| format!("/v1/rooms/{room}{part}");

    // For anybody else the room does not exist, also for an administrator.
    for app in [&*cleo, &boss] {
        for path in [at("/items"), at("/messages"), at("/people")] {
            let gone = app.api.request(Method::GET, &path, None, 404).await;
            assert_eq!(gone["code"], "room_ended");
        }
        app.post(&at("/join"), json!({}), 404).await;
        app.post(&at("/leave"), json!({}), 404).await;
        app.delete(&at(""), 404).await;
        app.post(&at("/messages"), json!({"kind":"text","text":"hi"}), 404)
            .await;
    }
    // Everybody may control and invite, but only the host may do the rest.
    bo.post(&at("/link"), json!({}), 403).await;
    bo.delete(&at(""), 403).await;
    bo.delete(&at(&format!("/members/{}", anna.id)), 403).await;

    // Who wants no invitations is not named, and gets none.
    let names = async || bo.api.get(&at("/people?q=CLE")).await["people"].clone();
    assert_eq!(names().await[0]["name"], "cleo");
    let no = json!({"invitations":false});
    cleo.api
        .request(Method::PUT, "/v1/account/rooms", Some(&no), 200)
        .await;
    assert_eq!(names().await, json!([]));
    bo.post(&at("/members"), json!({"account_ids":[cleo.id]}), 200)
        .await;
    cleo.post(&at("/join"), json!({}), 404).await;

    // A link: a new one ends the old one, and wrong ones are limited.
    let old = anna.post(&at("/link"), json!({}), 200).await;
    let link = anna.post(&at("/link"), json!({}), 200).await;
    cleo.post("/v1/rooms/join", old, 404).await;
    let stored: Vec<u8> = sqlx::query_scalar("SELECT link_hash FROM rooms")
        .fetch_one(&house.db)
        .await
        .unwrap();
    assert_ne!(stored, text(&link["link"]).as_bytes());
    cleo.post("/v1/rooms/join", link.clone(), 200).await;
    for _ in 0..12 {
        boss.api
            .send_status(
                Method::POST,
                "/v1/rooms/join",
                Some(&json!({"link":"wrong"})),
            )
            .await;
    }
    boss.post("/v1/rooms/join", json!({"link":"wrong"}), 429)
        .await;

    // Removed is removed, until a new invitation.
    anna.delete(&at(&format!("/members/{}", cleo.id)), 200)
        .await;
    assert_eq!(cleo.event("room_ended").await["reason"], "removed");
    assert_eq!(cleo.room().await, Value::Null);
    let refused = cleo.post("/v1/rooms/join", link.clone(), 404).await;
    assert_eq!(refused["code"], "room_ended");
    cleo.post(&at("/join"), json!({}), 404).await;
    let yes = json!({"invitations":true});
    cleo.api
        .request(Method::PUT, "/v1/account/rooms", Some(&yes), 200)
        .await;
    // Only the host takes back whom the host removed.
    assert_eq!(names().await, json!([]));
    bo.post(&at("/members"), json!({"account_ids":[cleo.id]}), 200)
        .await;
    cleo.post(&at("/join"), json!({}), 404).await;
    let shown = anna.api.get(&at("/people?q=cle")).await;
    assert_eq!(shown["people"][0]["id"], json!(cleo.id));
    anna.post(&at("/members"), json!({"account_ids":[cleo.id]}), 200)
        .await;
    cleo.post(&at("/join"), json!({}), 200).await;

    // Two devices of one account start a room at once.
    for _ in 0..5 {
        let empty = json!({});
        let start = || {
            boss.api
                .send_status(Method::POST, "/v1/rooms", Some(&empty))
        };
        let (a, b) = tokio::join!(start(), start());
        assert!([a, b].contains(&200), "{a} {b}");
        assert!([a, b].iter().all(|s| [200, 409].contains(s)), "{a} {b}");
    }
    boss.post(
        &format!("/v1/rooms/{}/leave", text(&boss.room().await["id"])),
        json!({}),
        204,
    )
    .await;
    assert_eq!(boss.room().await, Value::Null);

    // A disabled account is out at once, and the longest member is host.
    sqlx::query("UPDATE accounts SET disabled=true WHERE id=$1")
        .bind(anna.id)
        .execute(&house.db)
        .await
        .unwrap();
    let heir = json!(bo.id);
    let next = bo
        .event_where("room", |e| e["room"]["host_id"] == heir)
        .await;
    assert_eq!(next["room"]["members"].as_array().unwrap().len(), 2);
    // A deleted account leaves the room to the others.
    sqlx::query("DELETE FROM accounts WHERE id=$1")
        .bind(anna.id)
        .execute(&house.db)
        .await
        .unwrap();
    assert_eq!(cleo.room().await["host_id"], json!(bo.id));

    // A deleted title leaves the queue.
    let entry = cleo.room().await["state"]["entry"].clone();
    let gone = sqlx::query("DELETE FROM entities WHERE id=md5('one')::uuid")
        .execute(&house.db)
        .await
        .unwrap();
    assert_eq!(gone.rows_affected(), 1);
    let seen = cleo.room().await;
    assert_ne!(
        seen["state"]["entry"], entry,
        "a deleted title takes its entry along"
    );
    assert_eq!(seen["item_count"], json!(0));

    bo.delete(&at(""), 204).await;
    let ended = cleo.event("room_ended").await;
    assert_eq!(
        (&ended["room_id"], &ended["reason"]),
        (&json!(room), &json!("ended"))
    );
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM room_messages WHERE room_id=$1::uuid")
        .bind(&room)
        .fetch_one(&house.db)
        .await
        .unwrap();
    assert_eq!(left, 0, "the chat is not kept");
}

/// An editor who moves a file to another number moves the episode in a queue.
#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn a_moved_episode_stays_in_the_queue() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let scratch = tempfile::tempdir().unwrap();
    let season = scratch.path().join("Night Harbour (2020)/Season 01");
    std::fs::create_dir_all(&season).unwrap();
    for number in [1, 2] {
        let name = format!("Night Harbour (2020) - S01E0{number}.mkv");
        let args = "-f lavfi -i testsrc=size=64x64:rate=25 -t 1 -c:v mpeg4";
        let args: Vec<&str> = args.split(' ').collect();
        ffmpeg(&args, &season.join(name)).await;
    }
    let root = scratch.path().to_str().unwrap();
    service.json(&["library", "add", "shows", "tv", root]).await;
    service
        .json(&["library", "scan", "shows", "--probe-limit", "0"])
        .await;
    service
        .json(&["library", "probe", "shows", "--limit", "10"])
        .await;
    let boss = service.create_account("boss", true).await;
    service.cli(&["user", "grant", "boss", "shows"]).await;
    let server = service.start("serve").await;
    let boss = App::open(&service, &server, &boss).await;
    let (episode, file, season): (Uuid, Uuid, Uuid) = sqlx::query_as(
        "SELECT e.id,ef.file_id,e.parent_id FROM entities e
         JOIN entity_specs t ON t.kind='episode' AND t.id=e.id JOIN entity_files ef ON ef.entity_id=e.id
         WHERE t.episode_number=2",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let started = boss
        .post("/v1/rooms", json!({"item_ids":[episode]}), 200)
        .await;
    let queued = async || -> (Uuid, i32) {
        sqlx::query_as(
            "SELECT i.id,t.episode_number FROM room_items i JOIN entity_specs t ON t.kind='episode' AND t.id=i.entity_id",
        )
        .fetch_one(&db)
        .await
        .unwrap()
    };
    let (entry, number) = queued().await;
    assert_eq!(
        (json!(entry), number),
        (started["state"]["entry"].clone(), 2)
    );
    let path = format!("/v1/admin/seasons/{season}/numbering");
    let to = json!({"files":[{"file_id":file,"season":1,"episodes":[5]}]});
    boss.post(&path, to, 200).await;
    assert_eq!(queued().await, (entry, 5));
    assert_eq!(boss.room().await["state"]["locked"], Value::Null);
    boss.post(&format!("{path}/undo"), json!({}), 200).await;
    assert_eq!(queued().await, (entry, 2));
}

/// What an app sends while its room ends finds no room, and is no fault of the
/// server. The same for one who left.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_room_that_ends_meanwhile_is_not_written_to() {
    let house = house().await;
    let server = house.service.start("serve").await;
    let anna = &mut App::open(&house.service, &server, &house.anna).await;
    let bo = &mut App::open(&house.service, &server, &house.bo).await;
    let room = party(anna, &mut [bo], &["one"]).await;
    let entry = anna.room().await["state"]["entry"].clone();
    let output = format!("/v1/rooms/{room}/output");
    let messages = format!("/v1/rooms/{room}/messages");
    let say = json!({"kind":"text","text":"hi"});
    let said = |delay: i32| {
        json!({"device_id":"app","entry":entry,"ready":true,"place_ms":0,
            "at":chrono::Utc::now().timestamp_millis(),"delay_ms":delay})
    };
    bo.post(&format!("/v1/rooms/{room}/leave"), json!({}), 204)
        .await;
    let gone = bo
        .api
        .request(Method::PUT, &output, Some(&said(40)), 404)
        .await;
    assert_eq!(gone["code"], "room_ended");

    // The room is gone, but not yet for others, when both requests look.
    let mut end = house.db.begin().await.unwrap();
    sqlx::query("DELETE FROM rooms WHERE id=$1::uuid")
        .bind(&room)
        .execute(&mut *end)
        .await
        .unwrap();
    let report = said(80);
    let (delay, message, ()) = tokio::join!(
        anna.api.request(Method::PUT, &output, Some(&report), 404),
        anna.api.request(Method::POST, &messages, Some(&say), 404),
        async {
            eventually("both requests wait for the end", async || {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE datname=current_database() AND wait_event_type='Lock'",
                )
                .fetch_one(&house.db)
                .await
                .unwrap();
                (waiting == 2).then_some(())
            })
            .await;
            end.commit().await.unwrap();
        }
    );
    assert_eq!(delay["code"], "room_ended");
    assert_eq!(message["code"], "room_ended");
    server.stop().await;
}
