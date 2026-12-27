//! What an account may do, per route family.

use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    play_audio::album,
    support::{Api, Postgres, Service},
};

fn text(value: &Value) -> &str {
    value.as_str().expect("string")
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_account_with_all_libraries_gets_new_ones() {
    let pg = Postgres::start().await;
    let (url, _) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner).await;
    let viewer = Api::login(&service, &server, &viewer).await;
    let id = text(&viewer.get("/v1/sessions/current").await["id"]).to_owned();
    let path = format!("/v1/admin/users/{id}");
    let folders = tempfile::tempdir().unwrap();
    let add = async |name: &str| {
        let folder = folders.path().join(name);
        std::fs::create_dir(&folder).unwrap();
        service
            .cli(&["library", "add", name, "movies", folder.to_str().unwrap()])
            .await;
    };
    let names = async || {
        let rows = viewer.get("/v1/libraries").await;
        let mut names: Vec<String> = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|row| text(&row["name"]).to_owned())
            .collect();
        names.sort();
        names
    };
    add("one").await;

    let both = json!({"all_libraries":true,"library_ids":[]});
    owner.request(Method::PATCH, &path, Some(&both), 400).await;
    let all = json!({"all_libraries":true});
    owner.request(Method::PATCH, &path, Some(&all), 204).await;
    assert_eq!(names().await, ["one"]);
    add("two").await;
    assert_eq!(names().await, ["one", "two"]);

    // Taking one away ends it: later libraries stay out.
    service.cli(&["user", "revoke", "viewer", "one"]).await;
    add("three").await;
    assert_eq!(names().await, ["two"]);
    let users = owner.get("/v1/admin/users").await;
    let row = users.as_array().unwrap();
    let row = row.iter().find(|row| row["username"] == "viewer").unwrap();
    assert_eq!(row["all_libraries"], false);
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn streaming_limits_are_enforced() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let folder = tempfile::tempdir().unwrap();
    album(folder.path()).await;
    let path = folder.path().to_str().unwrap().to_owned();
    service
        .cli(&["library", "add", "music", "music", &path])
        .await;
    service.cli(&["library", "scan", "music"]).await;
    service.cli(&["user", "grant", "viewer", "music"]).await;
    let server = service.start("serve").await;
    let (administrator, credentials) = (owner, viewer);
    let owner = Api::login(&service, &server, &administrator).await;
    let phone = Api::login(&service, &server, &credentials).await;
    let desk = Api::login(&service, &server, &credentials).await;
    let account = text(&phone.get("/v1/sessions/current").await["id"]).to_owned();
    let user = format!("/v1/admin/users/{account}");
    let file: Uuid = sqlx::query_scalar(
        "SELECT f.id FROM library_files f JOIN entity_files l ON l.file_id=f.id
         JOIN entities e ON e.id=l.entity_id AND e.kind='track'
         WHERE f.status='ok' AND f.class='primary' ORDER BY f.path LIMIT 1",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let ticket = format!("/v1/files/{file}/ticket");
    let content = format!("/v1/files/{file}/content");
    let limits = |music: Option<i32>, streams: Option<i32>| {
        json!({"streaming":{"max_video_height":null,"max_video_kbps":null,
            "max_music_kbps":music,"may_convert_video":true,"max_streams":streams}})
    };

    let one = limits(None, Some(1));
    owner.request(Method::PATCH, &user, Some(&one), 204).await;
    phone.request(Method::POST, &ticket, None, 200).await;
    // The same sign-in never counts against itself.
    phone.request(Method::POST, &ticket, None, 200).await;
    let refused = desk.request(Method::POST, &ticket, None, 409).await;
    assert_eq!(refused["code"], "stream_limit");

    // A stricter limit ends what runs; the original is then over it.
    let low = limits(Some(128), Some(1));
    owner.request(Method::PATCH, &user, Some(&low), 204).await;
    let open: i64 = sqlx::query_scalar("SELECT count(*) FROM playback_sessions")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(open, 0);
    sqlx::query("UPDATE file_streams SET bitrate_bps=900000 WHERE file_id=$1 AND kind='audio'")
        .bind(file)
        .execute(&db)
        .await
        .unwrap();
    let refused = phone.request(Method::POST, &ticket, None, 403).await;
    assert_eq!(refused["code"], "quality_not_allowed");
    assert_eq!(phone.send_status(Method::GET, &content, None).await, 403);

    // A player of whole files gets a smaller copy, and its ticket opens only that.
    let track: Uuid = sqlx::query_scalar("SELECT entity_id FROM entity_files WHERE file_id=$1")
        .bind(file)
        .fetch_one(&db)
        .await
        .unwrap();
    // A song that a browser cannot read is no way around the limit, even when
    // the original would be within it.
    for bits in [900_000, 64_000] {
        sqlx::query("UPDATE file_streams SET bitrate_bps=$2 WHERE file_id=$1 AND kind='audio'")
            .bind(file)
            .bind(bits)
            .execute(&db)
            .await
            .unwrap();
        let body = json!({"item":track,"intent":"start","profile":{"preset":"portable",
            "hls":false,"containers":["mp4"],"audio_codecs":["aac"]}});
        let play = phone
            .request(Method::POST, "/v1/play/audio", Some(&body), 201)
            .await;
        assert_eq!(play["quality"]["delivered"]["bit_rate"], 128_000);
    }
    sqlx::query("UPDATE file_streams SET bitrate_bps=900000 WHERE file_id=$1 AND kind='audio'")
        .bind(file)
        .execute(&db)
        .await
        .unwrap();
    let body = json!({"item":track,"intent":"start","profile":{"preset":"native",
        "max_channels":32,"max_opus_channels":2,"hls":false,"exclusive":false}});
    let play = phone
        .request(Method::POST, "/v1/play/audio", Some(&body), 201)
        .await;
    let playback = text(&play["playback"]["id"]).to_owned();
    let copy = text(&play["playback"]["url"]).to_owned();
    assert!(copy.contains("/audio.m4a?ticket="), "{copy}");
    let token = copy.split_once("?ticket=").unwrap().1;
    let closed = [
        format!("{content}?ticket={token}"),
        format!("/v1/playback/{playback}/index.m3u8?ticket={token}"),
        format!("/v1/playback/{playback}/0.ts?ticket={token}"),
        format!("/v1/playback/{playback}/stream.mp4?ticket={token}"),
    ];
    for path in &closed {
        assert_eq!(
            phone.send_status(Method::GET, path, None).await,
            404,
            "{path}"
        );
    }
    assert_eq!(phone.send_status(Method::GET, &copy, None).await, 200);
    // After a restart the session is gone from memory and stays closed.
    server.stop().await;
    let server = service.start("serve").await;
    let phone = Api::login(&service, &server, &credentials).await;
    for path in &closed {
        let status = phone.send_status(Method::GET, path, None).await;
        assert!(status >= 400, "{path}: {status}");
    }
    let owner = Api::login(&service, &server, &administrator).await;

    // An administrator has no limits, and lifting them is asked for first.
    let both = json!({"admin":true,"streaming":low["streaming"]});
    owner.request(Method::PATCH, &user, Some(&both), 400).await;
    let promote = json!({"admin":true});
    owner
        .request(Method::PATCH, &user, Some(&promote), 409)
        .await;
    service
        .cli_result(&["user", "promote", "viewer"], false)
        .await;
    let promote = json!({"admin":true,"clears_limits":true});
    owner
        .request(Method::PATCH, &user, Some(&promote), 204)
        .await;
    let limited: bool = sqlx::query_scalar(
        "SELECT max_music_kbps IS NOT NULL OR max_streams IS NOT NULL FROM accounts
         WHERE username='viewer'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!limited);
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn permissions_open_only_their_own_routes() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let folder = tempfile::tempdir().unwrap();
    let (mine, other) = (folder.path().join("mine"), folder.path().join("other"));
    for (name, path) in [("mine", &mine), ("other", &other)] {
        std::fs::create_dir(path).unwrap();
        album(path).await;
        service
            .cli(&["library", "add", name, "music", path.to_str().unwrap()])
            .await;
        service.cli(&["library", "scan", name]).await;
    }
    service.cli(&["user", "grant", "viewer", "mine"]).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner).await;
    let viewer = Api::login(&service, &server, &viewer).await;
    let account = text(&viewer.get("/v1/sessions/current").await["id"]).to_owned();
    let user = format!("/v1/admin/users/{account}");
    let one = async |library: &str| -> (Uuid, Uuid) {
        sqlx::query_as(
            "SELECT f.id,e.entity_id FROM library_files f
             JOIN library_paths p ON p.id=f.library_path_id JOIN libraries l ON l.id=p.library_id
             JOIN entity_files e ON e.file_id=f.id WHERE l.name=$1 ORDER BY f.path LIMIT 1",
        )
        .bind(library)
        .fetch_one(&db)
        .await
        .unwrap()
    };
    let (file, item) = one("mine").await;
    let (_, hidden) = one("other").await;
    let content = format!("/v1/files/{file}/content");
    let fields = |item: Uuid| format!("/v1/admin/metadata/{item}/fields");
    let roulette = "/v1/browse?view=shuffle&filter=unwatched_everyone";
    let may = |download: bool, edit: bool, activity: bool| {
        json!({"permissions":{"may_download":download,"may_edit_metadata":edit,
            "may_see_activity":activity,"may_translate":true,"may_fetch_subtitles":true}})
    };

    // The defaults: download, and nothing else.
    assert_eq!(viewer.send_status(Method::GET, &content, None).await, 200);
    assert_eq!(
        viewer.send_status(Method::GET, &fields(item), None).await,
        403
    );
    let playing = "/v1/admin/playback";
    assert_eq!(viewer.send_status(Method::GET, playing, None).await, 403);
    assert_eq!(viewer.send_status(Method::GET, roulette, None).await, 403);

    let turned = may(false, true, true);
    owner
        .request(Method::PATCH, &user, Some(&turned), 204)
        .await;
    let refused = viewer.request(Method::GET, &content, None, 403).await;
    assert_eq!(refused["code"], "download_not_allowed");
    viewer.get(&fields(item)).await;
    // An item of a library without a grant does not exist for them.
    assert_eq!(
        viewer.send_status(Method::GET, &fields(hidden), None).await,
        404
    );
    viewer.get(playing).await;
    assert_ne!(viewer.send_status(Method::GET, roulette, None).await, 403);

    // An administrator cannot lose a permission.
    let body = json!({"admin":true});
    owner.request(Method::PATCH, &user, Some(&body), 409).await;
    let both = json!({"admin":true,"permissions":turned["permissions"]});
    owner.request(Method::PATCH, &user, Some(&both), 400).await;

    // A sign-in that is used moves its end, a year after its start at most.
    sqlx::query(
        "UPDATE account_sessions SET expires_at=now()+interval '2 days',
            created_at=now()-interval '2 hours',last_seen_at=now()-interval '1 hour'
         WHERE NOT api_token",
    )
    .execute(&db)
    .await
    .unwrap();
    viewer.get("/v1/sessions/current").await;
    let moved: bool = sqlx::query_scalar(
        "SELECT bool_or(expires_at>now()+interval '29 days') FROM account_sessions",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(moved);
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn one_administrator_stays() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let one = service.create_account("one", true).await;
    let two = service.create_account("two", true).await;
    let server = service.start("serve").await;
    let first = Api::login(&service, &server, &one).await;
    let second = Api::login(&service, &server, &two).await;
    let path = async |api: &Api<'_>| {
        format!(
            "/v1/admin/users/{}",
            text(&api.get("/v1/sessions/current").await["id"])
        )
    };
    let (first_path, second_path) = (path(&first).await, path(&second).await);
    let body = json!({"admin":false});

    // Each demotes the other at the same moment. Only one change happens.
    let (a, b) = tokio::join!(
        first.send_status(Method::PATCH, &second_path, Some(&body)),
        second.send_status(Method::PATCH, &first_path, Some(&body)),
    );
    assert_eq!(
        [a, b].iter().filter(|&&code| code == 204).count(),
        1,
        "{a} {b}"
    );
    let left: Vec<String> =
        sqlx::query_scalar("SELECT username FROM accounts WHERE is_admin AND NOT disabled")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(left.len(), 1);
    service
        .cli_result(&["user", "disable", &left[0]], false)
        .await;
    server.stop().await;
}

/// An account without an age limit may share what it plays. A limit turns that
/// off, unless an administrator chose otherwise.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn sharing_what_plays_needs_a_word_with_an_age_limit() {
    let pg = Postgres::start().await;
    let (url, _) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner).await;
    let viewer = Api::login(&service, &server, &viewer).await;
    let me = "/v1/sessions/current";
    let account = text(&viewer.get(me).await["id"]).to_owned();
    let user = format!("/v1/admin/users/{account}");
    // The open session and the list of accounts say the same at once.
    let may = async || {
        let own = viewer.get(me).await["permissions"]["may_share_playing"].clone();
        let users = owner.get("/v1/admin/users").await;
        let row = users
            .as_array()
            .unwrap()
            .iter()
            .find(|u| u["id"] == account.as_str());
        assert_eq!(row.unwrap()["permissions"]["may_share_playing"], own);
        own == true
    };
    // Clients send all permissions as they got them, and what was changed.
    let save = async |share: Option<bool>, age: Option<Value>| {
        let mut permissions = viewer.get(me).await["permissions"].clone();
        if let Some(share) = share {
            permissions["may_share_playing"] = json!(share);
        }
        let mut body = json!({"permissions":permissions});
        if let Some(max_age) = age {
            body["age"] = json!({"max_age":max_age,"show_unrated":true});
        }
        owner.request(Method::PATCH, &user, Some(&body), 204).await;
    };
    let current = owner.get(me).await;
    assert_eq!(current["permissions"]["may_share_playing"], true);
    assert!(may().await);

    // A new limit turns it off, also when the old value comes with it.
    save(None, Some(json!(12))).await;
    assert!(!may().await);
    save(None, None).await;
    assert!(!may().await);
    // Lifting the limit gives it back, for nobody chose against it.
    save(None, Some(Value::Null)).await;
    assert!(may().await);
    // Off and on again is no choice for the time with a limit.
    save(Some(false), None).await;
    assert!(!may().await);
    save(Some(true), None).await;
    owner
        .request(
            Method::PATCH,
            &user,
            Some(&json!({"age":{"max_age":12}})),
            204,
        )
        .await;
    assert!(!may().await);

    // An account cannot turn it on for itself.
    let own = json!({"permissions":viewer.get(me).await["permissions"]});
    viewer.request(Method::PATCH, &user, Some(&own), 403).await;
    assert!(!may().await);
    // Left out, it stays as it is.
    let mut five = viewer.get(me).await["permissions"].clone();
    five.as_object_mut().unwrap().remove("may_share_playing");
    let five = json!({"permissions":five});
    owner.request(Method::PATCH, &user, Some(&five), 204).await;
    assert!(!may().await);
    // An administrator can, and a changed limit leaves it on.
    save(Some(true), None).await;
    assert!(may().await);
    save(None, Some(json!(16))).await;
    assert!(may().await);
    save(Some(false), None).await;
    assert!(!may().await);

    // Turned off by choice, it stays off without a limit.
    save(None, Some(Value::Null)).await;
    save(Some(false), None).await;
    save(None, None).await;
    assert!(!may().await);
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn limits_from_outside_leave_home_alone() {
    const LIMITS: &str = "/v1/admin/stream-limits";
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let folder = tempfile::tempdir().unwrap();
    album(folder.path()).await;
    let path = folder.path().to_str().unwrap().to_owned();
    service
        .cli(&["library", "add", "music", "music", &path])
        .await;
    service.cli(&["library", "scan", "music"]).await;
    for name in ["owner", "viewer"] {
        service.cli(&["user", "grant", name, "music"]).await;
    }
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner).await;
    let phone = Api::login(&service, &server, &viewer).await;
    let desk = Api::login(&service, &server, &viewer).await;
    let account = text(&phone.get("/v1/sessions/current").await["id"]).to_owned();
    let user = format!("/v1/admin/users/{account}");
    let file: Uuid = sqlx::query_scalar(
        "UPDATE file_streams SET bitrate_bps=900000 WHERE kind='audio' AND file_id=(
             SELECT f.id FROM library_files f JOIN entity_files l ON l.file_id=f.id
             JOIN entities e ON e.id=l.entity_id AND e.kind='track'
             WHERE f.status='ok' AND f.class='primary' ORDER BY f.path LIMIT 1) RETURNING file_id",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    // A trusted proxy tells where a request comes from.
    let network = owner.get("/v1/admin/network").await;
    let proxy = json!({"home":[],"proxies":["127.0.0.1"],"revision":network["revision"]});
    owner
        .request(Method::PUT, "/v1/admin/network", Some(&proxy), 200)
        .await;
    let http = reqwest::Client::new();
    let ticket = async |device: &Api<'_>, from: &str| -> (u16, Value) {
        let answer = http
            .post(server.url(&format!("/v1/files/{file}/ticket")))
            .bearer_auth(device.session_token())
            .header("x-forwarded-for", from)
            .send()
            .await
            .unwrap();
        let status = answer.status().as_u16();
        (status, answer.json::<Value>().await.unwrap()["code"].take())
    };
    let (home, away) = ("192.168.1.5", "8.8.8.8");
    let open = async || -> Vec<bool> {
        sqlx::query_scalar("SELECT outside FROM playback_sessions ORDER BY outside")
            .fetch_all(&db)
            .await
            .unwrap()
    };
    let none = json!({"max_streams":null,"max_video_height":null,"max_video_kbps":null,"max_music_kbps":null});
    let first = owner.get(LIMITS).await;
    assert_eq!(first, json!({"outside":none,"pause_minutes":null}));
    phone.request(Method::GET, LIMITS, None, 403).await;
    assert_eq!(ticket(&phone, away).await.0, 200);
    assert_eq!(ticket(&desk, home).await.0, 200);

    // One player outside. What plays outside ends, and home goes on.
    let set = |streams: Value, music: Value| {
        json!({"outside":{"max_streams":streams,"max_video_height":null,"max_video_kbps":null,
            "max_music_kbps":music},"pause_minutes":null})
    };
    for wrong in [set(json!(0), Value::Null), set(json!(1), json!(64))] {
        owner.request(Method::PUT, LIMITS, Some(&wrong), 400).await;
    }
    let one = set(json!(1), Value::Null);
    assert_eq!(
        owner.request(Method::PUT, LIMITS, Some(&one), 200).await,
        one
    );
    assert_eq!(open().await, [false]);
    // The one at home does not count against it.
    assert_eq!(ticket(&phone, away).await.0, 200);
    let refused = ticket(&desk, away).await;
    assert_eq!(refused, (409, json!("stream_limit")));
    assert_eq!(ticket(&desk, home).await.0, 200);

    // The original is over the quality for outside, and fine at home.
    let low = set(json!(1), json!(320));
    owner.request(Method::PUT, LIMITS, Some(&low), 200).await;
    let refused = ticket(&phone, away).await;
    assert_eq!(refused, (403, json!("quality_not_allowed")));
    assert_eq!(ticket(&phone, home).await.0, 200);

    // An account can have its own values, and 0 is no limit.
    let own = json!({"outside":{"max_streams":0,"max_video_height":null,"max_video_kbps":null,
        "max_music_kbps":0}});
    owner.request(Method::PATCH, &user, Some(&own), 204).await;
    let users = owner.get("/v1/admin/users").await;
    let of = |name: &str| {
        let mut users = users.as_array().unwrap().iter();
        users.find(|user| user["username"] == name).unwrap()["outside"].clone()
    };
    assert_eq!(of("viewer"), own["outside"]);
    assert_eq!(of("owner"), none);
    assert_eq!(ticket(&phone, away).await.0, 200);
    assert_eq!(ticket(&desk, away).await.0, 200);
    // A stricter value of the server does not touch an account with its own.
    let playing = open().await;
    let lower = set(json!(1), json!(128));
    owner.request(Method::PUT, LIMITS, Some(&lower), 200).await;
    assert_eq!(open().await, playing);
    let back = json!({ "outside": none });
    owner.request(Method::PATCH, &user, Some(&back), 204).await;
    assert!(!open().await.contains(&true));

    // An administrator has no limits, and cannot get any.
    assert_eq!(ticket(&owner, away).await.0, 200);
    let me = text(&owner.get("/v1/sessions/current").await["id"]).to_owned();
    let limited = json!({"outside":low["outside"]});
    let refused = owner
        .request(
            Method::PATCH,
            &format!("/v1/admin/users/{me}"),
            Some(&limited),
            400,
        )
        .await;
    assert_eq!(refused["code"], "admin_limit");
    server.stop().await;
}
