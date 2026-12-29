use std::fs;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::play_tracks::ffmpeg;
use super::profile::ops::{event, socket};
use super::support::{Api, Postgres, Service, eventually};

const SESSIONS: &str = "/v1/admin/playback";

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn administrator_playback_control() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner_login = service.create_account("owner", true).await;
    let viewer_login = service.create_account("viewer", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner_login).await;
    // Two devices of one account.
    let tv = Api::login(&service, &server, &viewer_login).await;
    let phone = Api::login(&service, &server, &viewer_login).await;

    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().canonicalize().unwrap().join("Films");
    fs::create_dir(&folder).unwrap();
    for name in ["Feature (2024).mp4", "Other (2025).mp4"] {
        ffmpeg(
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x120:rate=12",
                "-t",
                "2",
                "-c:v",
                "libx264",
            ],
            &folder.join(name),
        )
        .await;
    }
    let library = owner
        .request(
            Method::POST,
            "/v1/admin/libraries",
            Some(&json!({"name":"films","kind":"movies",
                "paths":[{"storage":"local","path":folder}]})),
            201,
        )
        .await["id"]
        .take();
    let library = library.as_str().unwrap();
    let users = owner.get("/v1/admin/users").await;
    let viewer = users
        .as_array()
        .unwrap()
        .iter()
        .find(|user| user["username"] == "viewer")
        .unwrap()["id"]
        .as_str()
        .unwrap();
    owner
        .request(
            Method::PATCH,
            &format!("/v1/admin/users/{viewer}"),
            Some(&json!({"library_ids":[library]})),
            204,
        )
        .await;
    let worker = service.start("worker").await;
    let scans = format!("/v1/admin/libraries/{library}/scans");
    owner
        .request(Method::POST, &scans, Some(&json!({})), 202)
        .await;
    let (feature, film) = title(&tv, "Feature").await;
    let (other, second) = title(&tv, "Other").await;

    let mut tv_events = socket(&tv).await;
    let mut phone_events = socket(&phone).await;
    let mut owner_events = socket(&owner).await;
    for events in [&mut tv_events, &mut phone_events, &mut owner_events] {
        event(events, "players").await;
    }
    for idle in [&phone, &owner] {
        report(idle, json!({"volume":1.0})).await;
    }

    let playing = json!({"item":feature,"position_ms":0,"paused":false,"volume":1.0});
    let session = play(&tv, &film).await;
    let commands = format!("{SESSIONS}/{session}/commands");
    // Not connected yet.
    assert_eq!(row(&owner, &session).await["player"], Value::Null);
    let pause = json!({"command":"pause"});
    let refused = owner
        .request(Method::POST, &commands, Some(&pause), 409)
        .await;
    assert_eq!(refused["code"], "player_unreachable");
    // With nothing open there is nothing to show, until the player says more.
    report(&tv, json!({"volume":1.0})).await;
    assert_eq!(owner.get(SESSIONS).await, json!([]));
    report(&tv, playing.clone()).await;
    assert_eq!(
        row(&owner, &session).await["player"],
        json!({"paused":false})
    );

    for bad in [
        json!({"command":"stop"}),
        json!({"command":"pause","text":"no"}),
        json!({"command":"message"}),
        json!({"command":"message","text":" \n "}),
        json!({"command":"message","text":"a\tb"}),
        json!({"command":"message","text":"x".repeat(301)}),
    ] {
        let refused = owner
            .request(Method::POST, &commands, Some(&bad), 400)
            .await;
        assert_eq!(refused["code"], "invalid_input", "{bad}");
    }
    tv.request(Method::POST, &commands, Some(&pause), 403).await;
    let unknown = format!("{SESSIONS}/{}/commands", uuid::Uuid::new_v4());
    owner
        .request(Method::POST, &unknown, Some(&pause), 404)
        .await;

    owner
        .request(Method::POST, &commands, Some(&pause), 202)
        .await;
    assert_eq!(
        event(&mut tv_events, "command").await,
        json!({"type":"command","command":"pause"})
    );
    owner
        .request(
            Method::POST,
            &commands,
            Some(&json!({"command":"play"})),
            202,
        )
        .await;
    assert_eq!(event(&mut tv_events, "command").await["command"], "play");
    let long = format!("  Dinner\n{}  ", "å".repeat(293));
    let body = json!({"command":"message","text":long});
    owner
        .request(Method::POST, &commands, Some(&body), 202)
        .await;
    assert_eq!(
        event(&mut tv_events, "command").await,
        json!({"type":"command","command":"message","text":long.trim(),"from":"owner"})
    );
    // The first command that any other socket sees is its own.
    only_own_command(&tv, &phone, &mut phone_events).await;
    only_own_command(&owner, &owner, &mut owner_events).await;

    // The account's own route does not send messages.
    let id = own_player(&tv).await;
    let status = phone
        .send_status(
            Method::POST,
            &format!("/v1/players/{id}/commands"),
            Some(&body),
        )
        .await;
    assert_eq!(status, 400);
    audited(&db).await;

    // A session of another title than the player has open: no stop.
    let leftover = play(&tv, &second).await;
    end(&owner, &leftover).await;
    owner
        .request(
            Method::POST,
            &format!("{SESSIONS}/{leftover}/commands"),
            Some(&pause),
            404,
        )
        .await;
    only_own_command(&phone, &tv, &mut tv_events).await;
    end(&owner, &session).await;
    assert_eq!(
        event(&mut tv_events, "command").await,
        json!({"type":"command","command":"stop"})
    );

    // A closed event stream takes the player away.
    report(&tv, json!({"item":other,"paused":true,"volume":1.0})).await;
    let session = play(&tv, &second).await;
    assert_eq!(
        row(&owner, &session).await["player"],
        json!({"paused":true})
    );
    drop(tv_events);
    eventually("player gone", async || {
        (row(&owner, &session).await["player"] == Value::Null).then_some(())
    })
    .await;
    let commands = format!("{SESSIONS}/{session}/commands");
    let refused = owner
        .request(Method::POST, &commands, Some(&pause), 409)
        .await;
    assert_eq!(refused["code"], "player_unreachable");
    end(&owner, &session).await;
    ended_playbacks(&owner, &tv, &db, [&film, &second]).await;
    worker.stop().await;
    server.stop().await;
}

/// A client hears of each playback that it did not end itself.
async fn ended_playbacks(owner: &Api<'_>, tv: &Api<'_>, db: &PgPool, files: [&str; 2]) {
    let mut events = socket(tv).await;
    let connected = event(&mut events, "resync").await;
    assert_eq!(connected["reason"], "connected");
    let tells = connected["tells"].as_array().unwrap();
    assert!(tells.contains(&json!("playback_ended")));
    // The socket reads the profile revision and open playbacks in the same
    // sample. Wait for a sample after the play began, even on a busy server.
    async fn seen(db: &PgPool, events: &mut reqwest::Upgraded, playback: &str) {
        let revision: String = sqlx::query_scalar(
            "UPDATE accounts SET profile_revision=profile_revision+1
             WHERE id=(SELECT account_id FROM playbacks WHERE id=$1::uuid)
             RETURNING profile_revision::text",
        )
        .bind(playback)
        .fetch_one(db)
        .await
        .unwrap();
        while event(events, "profile").await["edit_revision"] != revision {}
    }
    let ended =
        |id: &str, why: &str| json!({"type":"playback_ended","playback_id":id,"reason":why});

    let stopped = play(tv, files[0]).await;
    seen(db, &mut events, &stopped).await;
    end(owner, &stopped).await;
    assert_eq!(
        event(&mut events, "playback_ended").await,
        ended(&stopped, "stopped")
    );

    // Its own end is no news. A row that something else deletes is.
    let own = play(tv, files[0]).await;
    let withdrawn = play(tv, files[1]).await;
    seen(db, &mut events, &withdrawn).await;
    tv.request(Method::DELETE, &format!("/v1/playback/{own}"), None, 204)
        .await;
    sqlx::query("DELETE FROM playbacks WHERE id=$1::uuid")
        .bind(&withdrawn)
        .execute(db)
        .await
        .unwrap();
    assert_eq!(
        event(&mut events, "playback_ended").await,
        ended(&withdrawn, "revoked")
    );

    // A library that the account may no longer open ends its playbacks.
    let closed = play(tv, files[0]).await;
    seen(db, &mut events, &closed).await;
    let access: Vec<(uuid::Uuid, uuid::Uuid)> = sqlx::query_as(
        "DELETE FROM library_access g USING playbacks p
         WHERE p.id=$1::uuid AND g.account_id=p.account_id RETURNING g.account_id,g.library_id",
    )
    .bind(&closed)
    .fetch_all(db)
    .await
    .unwrap();
    assert_eq!(
        event(&mut events, "playback_ended").await,
        ended(&closed, "revoked")
    );
    for (account, library) in access {
        sqlx::query("INSERT INTO library_access(account_id,library_id) VALUES($1,$2)")
            .bind(account)
            .bind(library)
            .execute(db)
            .await
            .unwrap();
    }

    // A film that is paused for longer than the server allows. One that was
    // paused for less goes on.
    let long = play(tv, files[0]).await;
    let short = play(tv, files[1]).await;
    seen(db, &mut events, &short).await;
    sqlx::query(
        "UPDATE playbacks SET paused=true,heard_at=clock_timestamp(),
             paused_at=now()-CASE WHEN id=$1::uuid THEN interval '6 minutes' ELSE interval '4 minutes' END
         WHERE id IN ($1::uuid,$2::uuid)",
    )
    .bind(&long)
    .bind(&short)
    .execute(db)
    .await
    .unwrap();
    let limits = json!({"outside":{"max_streams":null,"max_video_height":null,"max_video_kbps":null,
        "max_music_kbps":null},"pause_minutes":5});
    owner
        .request(Method::PUT, "/v1/admin/stream-limits", Some(&limits), 200)
        .await;
    assert_eq!(
        event(&mut events, "playback_ended").await,
        ended(&long, "paused_too_long")
    );
    let check = |id: &str| format!("/v1/playback/{id}");
    tv.request(Method::GET, &check(&long), None, 404).await;
    tv.request(Method::GET, &check(&short), None, 204).await;
    tv.request(Method::DELETE, &check(&short), None, 204).await;

    // The end of the sign-in is told before the socket closes.
    let last = play(tv, files[0]).await;
    seen(db, &mut events, &last).await;
    sqlx::query(
        "UPDATE account_sessions SET revoked_at=now()
         WHERE id=(SELECT account_session_id FROM playbacks WHERE id=$1::uuid)",
    )
    .bind(&last)
    .execute(db)
    .await
    .unwrap();
    // The withdrawn one is still in memory, and is not told of twice.
    assert_eq!(
        event(&mut events, "playback_ended").await,
        ended(&last, "revoked")
    );
}

/// The title's ID and its file, once the scan shows it.
async fn title(api: &Api<'_>, name: &str) -> (String, String) {
    let query = format!("/v1/items?q={name}");
    let item = eventually("title visible", async || {
        api.get(&query).await[0]["id"].as_str().map(str::to_owned)
    })
    .await;
    let detail = api.get(&format!("/v1/items/{item}")).await;
    let file = detail["sources"][0]["id"].as_str().unwrap().to_owned();
    (item, file)
}

async fn play(api: &Api<'_>, file: &str) -> String {
    let body = json!({"containers":["mp4"],"video_codecs":["h264"]});
    api.request(
        Method::POST,
        &format!("/v1/files/{file}/playback"),
        Some(&body),
        201,
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn end(owner: &Api<'_>, session: &str) {
    owner
        .request(Method::DELETE, &format!("{SESSIONS}/{session}"), None, 204)
        .await;
}

async fn row(owner: &Api<'_>, session: &str) -> Value {
    owner
        .get(SESSIONS)
        .await
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == session)
        .expect("playback session")
        .clone()
}

async fn report(api: &Api<'_>, body: Value) {
    api.request(Method::PUT, "/v1/players/current", Some(&body), 204)
        .await;
}

async fn own_player(api: &Api<'_>) -> String {
    api.get("/v1/players").await["players"]
        .as_array()
        .unwrap()
        .iter()
        .find(|player| player["this"] == true)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Send `next` to a player and require it to be the first command it receives.
async fn only_own_command(from: &Api<'_>, to: &Api<'_>, events: &mut reqwest::Upgraded) {
    let path = format!("/v1/players/{}/commands", own_player(to).await);
    from.request(Method::POST, &path, Some(&json!({"command":"next"})), 202)
        .await;
    assert_eq!(event(events, "command").await["command"], "next");
}

async fn audited(db: &PgPool) {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT action,object_key FROM audit_log WHERE action LIKE 'playback.%' ORDER BY action",
    )
    .fetch_all(db)
    .await
    .unwrap();
    let expected = ["playback.messaged", "playback.paused", "playback.resumed"];
    assert_eq!(rows.iter().map(|row| &row.0).collect::<Vec<_>>(), expected);
    for (action, subject) in rows {
        assert_eq!(subject, "viewer: Feature", "{action}");
    }
}
