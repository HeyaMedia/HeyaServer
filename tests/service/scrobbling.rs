use std::{
    collections::{HashMap, VecDeque},
    fs,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::play_tracks::ffmpeg;
use super::support::{Api, Postgres, Service, eventually};

const SCROBBLING: &str = "/v1/account/scrobbling";
const LISTENBRAINZ: &str = "/v1/account/scrobbling/listenbrainz";
const RECORDING: &str = "11111111-1111-4111-8111-111111111111";
const RELEASE: &str = "22222222-2222-4222-8222-222222222222";
const ARTIST: &str = "33333333-3333-4333-8333-333333333333";

/// A local stand-in for ListenBrainz. Tokens that start with `good` are valid.
#[derive(Default)]
struct StandIn {
    /// Each submission: the token, the status it got and the body.
    requests: Vec<(String, u16, Value)>,
    /// Statuses for the next submissions. Success follows.
    next: VecDeque<u16>,
}

type Shared = Arc<Mutex<StandIn>>;

fn token(headers: &HeaderMap) -> String {
    headers["authorization"]
        .to_str()
        .unwrap()
        .strip_prefix("Token ")
        .unwrap()
        .to_owned()
}

async fn validate(headers: HeaderMap) -> Json<Value> {
    let token = token(&headers);
    Json(if token.starts_with("good") {
        let user = if token.ends_with("other") {
            "someone else"
        } else {
            "listens"
        };
        json!({"code": 200, "valid": true, "user_name": user})
    } else {
        json!({"code": 200, "valid": false})
    })
}

/// Before the tests began: an old listen of the song "First".
const HEARD: i64 = 1_600_000_000;

async fn listen_count() -> Json<Value> {
    Json(json!({"payload": {"count": 5}}))
}

async fn listens(Query(query): Query<HashMap<String, i64>>) -> Json<Value> {
    let listens = if query["max_ts"] > HEARD {
        let listen = |at: i64, artist: &str, title: &str| {
            json!({"listened_at": at, "track_metadata": {"artist_name": artist,
                "track_name": title, "release_name": "Elsewhere"}})
        };
        // "First" is here. The others are not: a title of 2,000 bytes, and two
        // names of symbols only within one second.
        json!([
            listen(HEARD, "Artist", "First"),
            listen(HEARD - 1000, "Other", &"ö".repeat(1000)),
            listen(HEARD - 2000, "Other", "!!!"),
            listen(HEARD - 2000, "Other", "??\u{0}?"),
            // "First" again, with a length that no song here has, at the time
            // of a play that Last.fm told of.
            {"listened_at": HEARD - 2990, "track_metadata": {"artist_name": "Artist",
                "track_name": "First", "additional_info": {"duration_ms": 600_000}}},
            // Without a title.
            {"listened_at": HEARD - 2000, "track_metadata": {"artist_name": "Other"}},
        ])
    } else {
        json!([])
    };
    Json(json!({"payload": {"listens": listens}}))
}

async fn submit(
    State(shared): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let mut stand_in = shared.lock().unwrap();
    let invalid = body["payload"]
        .as_array()
        .unwrap()
        .iter()
        .any(|listen| listen["track_metadata"]["track_name"] == "Rejected");
    let status = stand_in
        .next
        .pop_front()
        .unwrap_or(if invalid { 400 } else { 200 });
    stand_in.requests.push((token(&headers), status, body));
    (
        StatusCode::from_u16(status).unwrap(),
        [("x-ratelimit-reset-in", "1")],
        Json(json!({"code": status})),
    )
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn listenbrainz_scrobbling() {
    let shared = Shared::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/1/validate-token", get(validate))
        .route("/1/submit-listens", post(submit))
        .route("/1/user/{name}/listen-count", get(listen_count))
        .route("/1/user/{name}/listens", get(listens))
        .with_state(shared.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_LISTENBRAINZ_URL", format!("http://{address}"));
    service.setting("HEYA_ARRIVAL_SETTLE_SECONDS", "0");
    // The server seals the token and the worker opens it.
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner_login = service.create_account("owner", true).await;
    let listener_login = service.create_account("listener", false).await;
    let other_login = service.create_account("other", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner_login).await;
    let api = Api::login(&service, &server, &listener_login).await;
    let other = Api::login(&service, &server, &other_login).await;

    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().canonicalize().unwrap().join("Music");
    let album = folder.join("Artist/Record");
    fs::create_dir_all(&album).unwrap();
    for (number, title) in ["First", "Second", "Rejected", "Fourth"].iter().enumerate() {
        let tags = [
            format!("title={title}"),
            "artist=Artist".into(),
            "album_artist=Artist".into(),
            "album=Record".into(),
            format!("track={}", number + 1),
            format!("MUSICBRAINZ_TRACKID={RECORDING}"),
            format!("MUSICBRAINZ_ALBUMID={RELEASE}"),
            format!("MUSICBRAINZ_ARTISTID={ARTIST}"),
            format!("MUSICBRAINZ_ALBUMARTISTID={ARTIST}"),
        ];
        let tone = format!("sine=frequency={}:duration=12", 300 + number * 100);
        let mut args = vec!["-f", "lavfi", "-i", &tone];
        for tag in &tags {
            args.extend(["-metadata", tag]);
        }
        ffmpeg(&args, &album.join(format!("0{} {title}.flac", number + 1))).await;
    }
    let library = owner
        .request(
            Method::POST,
            "/v1/admin/libraries",
            Some(&json!({"name":"music","kind":"music",
                "paths":[{"storage":"local","path":folder}]})),
            201,
        )
        .await["id"]
        .take();
    let library = library.as_str().unwrap();
    for name in ["listener", "other"] {
        service.cli(&["user", "grant", name, "music"]).await;
    }
    let worker = service.start("worker").await;
    owner
        .request(
            Method::POST,
            &format!("/v1/admin/libraries/{library}/scans"),
            Some(&json!({})),
            202,
        )
        .await;
    eventually("tracks visible", async || {
        let ready: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM entities e JOIN entity_files m ON m.entity_id=e.id
             JOIN library_files f ON f.id=m.file_id AND f.duration_ms>0
             WHERE e.kind='track' AND e.available",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        (ready == 4).then_some(())
    })
    .await;

    // History from before the connection stays here.
    play(&api, &db, "First").await;
    assert_eq!(api.get(SCROBBLING).await["listenbrainz"], Value::Null);
    let wrong = json!({"token":"wrong"});
    let refused = api
        .request(Method::PUT, LISTENBRAINZ, Some(&wrong), 400)
        .await;
    assert_eq!(refused["code"], "token_refused");
    let connected = connect(&api, "good-one").await;
    assert_eq!(connected["user_name"], "listens");
    assert_eq!(connected["waiting"], 0);
    assert_eq!(connected["refused"], false);
    assert_eq!(connected["last_sent_at"], Value::Null);
    assert_eq!(other.get(SCROBBLING).await["listenbrainz"], Value::Null);

    // A completed song is sent once. Another account's song is not.
    play(&other, &db, "First").await;
    let playback = play(&api, &db, "Second").await;
    sent(&api, &shared, 1).await;
    report(&api, &playback, 8_000).await;
    let (used, _, body) = shared.lock().unwrap().requests[0].clone();
    assert_eq!(used, "good-one");
    let started: i64 = sqlx::query_scalar(
        "SELECT floor(extract(epoch FROM started_at))::bigint FROM play_events WHERE playback_id=$1",
    )
    .bind(playback.id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        body,
        json!({"listen_type":"single","payload":[{"listened_at":started,"track_metadata":{
            "artist_name":"Artist","track_name":"Second","release_name":"Record",
            "additional_info":{"media_player":"Heya","duration_ms":12000,
                "recording_mbid":RECORDING,"release_mbid":RELEASE,"artist_mbids":[ARTIST]}}}]})
    );

    // Limited once, then accepted.
    shared.lock().unwrap().next.push_back(429);
    play(&api, &db, "Fourth").await;
    sent(&api, &shared, 3).await;
    {
        let stand_in = shared.lock().unwrap();
        assert_eq!(stand_in.requests[1].1, 429);
        assert_eq!(stand_in.requests[2].1, 200);
        assert_eq!(stand_in.requests[1].2, stand_in.requests[2].2);
    }

    // A refused token keeps the listens.
    shared.lock().unwrap().next.push_back(401);
    play(&api, &db, "Rejected").await;
    refused_token(&api).await;
    play(&api, &db, "First").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(api.get(SCROBBLING).await["listenbrainz"]["waiting"], 2);
    assert_eq!(shared.lock().unwrap().requests.len(), 4);

    // A new token sends them. The invalid one does not hold back the other.
    connect(&api, "good-two").await;
    sent(&api, &shared, 7).await;
    {
        let stand_in = shared.lock().unwrap();
        let outcome: Vec<_> = stand_in.requests[4..]
            .iter()
            .map(|(token, status, body)| {
                (
                    token.as_str(),
                    *status,
                    body["listen_type"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            outcome,
            [
                ("good-two", 400, "import"),
                ("good-two", 400, "single"),
                ("good-two", 200, "single")
            ]
        );
    }

    // The token is sealed, and no read returns it.
    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT value FROM config
         UNION ALL SELECT concat_ws(' ',action,object_type,object_key) FROM audit_log
         UNION ALL SELECT concat_ws(' ',args::text,errors::text) FROM river_job",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(stored.iter().all(|value| !value.contains("good-")));
    let preferences = api.get("/v1/profile/preferences").await.to_string();
    assert!(!preferences.contains("listenbrainz") && !preferences.contains("good-"));

    // An imported play names its service. It is not sent back to it, and a
    // second run adds nothing.
    let import = "/v1/account/scrobbling/listenbrainz/import";
    // What an import from Last.fm would have left: a listen kept before
    // "First" arrived, some seconds off, and a play of it.
    let kept_first: Uuid = sqlx::query_scalar(
        "INSERT INTO outside_listens(account_id,source,artist,title,artist_key,title_key,
            started_at,played_ms)
         SELECT account_id,'lastfm','Artist','First','artist','first',to_timestamp($1),0
         FROM play_events LIMIT 1 RETURNING id",
    )
    .bind(HEARD + 7)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO play_events(account_id,entity_id,started_at,last_at,played_ms,
            last_position_ms,completed,device_name,source,scrobbled_at,lastfm_sent_at)
         SELECT account_id,entity_id,to_timestamp($1),to_timestamp($1),12000,12000,true,
            'Last.fm','lastfm',now(),now()
         FROM play_events e JOIN entities i ON i.id=e.entity_id
         WHERE i.display_title='First' LIMIT 1",
    )
    .bind(HEARD - 3000)
    .execute(&db)
    .await
    .unwrap();
    for _ in 0..2 {
        api.request(Method::POST, import, None, 202).await;
        eventually("history imported", async || {
            (api.get(import).await["import"]["state"] == "done").then_some(())
        })
        .await;
    }
    // Every listen that was read is counted once.
    let done = api.get(import).await["import"].take();
    for (field, count) in [
        ("read", 6),
        ("added", 0),
        ("already_here", 2),
        ("unmatched", 3),
        ("repeated", 0),
        ("unreadable", 1),
    ] {
        assert_eq!(done[field], count, "{field}: {done}");
    }
    let sources: Vec<(String, i64)> = sqlx::query_as(
        "SELECT source,count(*) FROM play_events WHERE started_at<=to_timestamp($1) GROUP BY 1
         UNION ALL SELECT DISTINCT source,0 FROM play_events WHERE playback_id IS NOT NULL
         ORDER BY 1",
    )
    .bind(HEARD)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        sources,
        [
            ("heya".into(), 0),
            ("lastfm".into(), 1),
            ("listenbrainz".into(), 1)
        ]
    );
    // The listen of both services is one play, with the ID of the kept one.
    let joined: Uuid = sqlx::query_scalar("SELECT id FROM play_events WHERE source='listenbrainz'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(joined, kept_first);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM outside_listens WHERE title='First'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(left, 0);
    assert_eq!(shared.lock().unwrap().requests.len(), 7);

    // The songs that are not here are in the history, without anything to play.
    let old = "/v1/profile/plays?source=listenbrainz&until=2021-01-01T00:00:00Z";
    let history = api.get(old).await;
    let entries = history["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 4, "{history}");
    assert_eq!(entries[0]["title"], "First");
    assert!(entries[0]["item_id"].is_string());
    assert!(entries[1..].iter().all(|play| play["item_id"].is_null()));
    assert_eq!(entries[1]["title"], "ö".repeat(1000));
    assert_eq!(entries[1]["album_title"], "Elsewhere");
    let found = api.get("/v1/profile/plays?q=%21%21%21").await;
    assert_eq!(found["entries"].as_array().unwrap().len(), 1);
    let months = api
        .get("/v1/profile/plays/months?source=listenbrainz")
        .await;
    assert_eq!(months["months"], json!([{"month": "2020-09", "plays": 4}]));
    assert_eq!(
        months["sources"][2],
        json!({"source": "listenbrainz", "plays": 4})
    );
    // The statistics count them. An artist that is here counts under its ID,
    // another one by name.
    let stats = api
        .get("/v1/profile/stats?group=music&year=2020&part=numbers")
        .await;
    assert_eq!(stats["totals"][0]["plays"], 5, "{stats}");
    assert_eq!(stats["totals"][0]["plays_outside"], 3, "{stats}");
    assert_eq!(stats["totals"][0]["titles"], 4, "{stats}");
    assert_eq!(stats["years"].as_array().unwrap().len(), 2, "{stats}");
    let top = |kind: &str| -> Vec<Value> {
        let entries = stats["top"].as_array().unwrap().iter();
        entries
            .filter(|entry| entry["kind"] == kind)
            .cloned()
            .collect()
    };
    let artists = top("artist");
    assert_eq!(artists[0]["title"], "Other", "{stats}");
    assert!(artists[0]["id"].is_null());
    assert_eq!(artists[0]["plays"], 3);
    assert!(artists[1]["id"].is_string());
    let labels = api.get("/v1/profile/stats?part=labels").await;
    assert_eq!(labels["totals"], json!([]));
    api.request(Method::GET, "/v1/profile/stats?year=2020&days=7", None, 400)
        .await;

    // An account that sees everything gets its sums another way than one with a
    // limit. Both ways give the same numbers, also without a title that is gone.
    let numbers = async || {
        let mut answers = Vec::new();
        for path in [
            "/v1/profile/stats",
            "/v1/profile/stats?days=30",
            "/v1/profile/stats?group=music&year=2020",
            "/v1/profile/plays/months",
            "/v1/profile/plays/months?q=First",
        ] {
            answers.push(api.get(path).await);
        }
        answers
    };
    let available =
        "UPDATE entities SET available=$1 WHERE kind='track' AND display_title='Second'";
    let limit = "UPDATE accounts SET max_age=$1,show_unrated=true
        WHERE id=(SELECT account_id FROM play_events LIMIT 1)";
    sqlx::query(available)
        .bind(false)
        .execute(&db)
        .await
        .unwrap();
    let without_limit = numbers().await;
    sqlx::query(limit).bind(18_i16).execute(&db).await.unwrap();
    assert_eq!(numbers().await, without_limit);
    sqlx::query(limit)
        .bind(None::<i16>)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(available)
        .bind(true)
        .execute(&db)
        .await
        .unwrap();
    assert_ne!(numbers().await, without_limit);
    let kinds: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM play_events p JOIN entities e ON e.id=p.entity_id
         WHERE p.kind<>e.kind",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(kinds, 0);

    let kept = format!("/v1/profile/plays/{}", entries[1]["id"].as_str().unwrap());
    api.request(Method::DELETE, &kept, None, 204).await;
    api.request(Method::DELETE, &kept, None, 404).await;

    // Disconnecting drops what waits, also for a later connection.
    shared.lock().unwrap().next.push_back(401);
    play(&api, &db, "Second").await;
    refused_token(&api).await;
    api.request(Method::DELETE, LISTENBRAINZ, None, 204).await;
    assert_eq!(api.get(SCROBBLING).await["listenbrainz"], Value::Null);
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM config WHERE key LIKE 'listenbrainz%'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(left, 0);
    play(&api, &db, "Fourth").await;
    assert_eq!(connect(&api, "good-three").await["waiting"], 0);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(shared.lock().unwrap().requests.len(), 8);

    // A token of another ListenBrainz user does not get songs that waited.
    shared.lock().unwrap().next.push_back(401);
    play(&api, &db, "Rejected").await;
    refused_token(&api).await;
    let other = connect(&api, "good-other").await;
    assert_eq!(other["user_name"], "someone else");
    assert_eq!(other["waiting"], 0);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(shared.lock().unwrap().requests.len(), 9);

    // A kept listen becomes a play, with its ID, when its song is open to the
    // account, without a new import. The worker looks when it starts.
    worker.stop().await;
    let arrived: Uuid = sqlx::query_scalar(
        "WITH account AS (SELECT account_id FROM play_events LIMIT 1),
         stale AS (
            INSERT INTO outside_seen(account_id,song,open)
            SELECT account_id,'00000000-0000-0000-0000-000000000000','' FROM account
            ON CONFLICT(account_id) DO UPDATE SET open=''
         )
         INSERT INTO outside_listens(account_id,source,artist,title,artist_key,title_key,
            started_at,played_ms)
         SELECT account_id,'lastfm','Artist','Fourth','artist','fourth',to_timestamp($1),0
         FROM account RETURNING id",
    )
    .bind(HEARD - 5000)
    .fetch_one(&db)
    .await
    .unwrap();
    let worker = service.start("worker").await;
    let source = eventually("the listen is a play", async || {
        sqlx::query_scalar::<_, String>("SELECT source FROM play_events WHERE id=$1")
            .bind(arrived)
            .fetch_optional(&db)
            .await
            .unwrap()
    })
    .await;
    assert_eq!(source, "lastfm");

    // The ordinary pass looks only at songs added since the last one. A song
    // that the age limit closes does not turn its listen into a play.
    let position = "SELECT open FROM outside_seen";
    let before: String = sqlx::query_scalar(position).fetch_one(&db).await.unwrap();
    worker.stop().await;
    sqlx::query(
        "UPDATE accounts SET max_age=12,show_unrated=true
         WHERE id=(SELECT account_id FROM play_events LIMIT 1)",
    )
    .execute(&db)
    .await
    .unwrap();
    let worker = service.start("worker").await;
    eventually("the limit is noted", async || {
        let now: String = sqlx::query_scalar(position).fetch_one(&db).await.unwrap();
        (now != before).then_some(())
    })
    .await;
    worker.stop().await;
    let mut kept = Vec::new();
    for (number, title, age) in [
        (1, "Closed", Some(18_i16)),
        (2, "Fifth", None),
        (2, "Sixth", None),
    ] {
        sqlx::query(
            "INSERT INTO entities(library_id,id,entity_key,kind,parent_id,title,display_title,
                sort_title,search_terms,available)
             SELECT library_id,uuidv7(),'test-'||$1,'track',parent_id,$1,$1,sort_title,
                search_terms,true FROM entities WHERE kind='track' AND display_title='Fourth'",
        )
        .bind(title)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("UPDATE entities SET min_age=$2 WHERE display_title=$1")
            .bind(title)
            .bind(age)
            .execute(&db)
            .await
            .unwrap();
        let listen: Uuid = sqlx::query_scalar(
            "INSERT INTO outside_listens(account_id,source,artist,title,artist_key,title_key,
                started_at,played_ms)
             SELECT account_id,'lastfm','Artist',$1,'artist',lower($1),to_timestamp($2),0
             FROM play_events LIMIT 1 RETURNING id",
        )
        .bind(title)
        .bind(HEARD - 9000 + number * 100)
        .fetch_one(&db)
        .await
        .unwrap();
        kept.push(listen);
    }
    let worker = service.start("worker").await;
    // The later listen is a play, so the earlier one was looked at too.
    eventually("the added song has its play", async || {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM play_events WHERE id=$1")
            .bind(kept[1])
            .fetch_optional(&db)
            .await
            .unwrap()
    })
    .await;
    // Another song of the same second is a play of its own.
    let same_second: Option<Uuid> = sqlx::query_scalar("SELECT id FROM play_events WHERE id=$1")
        .bind(kept[2])
        .fetch_optional(&db)
        .await
        .unwrap();
    assert!(same_second.is_some());
    let closed: i64 = sqlx::query_scalar("SELECT count(*) FROM outside_listens WHERE id=$1")
        .bind(kept[0])
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(closed, 1);

    worker.stop().await;
    server.stop().await;
}

async fn connect(api: &Api<'_>, token: &str) -> Value {
    let body = json!({"token":token});
    api.request(Method::PUT, LISTENBRAINZ, Some(&body), 200)
        .await["listenbrainz"]
        .take()
}

async fn refused_token(api: &Api<'_>) {
    eventually("token refused", async || {
        (api.get(SCROBBLING).await["listenbrainz"]["refused"] == true).then_some(())
    })
    .await;
}

struct Playback {
    id: Uuid,
    item: Uuid,
    file: Uuid,
}

/// Hear enough of a song for it to count.
async fn play(api: &Api<'_>, db: &PgPool, title: &str) -> Playback {
    let (item, file): (Uuid, Uuid) = sqlx::query_as(
        "SELECT e.id,m.file_id FROM entities e JOIN entity_files m ON m.entity_id=e.id
         WHERE e.kind='track' AND e.display_title=$1",
    )
    .bind(title)
    .fetch_one(db)
    .await
    .unwrap();
    let body = json!({"item":item,"intent":"start","profile":{"preset":"native",
        "max_channels":32,"max_opus_channels":2,"hls":false,"exclusive":true}});
    let ticket = api
        .request(Method::POST, "/v1/play/audio", Some(&body), 201)
        .await["playback"]
        .take();
    let playback = Playback {
        id: ticket["id"].as_str().unwrap().parse().unwrap(),
        item,
        file,
    };
    assert_eq!(
        api.range(ticket["url"].as_str().unwrap(), "bytes=0-3")
            .await,
        b"fLaC"
    );
    // The server notes the read beside the answer, and only a noted read counts.
    eventually("the read is noted", async || {
        sqlx::query_scalar::<_, bool>(
            "SELECT last_read_at IS NOT NULL FROM playback_sessions WHERE id=$1",
        )
        .bind(playback.id)
        .fetch_one(db)
        .await
        .unwrap()
        .then_some(())
    })
    .await;
    sqlx::query("UPDATE playback_sessions SET created_at=now()-interval '10 seconds' WHERE id=$1")
        .bind(playback.id)
        .execute(db)
        .await
        .unwrap();
    report(api, &playback, 7_000).await;
    playback
}

async fn report(api: &Api<'_>, playback: &Playback, heard: i64) {
    let body = json!({"file_id":playback.file,"playback_id":playback.id,"unit":"ms",
        "position":heard,"observed_at":chrono::Utc::now(),"listened_ms":heard});
    api.request(
        Method::PUT,
        &format!("/v1/items/{}/progress", playback.item),
        Some(&body),
        204,
    )
    .await;
}

/// Wait until the stand-in has `requests` submissions and nothing waits.
async fn sent(api: &Api<'_>, shared: &Shared, requests: usize) {
    eventually("listens sent", async || {
        let state = api.get(SCROBBLING).await;
        (shared.lock().unwrap().requests.len() >= requests && state["listenbrainz"]["waiting"] == 0)
            .then_some(())
    })
    .await;
    assert_eq!(shared.lock().unwrap().requests.len(), requests);
    assert_ne!(
        api.get(SCROBBLING).await["listenbrainz"]["last_sent_at"],
        Value::Null
    );
}
