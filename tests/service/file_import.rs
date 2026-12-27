//! Playlists from a file: the preview, the import, and a song that arrives later.
use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use super::plex_import::{here, song, states, visible_tracks};
use super::support::{Api, Postgres, Service, eventually};

const FILES: &str = "/v1/services/file/runs";

async fn finished(api: &Api<'_>, started: &Value) -> Value {
    let path = format!("{FILES}/{}", started["id"].as_str().unwrap());
    eventually("run finished", async || {
        let run = api.get(&path).await;
        (run["state"] != "running").then_some(run)
    })
    .await
}

async fn preview(api: &Api<'_>, name: &str, text: &str) -> Value {
    let started = api
        .upload(&format!("{FILES}?name={name}"), text.as_bytes(), 202)
        .await;
    finished(api, &started).await
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn playlists_from_files() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner_login = service.create_account("owner", true).await;
    let other_login = service.create_account("other", false).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner_login).await;
    let other = Api::login(&service, &server, &other_login).await;
    let temp = tempfile::tempdir().unwrap();
    let music = temp.path().canonicalize().unwrap().join("Music");
    for number in 1..=2 {
        song(&music, number).await;
    }
    let library = api
        .request(
            Method::POST,
            "/v1/admin/libraries",
            Some(
                &json!({"name":"music","kind":"music","paths":[{"storage":"local","path":music}]}),
            ),
            201,
        )
        .await;
    let scans = format!(
        "/v1/admin/libraries/{}/scans",
        library["id"].as_str().unwrap()
    );
    service.cli(&["user", "grant", "owner", "music"]).await;
    let worker = service.start("worker").await;
    api.request(Method::POST, &scans, Some(&json!({})), 202)
        .await;
    visible_tracks(&db, 2).await;

    // Song 3 is not here yet. The shop names song 1 and its artists in its own way.
    let spotify = json!({"playlists": [
        {"name": "Road", "items": [
            {"track": {"trackName": "Song 3", "artistName": "Artist", "albumName": "Record"}},
            {"track": {"trackName": "Song 1 - 2011 Remaster", "artistName": "Artist, Guest",
                "albumName": "Record"}},
            {"track": {"trackName": "Song 2 - Live", "artistName": "Artist", "albumName": "Tour"}},
            {"track": {"trackName": "Song 2", "artistName": "Artist", "albumName": "Record"}},
        ]},
        {"name": "Nothing", "items": []},
    ]});
    let seen = preview(&api, "Playlist1.json", &spotify.to_string()).await;
    assert_eq!(seen["state"], "done");
    let road = &seen["lists"][0];
    assert_eq!(road["name"], "Road");
    assert_eq!(
        (&road["found"], &road["missing"]),
        (&json!(2), &json!(2)),
        "{road}"
    );
    assert_eq!(seen["lists"][1]["error"], "empty");
    let run = seen["id"].as_str().unwrap();
    let remote = road["remote_id"].as_str().unwrap();
    // Nothing is made before the import, and another account sees nothing.
    let lists: i64 = sqlx::query_scalar("SELECT count(*) FROM list_links")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(lists, 0);
    other
        .request(Method::GET, &format!("{FILES}/{run}"), None, 404)
        .await;
    let items = format!("{FILES}/{run}/lists/{remote}/items");
    assert_eq!(
        states(&api.get(&items).await),
        ["missing", "found", "missing", "found"]
    );
    // The live song is left out by hand, and that goes into the playlist.
    api.request(
        Method::PUT,
        &format!("{items}/2"),
        Some(&json!({"choice": "left_out"})),
        200,
    )
    .await;

    let list = Uuid::new_v4();
    let body = json!({"lists": [
        {"remote_id": remote, "target": {"new": {"op_id": list, "name": "Road"}}},
    ]});
    let import = format!("{FILES}/{run}/import");
    // A second press after a lost answer makes no second playlist.
    for _ in 0..2 {
        let started = api.request(Method::POST, &import, Some(&body), 202).await;
        let done = finished(&api, &started).await;
        assert_eq!(done["lists"][0]["list_id"], json!(list), "{done}");
    }
    assert_eq!(here(&db, list).await, ["Song 1", "Song 2"]);
    let link = api.get(&format!("/v1/lists/{list}/link")).await["link"].take();
    assert_eq!(
        (&link["service"], &link["missing"], &link["left_out"]),
        (&json!("file"), &json!(1), &json!(1))
    );
    // There is nothing to read again.
    api.request(
        Method::POST,
        &format!("/v1/lists/{list}/link/run"),
        None,
        409,
    )
    .await;

    // The missing song takes its place in the order when it arrives.
    song(&music, 3).await;
    api.request(Method::POST, &scans, Some(&json!({})), 202)
        .await;
    visible_tracks(&db, 3).await;
    eventually("missing song found", async || {
        (here(&db, list).await == ["Song 3", "Song 1", "Song 2"]).then_some(())
    })
    .await;
    worker.stop().await;

    // M3U: a path that agrees is enough, without names and lengths. The list
    // from the first file takes the songs of the second.
    let seen = preview(
        &api,
        "evening.m3u8",
        "#EXTM3U\n../Music/Artist/Record/02 Song 2.flac\nNobody/None/x.flac\n",
    )
    .await;
    let evening = &seen["lists"][0];
    assert_eq!(evening["name"], "evening");
    assert_eq!(
        (&evening["found"], &evening["missing"]),
        (&json!(1), &json!(1))
    );
    let started = api
        .request(
            Method::POST,
            &format!("{FILES}/{}/import", seen["id"].as_str().unwrap()),
            Some(&json!({"lists": [
                {"remote_id": evening["remote_id"], "target": {"list_id": list}},
            ]})),
            202,
        )
        .await;
    let done = finished(&api, &started).await;
    assert_eq!(done["lists"][0]["state"], "done", "{done}");
    assert_eq!(here(&db, list).await.len(), 3);

    let refused = api
        .upload(&format!("{FILES}?name=a.txt"), b"hello", 400)
        .await;
    assert_eq!(refused, json!({"code": "no_playlists"}));
}
