//! What a client asks for and reports over its open WebSocket.
use chrono::{TimeDelta, Utc};
use tokio::io::AsyncWriteExt;

use super::ops::{event, socket};
use super::*;

async fn say(socket: &mut reqwest::Upgraded, message: Value) {
    let text = message.to_string();
    let mut frame = vec![0x81];
    if text.len() < 126 {
        frame.push(0x80 | text.len() as u8);
    } else {
        frame.push(0x80 | 126);
        frame.extend((text.len() as u16).to_be_bytes());
    }
    // A mask of zeros leaves the text as it is.
    frame.extend([0; 4]);
    frame.extend(text.as_bytes());
    socket.write_all(&frame).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_open_socket_takes_reports_and_tells_what_changed() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let ids = catalog(&db, root.path()).await;
    let song = ids.id("music_track");
    let file = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO library_files(id,library_path_id,path,size_bytes,modified_at,class,content_stamp,library_id,status,probed_at,duration_ms)
         SELECT $2,id,'song.mp3',100,now(),'primary','synthetic',library_id,'ok',now(),200000
         FROM library_paths WHERE library_id=$1",
    )
    .bind(ids.id("music"))
    .bind(file)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO entity_files(entity_id,file_id,part_number,library_id) SELECT id,$2,1,library_id FROM entities WHERE id=$1")
        .bind(song)
        .bind(file)
        .execute(&db)
        .await
        .unwrap();
    let owner = service.create_account(ALICE, true).await;
    grant(&service, ALICE, "music", true).await;
    let reader = service.account("reader", "music").await;
    let server = service.start("serve").await;
    let alice = Api::login(&service, &server, &owner).await;
    let reader = Api::login(&service, &server, &reader).await;

    // The first socket starts the listener of the server. That tells the open
    // sockets to read everything again, at a time that nobody knows.
    let first = socket(&reader).await;
    for _ in 0..100 {
        let listens: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM pg_stat_activity
             WHERE datname=current_database() AND state='idle' AND query LIKE 'LISTEN%heya_live%')",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        if listens {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    drop(first);

    let mut line = socket(&alice).await;
    let tells = event(&mut line, "resync").await["tells"].take();
    for name in ["look", "tell", "changed"] {
        assert!(rows(&tells).contains(&json!(name)), "{tells}");
    }

    // One message carries the player and the play. It changes the same as PUT.
    let play = Uuid::now_v7();
    let started = Utc::now() - TimeDelta::seconds(180);
    let listen = |seconds: i64| {
        json!({"path":"/v1/listens","body":{"listens":[{
            "id":play,"item_id":song,"file_id":file,"started_at":started,
            "observed_at":started+TimeDelta::seconds(seconds),
            "position_ms":seconds*1000,"listened_ms":seconds*1000,
        }]}})
    };
    let playing = json!({"path":"/v1/players/current","body":{
        "item":song,"position_ms":150_000,"duration_ms":200_000,"volume":0.5,
    }});
    say(
        &mut line,
        json!({"type":"tell","id":1,"calls":[playing,listen(150)]}),
    )
    .await;
    let told = event(&mut line, "told").await;
    assert_eq!(told["id"], 1);
    assert_eq!(told["answers"][0], json!({"status":204}));
    assert_eq!(
        told["answers"][1],
        json!({"status":200,"value":{"results":[{"id":play,"accepted":true}]}})
    );
    let players = alice.get("/v1/players").await;
    assert_eq!(players["players"][0]["item"], json!(song));

    // The same again and an older report that comes late change nothing.
    let kept = "SELECT played_ms,last_position_ms,completed FROM play_events";
    let before: Vec<(i64, i64, bool)> = sqlx::query_as(kept).fetch_all(&db).await.unwrap();
    assert_eq!(before, [(150_000, 150_000, true)]);
    say(
        &mut line,
        json!({"type":"tell","id":2,"calls":[
            listen(150),listen(40),{"path":"/v1/admin/users","body":{}},
        ]}),
    )
    .await;
    let told = event(&mut line, "told").await;
    let status = |at: usize| told["answers"][at]["status"].as_u64().unwrap();
    assert_eq!([status(0), status(1), status(2)], [200, 200, 404]);
    let after: Vec<(i64, i64, bool)> = sqlx::query_as(kept).fetch_all(&db).await.unwrap();
    assert_eq!(after, before);

    // A page is told at once, and only of what may be looked at.
    say(&mut line, json!({"type":"unknown to this server"})).await;
    say(
        &mut line,
        json!({"type":"look","at":["/v1/admin/users","/v1/admin/queues"]}),
    )
    .await;
    assert_eq!(
        event(&mut line, "state").await,
        json!({"type":"state","of":"/v1/admin/users","status":404})
    );
    let queues = event(&mut line, "state").await;
    assert_eq!(queues["of"], "/v1/admin/queues");
    assert_eq!(queues["status"], 200);
    assert!(!queues["value"].is_null());

    // A scan changes more titles than the messages can name. Only the lists
    // are read again then.
    sqlx::query(
        "INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title)
         SELECT $1,'many '||n,'artist','many '||n,'many '||n,'many '||n FROM generate_series(1,100) n",
    )
    .bind(ids.id("music"))
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(
        event(&mut line, "resync").await,
        json!({"type":"resync","reason":"gap","only":["catalog"]})
    );

    // What an administrator changes reaches the others, but no reader.
    let mut others = socket(&reader).await;
    event(&mut others, "resync").await;
    say(
        &mut others,
        json!({"type":"look","at":["/v1/admin/queues"]}),
    )
    .await;
    assert_eq!(
        event(&mut others, "state").await,
        json!({"type":"state","of":"/v1/admin/queues","status":403})
    );
    alice
        .request(
            Method::PUT,
            "/v1/admin/log-level",
            Some(&json!({"level":"debug"})),
            200,
        )
        .await;
    assert_eq!(
        event(&mut line, "changed").await["of"],
        json!(["/v1/admin/log-level"])
    );
    server.stop().await;
}

/// Wait until the server hears what other processes tell.
async fn hears(db: &PgPool) {
    for _ in 0..100 {
        let listens: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM pg_stat_activity
             WHERE datname=current_database() AND state='idle' AND query LIKE 'LISTEN%heya_changed%')",
        )
        .fetch_one(db)
        .await
        .unwrap();
        if listens {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the server does not listen");
}

/// The marks of a new connection.
async fn marks(api: &Api<'_>) -> Value {
    let mut line = socket(api).await;
    let first = event(&mut line, "resync").await;
    assert_eq!(first["reason"], "connected");
    first["marks"].clone()
}

/// The names of the marks that differ.
fn moved(before: &Value, after: &Value) -> Vec<String> {
    let (before, after) = (before.as_object().unwrap(), after.as_object().unwrap());
    assert!(before.keys().eq(after.keys()), "{before:?} {after:?}");
    let mut names: Vec<_> = before.keys().cloned().collect();
    // The server starts jobs by itself.
    names.retain(|name| name != "jobs" && before[name] != after[name]);
    names
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn marks_tell_a_client_what_it_missed() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let ids = catalog(&db, root.path()).await;
    let owner = service.create_account(ALICE, true).await;
    grant(&service, ALICE, "music", true).await;
    let reader = service.account("reader", "music").await;
    let server = service.start("serve").await;
    let alice = Api::login(&service, &server, &owner).await;
    let phone = Api::login(&service, &server, &reader).await;
    let desk = Api::login(&service, &server, &reader).await;
    drop(socket(&phone).await);
    hears(&db).await;

    // Nothing happened, so nothing differs. A reader has no marks of the
    // administration.
    let (reads, manages) = (marks(&phone).await, marks(&alice).await);
    let names = |marks: &Value| {
        marks
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&reads),
        ["catalog", "own", "podcasts", "profile", "rooms"]
    );
    assert_eq!(names(&manages).len(), 7);
    assert_eq!(moved(&reads, &marks(&phone).await), [""; 0]);
    assert_eq!(moved(&manages, &marks(&alice).await), [""; 0]);

    // A change of the own account reaches its other device, with a mark after it.
    let mut line = socket(&phone).await;
    let mut admins = socket(&alice).await;
    event(&mut line, "resync").await;
    event(&mut admins, "resync").await;
    desk.request(
        Method::POST,
        "/v1/account/tokens",
        Some(&json!({"name":"kitchen"})),
        201,
    )
    .await;
    assert_eq!(
        event(&mut line, "changed").await,
        json!({"type":"changed","of":["/v1/account/tokens"]})
    );
    let after = event(&mut line, "marks").await["marks"].take();
    assert_eq!(moved(&reads, &after), ["own"]);
    assert_eq!(moved(&after, &marks(&phone).await), [""; 0]);

    // A new sign-in changes a list of the account and one of the administration.
    // The first shows also that the token was not told to the administrator.
    Api::login(&service, &server, &reader).await;
    assert_eq!(
        event(&mut line, "changed").await["of"],
        json!(["/v1/sessions"])
    );
    assert_eq!(
        event(&mut admins, "changed").await["of"],
        json!(["/v1/admin/sessions"])
    );

    // Without a connection, the marks show it later, also after a restart.
    drop((line, admins));
    let (reads, manages) = (marks(&phone).await, marks(&alice).await);
    alice
        .request(
            Method::PUT,
            "/v1/admin/log-level",
            Some(&json!({"level":"debug"})),
            200,
        )
        .await;
    sqlx::query(
        "INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title)
         VALUES($1,'new','artist','new','new','new')",
    )
    .bind(ids.id("music"))
    .execute(&db)
    .await
    .unwrap();
    let tokens = [&alice, &phone].map(|api| api.session_token().to_owned());
    server.stop().await;
    let server = service.start("serve").await;
    let [alice, phone] = tokens.map(|token| Api::bearer(&service, &server, &token));
    assert_eq!(moved(&reads, &marks(&phone).await), ["catalog"]);
    assert_eq!(moved(&manages, &marks(&alice).await), ["admin", "catalog"]);

    // With an invitation the marks of the rooms are never the same.
    let quiet = marks(&phone).await;
    let mut line = socket(&phone).await;
    event(&mut line, "resync").await;
    let guest = phone.get("/v1/sessions/current").await["id"].take();
    let room = alice
        .request(Method::POST, "/v1/rooms", Some(&json!({})), 200)
        .await;
    alice
        .request(
            Method::POST,
            &format!("/v1/rooms/{}/members", room["id"].as_str().unwrap()),
            Some(&json!({"account_ids":[guest]})),
            200,
        )
        .await;
    event(&mut line, "room_invitation").await;
    let invited = event(&mut line, "marks").await["marks"].take();
    assert_eq!(moved(&quiet, &invited), ["rooms"]);
    drop(line);
    let first = marks(&phone).await;
    assert_eq!(moved(&invited, &first), ["rooms"]);
    assert_eq!(moved(&first, &marks(&phone).await), ["rooms"]);

    // The command line is another process, and its changes are told as well.
    let mut admins = socket(&alice).await;
    event(&mut admins, "resync").await;
    hears(&db).await;
    service.create_account("guest", false).await;
    assert_eq!(
        event(&mut admins, "changed").await["of"],
        json!(["/v1/admin"])
    );
    server.stop().await;
}
