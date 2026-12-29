use std::{
    collections::HashMap,
    fs,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::play_tracks::ffmpeg;
use super::support::{Api, Postgres, Service, eventually};

const RECORDING: &str = "https://musicbrainz.org/recording/";

#[derive(Default, Clone)]
struct Playlist {
    title: String,
    annotation: String,
    creator: String,
    tracks: Vec<String>,
}

/// A stand-in for the playlists of ListenBrainz.
#[derive(Default)]
struct StandIn {
    playlists: HashMap<String, Playlist>,
    /// The generated playlists of the listener.
    generated: Vec<String>,
}

type Shared = Arc<Mutex<StandIn>>;

fn mbid(number: u8) -> String {
    format!(
        "{number}{number}{number}{number}{number}{number}{number}{number}-1111-4111-8111-111111111111"
    )
}

async fn validate() -> Json<Value> {
    Json(json!({"valid": true, "user_name": "listens"}))
}

async fn read(State(shared): State<Shared>, Path(id): Path<String>) -> Json<Value> {
    let list = shared.lock().unwrap().playlists[&id].clone();
    let tracks: Vec<Value> = list
        .tracks
        .iter()
        .map(|mbid| json!({"identifier": [format!("{RECORDING}{mbid}")], "title": format!("Song {}", &mbid[..1]), "creator": "Artist"}))
        .collect();
    Json(json!({"playlist": {
        "title": list.title, "annotation": list.annotation, "creator": list.creator, "track": tracks,
        "extension": {"https://musicbrainz.org/doc/jspf#playlist": {"public": false}},
    }}))
}

async fn create(State(shared): State<Shared>, Json(body): Json<Value>) -> Json<Value> {
    let id = Uuid::new_v4().to_string();
    let title = body["playlist"]["title"].as_str().unwrap().to_owned();
    shared.lock().unwrap().playlists.insert(
        id.clone(),
        Playlist {
            title,
            creator: "listens".into(),
            ..Playlist::default()
        },
    );
    Json(json!({"playlist_mbid": id}))
}

async fn add(
    State(shared): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let mut stand_in = shared.lock().unwrap();
    let list = stand_in.playlists.get_mut(&id).unwrap();
    for track in body["playlist"]["track"].as_array().unwrap() {
        let address = track["identifier"].as_str().unwrap();
        list.tracks
            .push(address.strip_prefix(RECORDING).unwrap().to_owned());
    }
    Json(json!({"status": "ok"}))
}

async fn delete(
    State(shared): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let from = body["index"].as_u64().unwrap() as usize;
    let count = body["count"].as_u64().unwrap() as usize;
    let mut stand_in = shared.lock().unwrap();
    let list = stand_in.playlists.get_mut(&id).unwrap();
    list.tracks.drain(from..from + count);
    Json(json!({"status": "ok"}))
}

async fn edit(
    State(shared): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let mut stand_in = shared.lock().unwrap();
    let list = stand_in.playlists.get_mut(&id).unwrap();
    list.title = body["playlist"]["title"].as_str().unwrap().to_owned();
    list.annotation = body["playlist"]["annotation"].as_str().unwrap().to_owned();
    Json(json!({"status": "ok"}))
}

async fn own() -> Json<Value> {
    Json(json!({"playlists": []}))
}

async fn generated(State(shared): State<Shared>) -> Json<Value> {
    let stand_in = shared.lock().unwrap();
    let lists: Vec<Value> = stand_in
        .generated
        .iter()
        .map(|id| {
            json!({"playlist": {
                "identifier": format!("https://listenbrainz.org/playlist/{id}"),
                "title": stand_in.playlists[id].title, "date": "2026-01-01T00:00:00Z",
                "extension": {"https://musicbrainz.org/doc/jspf#playlist":
                    {"additional_metadata": {"algorithm_metadata": {"source_patch": "weekly-jams"}}}},
            }})
        })
        .collect();
    Json(json!({"playlists": lists}))
}

fn set(shared: &Shared, id: &str, numbers: &[u8]) {
    let mut stand_in = shared.lock().unwrap();
    let list = stand_in.playlists.get_mut(id).unwrap();
    list.tracks = numbers.iter().map(|&number| mbid(number)).collect();
}

fn remote(shared: &Shared, id: &str) -> Vec<String> {
    shared.lock().unwrap().playlists[id].tracks.clone()
}

/// Titles of the list here, in order.
async fn here(db: &PgPool, list: Uuid) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT e.display_title FROM list_items i JOIN entities e ON e.id=i.entity_id
         WHERE i.origin='saved' AND i.list_id=$1 ORDER BY i.position",
    )
    .bind(list)
    .fetch_all(db)
    .await
    .unwrap()
}

/// Replace the songs of the list, as an edit of its owner does.
async fn arrange(db: &PgPool, list: Uuid, songs: &[Uuid]) {
    sqlx::query("DELETE FROM list_items WHERE origin='saved' AND list_id=$1")
        .bind(list)
        .execute(db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO list_items(origin,id,queue_removed,queue_shuffle_added,queue_dj_added,list_id,entity_id,position)
         SELECT 'saved',uuidv7(),false,false,false,$1,song,n-1 FROM unnest($2::uuid[]) WITH ORDINALITY w(song,n)",
    )
    .bind(list)
    .bind(songs)
    .execute(db)
    .await
    .unwrap();
    sqlx::query("UPDATE lists SET updated_at=clock_timestamp() WHERE origin='saved' AND id=$1")
        .bind(list)
        .execute(db)
        .await
        .unwrap();
}

async fn sync(api: &Api<'_>, list: Uuid) -> Value {
    api.request(
        Method::POST,
        &format!("/v1/playlists/{list}/sync"),
        None,
        200,
    )
    .await["sync"]
        .take()
}

fn missing(status: &Value) -> Vec<(String, String, String)> {
    status["missing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|song| {
            let text = |key: &str| song[key].as_str().unwrap().to_owned();
            (text("recording_mbid"), text("title"), text("artist"))
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn listenbrainz_playlist_sync() {
    let shared = Shared::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/1/validate-token", get(validate))
        .route("/1/playlist/create", post(create))
        .route("/1/playlist/{id}", get(read))
        .route("/1/playlist/{id}/item/add", post(add))
        .route("/1/playlist/{id}/item/delete", post(delete))
        .route("/1/playlist/edit/{id}", post(edit))
        .route("/1/user/{user}/playlists", get(own))
        .route("/1/user/{user}/playlists/createdfor", get(generated))
        .with_state(shared.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_LISTENBRAINZ_URL", format!("http://{address}"));
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner_login = service.create_account("owner", true).await;
    let listener_login = service.create_account("listener", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner_login).await;
    let api = Api::login(&service, &server, &listener_login).await;

    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().canonicalize().unwrap().join("Music");
    let album = folder.join("Artist/Record");
    fs::create_dir_all(&album).unwrap();
    // Song 5 has no recording ID.
    for number in 1..=5u8 {
        let mut tags = vec![
            format!("title=Song {number}"),
            "artist=Artist".into(),
            "album_artist=Artist".into(),
            "album=Record".into(),
            format!("track={number}"),
        ];
        if number < 5 {
            tags.push(format!("MUSICBRAINZ_TRACKID={}", mbid(number)));
        }
        let tone = format!(
            "sine=frequency={}:duration=12",
            300 + u32::from(number) * 100
        );
        let mut args = vec!["-f", "lavfi", "-i", &tone];
        for tag in &tags {
            args.extend(["-metadata", tag]);
        }
        ffmpeg(&args, &album.join(format!("0{number} Song {number}.flac"))).await;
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
    service.cli(&["user", "grant", "listener", "music"]).await;
    let worker = service.start("worker").await;
    owner
        .request(
            Method::POST,
            &format!("/v1/admin/libraries/{}/scans", library.as_str().unwrap()),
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
        (ready == 5).then_some(())
    })
    .await;
    // The syncs below are the ones that the test asks for.
    worker.stop().await;
    let songs: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM entities WHERE kind='track' ORDER BY display_title")
            .fetch_all(&db)
            .await
            .unwrap();

    api.request(
        Method::PUT,
        "/v1/account/scrobbling/listenbrainz",
        Some(&json!({"token":"good"})),
        200,
    )
    .await;
    let account: Uuid = sqlx::query_scalar("SELECT id FROM accounts WHERE username='listener'")
        .fetch_one(&db)
        .await
        .unwrap();
    let list = Uuid::now_v7();
    sqlx::query("INSERT INTO lists(origin,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,id,account_id,type,name) VALUES('saved',false,'off',false,now(),'{}',false,$1,$2,'playlist','Road')")
        .bind(list)
        .bind(account)
        .execute(&db)
        .await
        .unwrap();
    arrange(&db, list, &[songs[0], songs[1], songs[4]]).await;

    // A new playlist there receives the songs that it can hold.
    let linked = api
        .request(
            Method::PUT,
            &format!("/v1/playlists/{list}/sync"),
            Some(&json!({})),
            200,
        )
        .await["sync"]
        .take();
    assert_eq!(linked["mode"], "sync");
    assert_eq!(linked["error"], Value::Null, "{linked}");
    assert_eq!(linked["songs"], 3);
    assert_eq!(linked["not_sent"], 1);
    let id = linked["remote_id"].as_str().unwrap().to_owned();
    assert_eq!(remote(&shared, &id), [mbid(1), mbid(2)]);

    // Additions there arrive here. A song that the library lacks is listed.
    set(&shared, &id, &[1, 2, 3, 9]);
    let status = sync(&api, list).await;
    assert_eq!(
        here(&db, list).await,
        ["Song 1", "Song 2", "Song 5", "Song 3"]
    );
    assert_eq!(
        missing(&status),
        [(mbid(9), "Song 9".into(), "Artist".into())]
    );
    assert_eq!(
        (status["songs"].as_u64(), status["not_sent"].as_u64()),
        (Some(4), Some(1))
    );

    // A removal here reaches the service. The missing song stays there.
    arrange(&db, list, &[songs[1], songs[2], songs[4]]).await;
    let status = sync(&api, list).await;
    assert_eq!(remote(&shared, &id), [mbid(2), mbid(3), mbid(9)]);
    assert_eq!(missing(&status).len(), 1);

    // A removal there reaches the list here.
    set(&shared, &id, &[3, 9]);
    sync(&api, list).await;
    assert_eq!(here(&db, list).await, ["Song 3", "Song 5"]);

    // Both changed: additions of both sides stay.
    arrange(&db, list, &[songs[2], songs[4], songs[3]]).await;
    set(&shared, &id, &[3, 9, 1]);
    sync(&api, list).await;
    let both = here(&db, list).await;
    assert_eq!(both, ["Song 3", "Song 1", "Song 5", "Song 4"]);
    assert_eq!(remote(&shared, &id), [mbid(3), mbid(9), mbid(1), mbid(4)]);

    // An empty answer removes nothing.
    set(&shared, &id, &[]);
    let status = sync(&api, list).await;
    assert_eq!(status["error"], "remote_emptied");
    assert_eq!(here(&db, list).await, both);
    set(&shared, &id, &[3, 9, 1, 4]);

    // A title that was deleted here is missing, not removed by the listener.
    sqlx::query("DELETE FROM entities WHERE id=$1")
        .bind(songs[3])
        .execute(&db)
        .await
        .unwrap();
    let status = sync(&api, list).await;
    assert_eq!(remote(&shared, &id), [mbid(3), mbid(9), mbid(1), mbid(4)]);
    let lost: Vec<String> = missing(&status).into_iter().map(|song| song.0).collect();
    assert_eq!(lost, [mbid(9), mbid(4)]);

    // A generated playlist is followed. A song added here stays.
    let weekly = Uuid::new_v4().to_string();
    {
        let mut stand_in = shared.lock().unwrap();
        stand_in.playlists.insert(
            weekly.clone(),
            Playlist {
                title: "Weekly".into(),
                creator: "listenbrainz".into(),
                tracks: vec![mbid(1), mbid(2)],
                ..Playlist::default()
            },
        );
        stand_in.generated.push(weekly.clone());
    }
    let followed = Uuid::now_v7();
    api.request(
        Method::POST,
        "/v1/account/scrobbling/listenbrainz/playlists",
        Some(&json!({"remote_id": weekly, "op_id": followed})),
        200,
    )
    .await;
    assert_eq!(here(&db, followed).await, ["Song 1", "Song 2"]);
    arrange(&db, followed, &[songs[0], songs[1], songs[4]]).await;
    set(&shared, &weekly, &[3]);
    let status = sync(&api, followed).await;
    assert_eq!(status["mode"], "follow");
    assert_eq!(here(&db, followed).await, ["Song 3", "Song 5"]);
    set(&shared, &weekly, &[2, 3]);
    sync(&api, followed).await;
    assert_eq!(here(&db, followed).await, ["Song 2", "Song 3", "Song 5"]);
    assert_eq!(remote(&shared, &weekly), [mbid(2), mbid(3)]);
    let offered = api
        .get("/v1/account/scrobbling/listenbrainz/playlists")
        .await;
    assert_eq!(offered["generated"][0]["playlist_id"], followed.to_string());

    // Unlinking and disconnecting keep the lists.
    api.request(
        Method::DELETE,
        &format!("/v1/playlists/{list}/sync"),
        None,
        204,
    )
    .await;
    let status = api.get(&format!("/v1/playlists/{list}/sync")).await;
    assert_eq!(status, json!({"sync": null}));
    api.request(
        Method::DELETE,
        "/v1/account/scrobbling/listenbrainz",
        None,
        204,
    )
    .await;
    let status = api.get(&format!("/v1/playlists/{followed}/sync")).await;
    assert_eq!(status, json!({"sync": null}));
    assert!(!here(&db, followed).await.is_empty());

    server.stop().await;
}

/// The old links move to the new tables: one followed both ways, one followed,
/// one generated, and one whose stored state has no songs.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn old_playlist_links_move() {
    let pg = Postgres::start().await;
    let (url, _) = pg.empty_database("backend").await;
    // Exercise the original public migration, before the schema transfer.
    let db = sqlx::PgPool::connect(url.split('?').next().unwrap())
        .await
        .unwrap();
    let folder = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"));
    let mut migrator = sqlx::migrate::Migrator::new(folder).await.unwrap();
    let all = migrator.migrations.to_vec();
    // Those after the links build on them.
    migrator.migrations = all
        .iter()
        .take_while(|migration| migration.description != "service links")
        .cloned()
        .collect::<Vec<_>>()
        .into();
    migrator.run(&db).await.unwrap();
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(username,password_hash) VALUES('owner','x') RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let recording = Uuid::new_v4().to_string();
    let songs = json!({"name":"Mix","description":"",
        "slots":[{"key":recording,"id":Uuid::new_v4(),"added":false},
                 {"key":"local:gone","id":Uuid::new_v4(),"added":true}],
        "missing":[{"recording_mbid":recording,"title":"Lost","artist":"Band"}]});
    for (name, follow, series, state) in [
        ("Both", false, None, songs.clone()),
        ("Followed", true, None, songs.clone()),
        ("Weekly", true, Some("weekly-jams"), songs.clone()),
        (
            "Bare",
            false,
            None,
            json!({"name":"Bare","slots":null,"missing":null}),
        ),
    ] {
        sqlx::query(
            "WITH list AS (INSERT INTO lists(account_id,type,name)
                VALUES($1,'playlist',$2) RETURNING id)
             INSERT INTO playlist_links(list_id,service,remote_id,follow,series,state)
             SELECT id,'listenbrainz',gen_random_uuid(),$3,$4,$5 FROM list",
        )
        .bind(account)
        .bind(name)
        .bind(follow)
        .bind(series)
        .bind(state)
        .execute(&db)
        .await
        .unwrap();
    }
    migrator.migrations = all.into();
    migrator.run(&db).await.unwrap();
    let moved: Vec<(String, String, bool, i64)> = sqlx::query_as(
        "SELECT l.name,k.direction,k.generated,
            (SELECT count(*) FROM list_link_items i WHERE i.link_id=k.id AND i.state='missing')
         FROM list_links k JOIN lists l ON l.id=k.list_id ORDER BY l.name",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    let expected = [
        ("Bare", "both", false, 0),
        ("Both", "both", false, 1),
        ("Followed", "in", false, 1),
        ("Weekly", "in", true, 1),
    ];
    assert_eq!(
        moved,
        expected.map(|(name, direction, generated, missing)| (
            name.to_owned(),
            direction.to_owned(),
            generated,
            missing
        ))
    );
    let title: String = sqlx::query_scalar("SELECT DISTINCT title FROM list_link_items")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(title, "Lost");

    // A change of a link moves "playlists" of its account and of no other.
    sqlx::query("INSERT INTO accounts(username,password_hash) VALUES('other','x')")
        .execute(&db)
        .await
        .unwrap();
    let marks = async || -> Vec<(String, String, i64)> {
        sqlx::query_as(
            "SELECT a.username,m.section,m.revision FROM profile_marks m
             JOIN accounts a ON a.id=m.account_id ORDER BY 1,2",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    let playlists = |marks: &[(String, String, i64)]| {
        marks
            .iter()
            .find(|mark| mark.0 == "owner" && mark.1 == "playlists")
            .map_or(0, |mark| mark.2)
    };
    let before = marks().await;
    sqlx::query("UPDATE list_links SET synced_at=now(),attempted_at=now(),remote_changed_at=now()")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(marks().await, before);
    sqlx::query("UPDATE list_links SET direction='in' WHERE direction='both'")
        .execute(&db)
        .await
        .unwrap();
    let after = marks().await;
    assert_eq!(playlists(&after), playlists(&before) + 1);
    let others = |marks: Vec<(String, String, i64)>| {
        marks
            .into_iter()
            .filter(|mark| !(mark.0 == "owner" && mark.1 == "playlists"))
            .collect::<Vec<_>>()
    };
    assert_eq!(others(after), others(before));
}
