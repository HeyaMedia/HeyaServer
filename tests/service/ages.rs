//! An account with an age limit, per route family: no answer names a title
//! that the limit closes.

use std::{collections::HashMap, fs, io::Write, path::Path, time::Duration};

use axum::{
    Json, Router,
    extract::{Path as UrlPath, Query as UrlQuery},
    response::IntoResponse,
    routing::get,
};

use flate2::{Compression, write::GzEncoder};
use reqwest::Method;
use serde_json::{Value, json};
use tokio::process::Command;
use uuid::Uuid;

use super::{
    profile::ops::{event, socket},
    support::{Api, Postgres, Service, command_output, stdout},
};

fn text(value: &Value) -> &str {
    value.as_str().expect("string")
}

const MINE: &str = "list-90fe452f-889f-41a6-a4b4-9dc0ee3a208a";

/// What an answer says of the closed titles: their IDs and their names. An
/// answer to a search repeats what was searched for, so it goes by ID alone.
fn named(path: &str, body: &str, closed: &[Uuid]) -> Vec<String> {
    let mut found: Vec<String> = closed
        .iter()
        .map(Uuid::to_string)
        .filter(|id| body.contains(id))
        .collect();
    if !path.contains("view=search") {
        found.extend(
            ["\"Grown", "\"Adults", "\"Unrated", "\"Closed Person"]
                .into_iter()
                .filter(|name| body.contains(name))
                .map(str::to_owned),
        );
    }
    found
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_age_limit_hides_titles_everywhere() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let folder = tempfile::tempdir().unwrap();
    let (films, shows, more) = (
        folder.path().join("films"),
        folder.path().join("shows"),
        folder.path().join("more"),
    );
    for file in [
        films.join("Young (2000)/Young (2000).mkv"),
        films.join("Grown (2001)/Grown (2001).mkv"),
        films.join("Grown (2001)/Behind The Scenes/Making.mkv"),
        films.join("Unrated (2002)/Unrated (2002).mkv"),
        films.join("Twin (2003)/Twin (2003).mkv"),
        more.join("Twin (2003)/Twin (2003).mkv"),
        shows.join("Adults/Season 01/Adults S01E01.mkv"),
    ] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, b"not a video").unwrap();
    }
    for (name, kind, path) in [
        ("films", "movies", &films),
        ("shows", "tv", &shows),
        ("more", "movies", &more),
    ] {
        service
            .cli(&["library", "add", name, kind, path.to_str().unwrap()])
            .await;
        service.cli(&["library", "scan", name]).await;
        service.cli(&["user", "grant", "viewer", name]).await;
    }
    let in_library = async |title: &str, kind: &str, library: &str| -> Uuid {
        sqlx::query_scalar(
            "SELECT e.id FROM entities e JOIN libraries l ON l.id=e.library_id
             WHERE e.title=$1 AND e.kind=$2 AND l.name=$3",
        )
        .bind(title)
        .bind(kind)
        .bind(library)
        .fetch_one(&db)
        .await
        .unwrap()
    };
    let young = in_library("Young", "movie", "films").await;
    let grown = in_library("Grown", "movie", "films").await;
    let unrated = in_library("Unrated", "movie", "films").await;
    let show = in_library("Adults", "series", "shows").await;
    let twin_closed = in_library("Twin", "movie", "films").await;
    let twin_open = in_library("Twin", "movie", "more").await;
    let episode: Uuid = sqlx::query_scalar("SELECT id FROM entities WHERE kind='episode'")
        .fetch_one(&db)
        .await
        .unwrap();

    // The ages as ratings would give them: a show passes its age down.
    for (id, age) in [
        (young, 7_i16),
        (grown, 17),
        (show, 17),
        (twin_closed, 17),
        (twin_open, 7),
    ] {
        sqlx::query(
            "WITH RECURSIVE tree AS (
                SELECT id FROM entities WHERE id=$1
                UNION ALL SELECT e.id FROM entities e JOIN tree t ON e.parent_id=t.id
             ) UPDATE entities SET min_age=$2 WHERE id IN (SELECT id FROM tree)",
        )
        .bind(id)
        .bind(age)
        .execute(&db)
        .await
        .unwrap();
    }

    // The show has a schedule: one episode that aired and is not here, and one
    // to come.
    let key = format!("{:032x}", 1);
    let day = |days: i64| (chrono::Utc::now() + chrono::Duration::days(days)).date_naive();
    let archive_folder = data.path().join("metadata").join(&key[30..]);
    fs::create_dir_all(&archive_folder).unwrap();
    let file = fs::File::create(archive_folder.join(format!("{key}.json.gz"))).unwrap();
    let mut archive = GzEncoder::new(file, Compression::fast());
    let document = json!({
        "record": {"detail": {"data": {"broadcast": {
            "previous": {"date": day(-4), "season": 1, "number": 2, "title": "Gone"},
            "next": {"date": day(5), "season": 1, "number": 3, "title": "Next"}
        }}}},
        "season_lists": [{"number": 1, "episodes": [
            {"number": 1, "date": day(-11), "title": "First", "id": null},
            {"number": 2, "date": day(-4), "title": "Gone", "id": null},
            {"number": 3, "date": day(5), "title": "Next", "id": null}
        ]}]
    });
    archive.write_all(document.to_string().as_bytes()).unwrap();
    archive.finish().unwrap();

    // The same records as a provider would give them. The two Twins are copies.
    let record = |n: u128| Uuid::from_u128(0xf000_0000 + n);
    for (id, provider, document) in [
        (young, record(1), None),
        (grown, record(2), None),
        (show, record(3), Some(&key)),
        (twin_closed, record(4), None),
        (twin_open, record(4), None),
    ] {
        sqlx::query(
            "INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key,document_key,language)
             VALUES($1,'ready',$2,$3,'en-US')
             ON CONFLICT(entity_id) DO UPDATE SET match_state='ready',
               provider_entity_key=excluded.provider_entity_key,document_key=excluded.document_key",
        )
        .bind(id)
        .bind(provider)
        .bind(document)
        .execute(&db)
        .await
        .unwrap();
    }
    sqlx::query("SELECT entity_copies_refresh($1)")
        .bind(vec![twin_closed, twin_open])
        .execute(&db)
        .await
        .unwrap();

    // A person in both kinds of film and one who is only in a closed one.
    let both = Uuid::from_u128(0xa1);
    let hidden_person = Uuid::from_u128(0xa2);
    for (id, name) in [(both, "Both Person"), (hidden_person, "Closed Person")] {
        sqlx::query("INSERT INTO people(id,name) VALUES($1,$2)")
            .bind(id)
            .bind(name)
            .execute(&db)
            .await
            .unwrap();
    }
    for (title, person) in [(young, both), (grown, both), (grown, hidden_person)] {
        sqlx::query("INSERT INTO item_credits(credit_type,ordinal,entity_id,person_id,role) VALUES('person',0,$1,$2,'cast')")
            .bind(title)
            .bind(person)
            .execute(&db)
            .await
            .unwrap();
    }

    // A collection with a viewing order, which names titles by their records.
    let collection = Uuid::from_u128(0xc1);
    let order = Uuid::from_u128(0xc2);
    sqlx::query("INSERT INTO lists(origin,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,id,type,name) VALUES('saved',false,'off',false,now(),ARRAY[]::text[],false,$1,'collection','Both Ages')")
        .bind(collection)
        .execute(&db)
        .await
        .unwrap();
    for (position, film) in [young, grown].into_iter().enumerate() {
        sqlx::query(
            "INSERT INTO list_items(origin,queue_removed,queue_shuffle_added,queue_dj_added,id,list_id,entity_id,position)
             VALUES('saved',false,false,false,gen_random_uuid(),$1,$2,$3)",
        )
        .bind(collection)
        .bind(film)
        .bind(position as i32)
        .execute(&db)
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO collection_orders(category,id,list_id,position,name) VALUES('viewing',$1,$2,0,'In order')")
        .bind(order)
        .bind(collection)
        .execute(&db)
        .await
        .unwrap();
    for (position, film, title) in [(0, record(1), "Young"), (1, record(2), "Grown")] {
        sqlx::query(
            "INSERT INTO collection_slots(category,view_order_id,position,record,kind,title)
             VALUES('viewing',$1,$2,$3,'movie',$4)",
        )
        .bind(order)
        .bind(position)
        .bind(film)
        .bind(title)
        .execute(&db)
        .await
        .unwrap();
    }

    let closed_files: Vec<Uuid> = sqlx::query_scalar(
        "SELECT f.id FROM library_files f JOIN libraries l ON l.id=f.library_id
         WHERE f.path LIKE '%Grown%' OR f.path LIKE '%Adults%' OR f.path LIKE '%Unrated%'
            OR (f.path LIKE '%Twin%' AND l.name='films')",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(closed_files.len(), 5);

    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner).await;
    let viewer = Api::login(&service, &server, &viewer).await;
    let account = text(&viewer.get("/v1/sessions/current").await["id"]).to_owned();
    let user = format!("/v1/admin/users/{account}");

    // What the account did before it had a limit.
    for id in [grown, episode, young] {
        let body = json!({"position":5000,"unit":"ms"});
        viewer
            .send_status(
                Method::PUT,
                &format!("/v1/items/{id}/progress"),
                Some(&body),
            )
            .await;
        sqlx::query(
            "INSERT INTO play_events(account_id,entity_id,started_at,last_at,played_ms,completed)
             VALUES($1,$2,now(),now(),60000,true)",
        )
        .bind(Uuid::parse_str(&account).unwrap())
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    }
    let everything =
        json!({young.to_string(): true, grown.to_string(): true, show.to_string(): true});
    for (section, set) in [
        ("saved", everything),
        (
            "lists",
            json!({MINE:{"name":"Mine","items":[young, grown]}}),
        ),
    ] {
        let path = format!("/v1/profile/{section}");
        let body = json!({"revision":viewer.get(&path).await["revision"],"set":set});
        viewer.request(Method::PATCH, &path, Some(&body), 200).await;
    }

    // An administrator and an account that edits cannot have a limit.
    let owner_id = text(&owner.get("/v1/sessions/current").await["id"]).to_owned();
    let limit = |show: bool| json!({"age":{"max_age":12,"show_unrated":show}});
    let refused = owner
        .request(
            Method::PATCH,
            &format!("/v1/admin/users/{owner_id}"),
            Some(&limit(false)),
            400,
        )
        .await;
    assert_eq!(refused["code"], "admin_limit");
    let editing = json!({"age":{"max_age":12,"show_unrated":false},
        "permissions":{"may_download":true,"may_edit_metadata":true,"may_see_activity":false,"may_translate":true,"may_fetch_subtitles":true}});
    let refused = owner
        .request(Method::PATCH, &user, Some(&editing), 400)
        .await;
    assert_eq!(refused["code"], "age_excludes_editing");

    let smart = "/v1/browse?view=smart&rules=%7B%22media%22%3A%22movies%22%7D";
    let lists = [
        "/v1/browse?view=library&group=movies".to_owned(),
        "/v1/browse?view=library&group=tv".to_owned(),
        "/v1/browse?view=dashboard&group=movies".to_owned(),
        "/v1/browse?view=dashboard&group=tv".to_owned(),
        "/v1/browse?view=home".to_owned(),
        "/v1/browse?view=search&q=Grown".to_owned(),
        "/v1/browse?view=search&q=Unrated".to_owned(),
        "/v1/browse?view=search&q=Adults".to_owned(),
        "/v1/browse?view=search&q=Both".to_owned(),
        "/v1/browse?view=search&q=Person".to_owned(),
        "/v1/browse?view=saved".to_owned(),
        "/v1/browse?view=lists".to_owned(),
        format!("/v1/browse?view=saved&list={MINE}"),
        smart.to_owned(),
        format!("/v1/browse?view=detail&id={young}"),
        format!("/v1/browse?view=person&person={both}"),
        format!("/v1/people/{both}"),
        format!("/v1/collections/{collection}/orders"),
        "/v1/items?limit=100".to_owned(),
        "/v1/items?continuing=true".to_owned(),
        "/v1/profile/history".to_owned(),
        "/v1/profile/plays".to_owned(),
        "/v1/profile/stats?days=30".to_owned(),
        "/v1/profile/changes".to_owned(),
        "/v1/profile/saved".to_owned(),
        "/v1/profile/lists".to_owned(),
        "/v1/upcoming".to_owned(),
        format!("/v1/upcoming/calendar?from={}&to={}", day(-14), day(14)),
        format!("/v1/libraries/{}/missing", {
            let id: Uuid = sqlx::query_scalar("SELECT id FROM libraries WHERE name='shows'")
                .fetch_one(&db)
                .await
                .unwrap();
            id
        }),
    ];
    let closed = [grown, unrated, show, episode, twin_closed];

    // Which of them name a closed title without a limit: those prove something.
    let mut blind = Vec::new();
    for path in &lists {
        let body = viewer.get(path).await.to_string();
        if named(path, &body, &closed).is_empty() {
            blind.push(path.clone());
        }
    }

    // What an account may see is part of `grants`: a client drops kept pages.
    let revision = async || viewer.get("/v1/browse/revision").await;
    let grants = async || revision().await["grants"].clone();
    let unlimited = grants().await;
    assert_eq!(revision().await["age_limited"], false);
    owner
        .request(Method::PATCH, &user, Some(&limit(false)), 204)
        .await;
    let limited = grants().await;
    assert_ne!(limited, unlimited);
    assert_eq!(revision().await["age_limited"], true);

    let mut open = Vec::new();
    for path in &lists {
        let body = viewer.get(path).await.to_string();
        let found = named(path, &body, &closed);
        if !found.is_empty() {
            open.push(format!("{path} {found:?}"));
        }
    }
    assert_eq!(open, Vec::<String>::new(), "routes that name closed titles");
    println!("routes that named no closed title without a limit: {blind:#?}");

    // Live events: a later event names the titles that were added.
    let mut events = viewer.open("/v1/events?catalog=true").await;
    events.chunk().await.unwrap().expect("the first event");
    sqlx::query("UPDATE entities SET added_at=now() WHERE id=ANY($1)")
        .bind(vec![young, grown])
        .execute(&db)
        .await
        .unwrap();
    let mut added = String::new();
    while !added.contains(&young.to_string()) {
        let part = tokio::time::timeout(Duration::from_secs(20), events.chunk())
            .await
            .expect("an event in time");
        added.push_str(&String::from_utf8_lossy(&part.unwrap().expect("an event")));
    }
    assert_eq!(named("events", &added, &closed), Vec::<String>::new());
    drop(events);

    // The open copy of a title stands for it.
    let movies = viewer.get(&lists[0]).await.to_string();
    assert!(movies.contains(&young.to_string()));
    assert!(movies.contains(&twin_open.to_string()));
    let libraries = viewer.get("/v1/libraries").await;
    let mut roots: Vec<i64> = libraries
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["roots"].as_i64().unwrap())
        .collect();
    roots.sort();
    assert_eq!(roots, [0, 1, 1]);

    // The same answer as for a title that does not exist.
    let mut wrong = Vec::new();
    let mut gone = Vec::new();
    for id in closed {
        for path in [
            format!("/v1/items/{id}"),
            format!("/v1/browse?view=detail&id={id}"),
            format!("/v1/items/{id}/artwork/poster"),
            format!("/v1/items/{id}/backdrops"),
            format!("/v1/items/{id}/chapters"),
            format!("/v1/items/{id}/similar"),
            format!("/v1/items/{id}/subtitles"),
        ] {
            gone.push((Method::GET, path, None));
        }
        gone.push((
            Method::PUT,
            format!("/v1/items/{id}/watched"),
            Some(json!({"finished":true})),
        ));
    }
    for file in closed_files {
        gone.push((Method::POST, format!("/v1/files/{file}/ticket"), None));
        gone.push((Method::GET, format!("/v1/files/{file}/content"), None));
        gone.push((
            Method::POST,
            format!("/v1/files/{file}/plan"),
            Some(json!({})),
        ));
        gone.push((
            Method::POST,
            format!("/v1/files/{file}/playback"),
            Some(json!({})),
        ));
    }
    gone.push((
        Method::PUT,
        format!("/v1/items/{grown}/progress"),
        Some(json!({"position":6000,"unit":"ms"})),
    ));
    gone.push((Method::GET, format!("/v1/series/{show}/missing"), None));
    gone.push((Method::GET, format!("/v1/people/{hidden_person}"), None));
    for (method, path, body) in gone {
        let status = viewer
            .send_status(method.clone(), &path, body.as_ref())
            .await;
        if status != 404 {
            wrong.push(format!("{method} {path} {status}"));
        }
    }
    assert_eq!(wrong, Vec::<String>::new(), "answers other than 404");

    // Unrated titles open on their own, without opening the rated ones.
    owner
        .request(Method::PATCH, &user, Some(&limit(true)), 204)
        .await;
    assert_ne!(grants().await, limited, "unrated titles came in");
    viewer.get(&format!("/v1/items/{unrated}")).await;
    let path = format!("/v1/items/{grown}");
    assert_eq!(viewer.send_status(Method::GET, &path, None).await, 404);

    // Lifting it gives everything back.
    let none = json!({"age":{"max_age":null,"show_unrated":false}});
    owner.request(Method::PATCH, &user, Some(&none), 204).await;
    assert_eq!(grants().await, unlimited);
    assert_eq!(revision().await["age_limited"], false);
    viewer.get(&path).await;
    server.stop().await;
}

/// Five seconds of test picture and tone, so that the files can be played.
async fn media(sample: &Path) {
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=s=320x240:r=10:d=5",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=5",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-movflags",
            "+faststart",
        ])
        .arg(sample);
    stdout(
        command_output(ffmpeg, Duration::from_secs(20)).await,
        "generate video fixture",
        true,
    );
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, and FFmpeg"]
async fn an_age_limit_holds_while_playing() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let folder = tempfile::tempdir().unwrap();
    let sample = folder.path().join("sample.mp4");
    media(&sample).await;
    let (films, shows) = (folder.path().join("films"), folder.path().join("shows"));
    for file in [
        films.join("Young (2000)/Young (2000).mp4"),
        films.join("Grown (2001)/Grown (2001).mp4"),
        films.join("Open (2002)/Open (2002).mp4"),
        shows.join("Adults/Season 01/Adults S01E01.mp4"),
        shows.join("Adults/Season 01/Adults S01E02.mp4"),
    ] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::copy(&sample, file).unwrap();
    }
    for (name, kind, path) in [("films", "movies", &films), ("shows", "tv", &shows)] {
        service
            .cli(&["library", "add", name, kind, path.to_str().unwrap()])
            .await;
        service.cli(&["library", "scan", name]).await;
        service.cli(&["user", "grant", "viewer", name]).await;
        service.cli(&["user", "grant", "owner", name]).await;
    }
    let entity = async |title: &str, kind: &str| -> Uuid {
        sqlx::query_scalar("SELECT id FROM entities WHERE title=$1 AND kind=$2")
            .bind(title)
            .bind(kind)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let young = entity("Young", "movie").await;
    let grown = entity("Grown", "movie").await;
    let open = entity("Open", "movie").await;
    let show = entity("Adults", "series").await;
    let episodes: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM entities WHERE kind='episode'")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(episodes.len(), 2);
    for (id, age) in [(young, 7_i16), (open, 7), (grown, 17), (show, 17)] {
        sqlx::query(
            "WITH RECURSIVE tree AS (
                SELECT id FROM entities WHERE id=$1
                UNION ALL SELECT e.id FROM entities e JOIN tree t ON e.parent_id=t.id
             ) UPDATE entities SET min_age=$2 WHERE id IN (SELECT id FROM tree)",
        )
        .bind(id)
        .bind(age)
        .execute(&db)
        .await
        .unwrap();
    }

    // A viewing order with a closed film and a closed show between two open
    // films.
    let collection = Uuid::from_u128(0xc1);
    let order = Uuid::from_u128(0xc2);
    sqlx::query("INSERT INTO lists(origin,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,id,type,name) VALUES('saved',false,'off',false,now(),ARRAY[]::text[],false,$1,'collection','All Ages')")
        .bind(collection)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO collection_orders(category,id,list_id,position,name) VALUES('viewing',$1,$2,0,'In order')")
        .bind(order)
        .bind(collection)
        .execute(&db)
        .await
        .unwrap();
    for (position, (id, kind)) in [
        (young, "movie"),
        (grown, "movie"),
        (show, "show"),
        (open, "movie"),
    ]
    .into_iter()
    .enumerate()
    {
        let record = Uuid::from_u128(0xf000 + position as u128);
        sqlx::query(
            "INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key,language)
             VALUES($1,'ready',$2,'en-US')
             ON CONFLICT(entity_id) DO UPDATE SET match_state='ready',
               provider_entity_key=excluded.provider_entity_key",
        )
        .bind(id)
        .bind(record)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO list_items(origin,queue_removed,queue_shuffle_added,queue_dj_added,id,list_id,entity_id,position)
             VALUES('saved',false,false,false,gen_random_uuid(),$1,$2,$3)",
        )
        .bind(collection)
        .bind(id)
        .bind(position as i32)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO collection_slots(category,view_order_id,position,record,kind,title)
             VALUES('viewing',$1,$2,$3,$4,'Entry')",
        )
        .bind(order)
        .bind(position as i32)
        .bind(record)
        .bind(kind)
        .execute(&db)
        .await
        .unwrap();
    }

    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner).await;
    let viewer = Api::login(&service, &server, &viewer).await;
    let account = text(&viewer.get("/v1/sessions/current").await["id"]).to_owned();
    let play = |item: Uuid, extra: Value| {
        let mut body = json!({"item":item,"intent":"start",
            "profile":{"preset":"native","hdr":false,"hls":true}});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    let in_order = json!({"context":{"kind":"collection","id":order}});
    let start = async |api: &Api<'_>, item: Uuid, extra: Value| {
        api.request(Method::POST, "/v1/play", Some(&play(item, extra)), 201)
            .await
    };

    // An entry has the length of all its films or episodes, and a closed one
    // is not there.
    sqlx::query(
        "UPDATE entities SET duration_ms=CASE kind WHEN 'episode' THEN 1300000 ELSE 5400000 END
         WHERE kind IN ('movie','episode')",
    )
    .execute(&db)
    .await
    .unwrap();
    let lengths = async || -> Vec<Value> {
        let answer = viewer
            .get(&format!("/v1/collections/{collection}/orders"))
            .await;
        let items = answer["orders"][0]["items"].as_array().unwrap();
        items
            .iter()
            .map(|item| item["duration_ms"].clone())
            .collect()
    };
    assert_eq!(
        lengths().await,
        [5_400_000, 5_400_000, 2_600_000, 5_400_000]
    );

    // A season says its show and number apart, also when no library has it.
    sqlx::query(
        "INSERT INTO collection_slots(category,view_order_id,position,record,kind,title)
         VALUES('viewing',$1,99,gen_random_uuid(),'season','Lost: Found: Season 12')",
    )
    .bind(order)
    .execute(&db)
    .await
    .unwrap();
    let answer = viewer
        .get(&format!("/v1/collections/{collection}/orders"))
        .await;
    let items = answer["orders"][0]["items"].as_array().unwrap();
    assert_eq!(items[4]["show_title"], "Lost: Found");
    assert_eq!(items[4]["season_number"], 12);
    assert_eq!(items[0]["season_number"], Value::Null);
    sqlx::query("DELETE FROM collection_slots WHERE category='viewing' AND view_order_id=$1 AND position=99")
        .bind(order)
        .execute(&db)
        .await
        .unwrap();

    // Without a limit the closed film comes next.
    let first = start(&viewer, young, in_order.clone()).await;
    assert_eq!(first["up_next"]["item"]["id"], json!(grown));

    let limit = json!({"age":{"max_age":12,"show_unrated":false},
        "permissions":{"may_download":true,"may_edit_metadata":false,"may_see_activity":true,"may_translate":true,"may_fetch_subtitles":true}});
    owner
        .request(
            Method::PATCH,
            &format!("/v1/admin/users/{account}"),
            Some(&limit),
            204,
        )
        .await;
    let closed: Vec<Uuid> = [grown, show]
        .into_iter()
        .chain(episodes.iter().copied())
        .collect();
    assert_eq!(lengths().await, [5_400_000, 5_400_000]);
    let none = |answer: &Value| {
        let answer = answer.to_string();
        for id in &closed {
            assert!(!answer.contains(&id.to_string()), "{id} in {answer}");
        }
        assert!(
            !answer.contains("Grown") && !answer.contains("Adults"),
            "{answer}"
        );
    };

    // Next skips the closed film and the closed show.
    let first = start(&viewer, young, in_order).await;
    assert_eq!(first["up_next"]["item"]["id"], json!(open));
    none(&first);
    let next = viewer
        .request(
            Method::POST,
            &format!("/v1/play/{}/next", text(&first["playback"]["id"])),
            Some(&json!({"automatic":false})),
            201,
        )
        .await;
    assert_eq!(next["item"]["id"], json!(open));
    none(&next);
    // A closed title does not start, on its own or as a part of an open one.
    for body in [
        play(grown, json!({})),
        play(show, json!({})),
        play(episodes[0], json!({})),
    ] {
        viewer
            .request(Method::POST, "/v1/play", Some(&body), 404)
            .await;
    }
    let foreign: Uuid = sqlx::query_scalar("SELECT file_id FROM entity_files WHERE entity_id=$1")
        .bind(grown)
        .fetch_one(&db)
        .await
        .unwrap();
    viewer
        .request(
            Method::POST,
            "/v1/play",
            Some(&play(young, json!({"file_id":foreign}))),
            404,
        )
        .await;

    // What others play: a closed title is left out of the activity.
    start(&owner, grown, json!({})).await;
    start(&owner, open, json!({})).await;
    let activity = viewer.get("/v1/admin/playback").await;
    assert!(activity.to_string().contains("Open"), "{activity}");
    none(&activity);

    // Live events carry open titles only.
    let mut socket = socket(&viewer).await;
    event(&mut socket, "resync").await;
    // The listener starts with the first socket and asks for one more resync,
    // which covers what changed before it.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let account = Uuid::parse_str(&account).unwrap();
    let mut change = db.begin().await.unwrap();
    sqlx::query("UPDATE entities SET changed_at=now() WHERE id=ANY($1)")
        .bind(vec![young, grown])
        .execute(&mut *change)
        .await
        .unwrap();
    for id in [young, grown] {
        sqlx::query(
            "INSERT INTO account_items(finished,play_count,continue_hidden,updated_at,position_unknown,of_song,account_id,entity_id,position,position_unit,shelf_changed_at)
             VALUES(false,0,false,now(),false,false,$1,$2,2000,'ms',now())
             ON CONFLICT(account_id,entity_id) DO UPDATE SET position=2000,
               updated_at=now(),shelf_changed_at=now()",
        )
        .bind(account)
        .bind(id)
        .execute(&mut *change)
        .await
        .unwrap();
    }
    change.commit().await.unwrap();
    for kind in ["catalog", "watch"] {
        let delta = event(&mut socket, kind).await;
        assert!(delta.to_string().contains(&young.to_string()), "{delta}");
        none(&delta);
    }
    drop(socket);
    server.stop().await;
}

/// The same request for a closed ID and for one that does not exist.
async fn as_unknown(
    api: &Api<'_>,
    method: Method,
    path: &str,
    closed: &str,
    wrong: &mut Vec<String>,
) {
    let unknown = path.replace(closed, &Uuid::new_v4().to_string());
    let (got, expected) = (
        api.answer(method.clone(), path).await,
        api.answer(method.clone(), &unknown).await,
    );
    if got != expected {
        wrong.push(format!(
            "{method} {path}: {} {} and for no such ID {} {}",
            got.0,
            String::from_utf8_lossy(&got.1),
            expected.0,
            String::from_utf8_lossy(&expected.1)
        ));
    }
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, and FFmpeg"]
async fn a_closed_title_is_as_one_that_does_not_exist() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let limited = service.create_account("limited", false).await;
    let free = service.create_account("free", false).await;
    let folder = tempfile::tempdir().unwrap();
    let sample = folder.path().join("sample.mp4");
    media(&sample).await;
    let (films, shows) = (folder.path().join("films"), folder.path().join("shows"));
    for file in [
        films.join("Young (2000)/Young (2000).mp4"),
        films.join("Grown (2001)/Grown (2001).mp4"),
        shows.join("Adults/Season 01/Adults S01E01.mp4"),
        shows.join("Kids/Season 01/Kids S01E01.mp4"),
    ] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::copy(&sample, file).unwrap();
    }
    fs::write(
        films.join("Grown (2001)/Grown (2001).en.srt"),
        "1\n00:00:00,000 --> 00:00:02,000\nHello\n",
    )
    .unwrap();
    for (name, kind, path) in [("films", "movies", &films), ("shows", "tv", &shows)] {
        service
            .cli(&["library", "add", name, kind, path.to_str().unwrap()])
            .await;
        service.cli(&["library", "scan", name]).await;
        service.cli(&["user", "grant", "limited", name]).await;
        service.cli(&["user", "grant", "free", name]).await;
    }
    let entity = async |title: &str, kind: &str| -> Uuid {
        sqlx::query_scalar("SELECT id FROM entities WHERE title=$1 AND kind=$2")
            .bind(title)
            .bind(kind)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let young = entity("Young", "movie").await;
    let grown = entity("Grown", "movie").await;
    let adults = entity("Adults", "series").await;
    let kids = entity("Kids", "series").await;
    for (id, age) in [(young, 7_i16), (kids, 7), (grown, 17), (adults, 17)] {
        sqlx::query(
            "WITH RECURSIVE tree AS (
                SELECT id FROM entities WHERE id=$1
                UNION ALL SELECT e.id FROM entities e JOIN tree t ON e.parent_id=t.id
             ) UPDATE entities SET min_age=$2 WHERE id IN (SELECT id FROM tree)",
        )
        .bind(id)
        .bind(age)
        .execute(&db)
        .await
        .unwrap();
    }

    // Both shows miss the second episode.
    let day = |days: i64| (chrono::Utc::now() + chrono::Duration::days(days)).date_naive();
    for (n, show) in [(1, adults), (2, kids)] {
        let key = format!("{n:032x}");
        let folder = data.path().join("metadata").join(&key[30..]);
        fs::create_dir_all(&folder).unwrap();
        let file = fs::File::create(folder.join(format!("{key}.json.gz"))).unwrap();
        let mut archive = GzEncoder::new(file, Compression::fast());
        let document = json!({
            "record": {"detail": {"data": {"seasons": 1, "broadcast": {
                "previous": {"date": day(-4), "season": 1, "number": 2, "title": "Gone"}
            }}}},
            "season_lists": [{"number": 1, "episodes": [
                {"number": 1, "date": day(-11), "title": "First", "id": null},
                {"number": 2, "date": day(-4), "title": "Gone", "id": null}
            ]}]
        });
        archive.write_all(document.to_string().as_bytes()).unwrap();
        archive.finish().unwrap();
        sqlx::query(
            "INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key,document_key,language)
             VALUES($1,'ready',$2,$3,'en-US')
             ON CONFLICT(entity_id) DO UPDATE SET match_state='ready',
               provider_entity_key=excluded.provider_entity_key,document_key=excluded.document_key",
        )
        .bind(show)
        .bind(Uuid::from_u128(0xf000 + n))
        .bind(&key)
        .execute(&db)
        .await
        .unwrap();
    }
    let person = Uuid::from_u128(0xa2);
    sqlx::query("INSERT INTO people(id,name) VALUES($1,'Closed Person')")
        .bind(person)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO item_credits(credit_type,ordinal,entity_id,person_id,role) VALUES('person',0,$1,$2,'cast')")
        .bind(grown)
        .bind(person)
        .execute(&db)
        .await
        .unwrap();
    let shows_library: Uuid = sqlx::query_scalar("SELECT id FROM libraries WHERE name='shows'")
        .fetch_one(&db)
        .await
        .unwrap();
    let file: Uuid = sqlx::query_scalar("SELECT file_id FROM entity_files WHERE entity_id=$1")
        .bind(grown)
        .fetch_one(&db)
        .await
        .unwrap();

    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner).await;
    let limited = Api::login(&service, &server, &limited).await;
    let free = Api::login(&service, &server, &free).await;
    let account = text(&limited.get("/v1/sessions/current").await["id"]).to_owned();

    // Both watched the closed film before the limit, and hold its addresses.
    for (api, name) in [(&limited, "limited"), (&free, "free")] {
        let body = json!({"position":2000,"unit":"ms"});
        api.send_status(
            Method::PUT,
            &format!("/v1/items/{grown}/progress"),
            Some(&body),
        )
        .await;
        sqlx::query(
            "INSERT INTO play_events(account_id,entity_id,started_at,last_at,played_ms,completed)
             SELECT id,$1,now(),now(),60000,true FROM accounts WHERE username=$2",
        )
        .bind(grown)
        .bind(name)
        .execute(&db)
        .await
        .unwrap();
    }
    let play = json!({"item":grown,"intent":"start",
        "profile":{"preset":"native","hdr":false,"hls":true}});
    let playing = limited
        .request(Method::POST, "/v1/play", Some(&play), 201)
        .await;
    let session = text(&playing["playback"]["id"]).to_owned();
    let stream = text(&playing["playback"]["url"]).to_owned();
    let ticket = stream.split_once("ticket=").expect("a ticket").1.to_owned();
    assert_eq!(limited.answer(Method::GET, &stream).await.0, 200);

    let limit = json!({"age":{"max_age":12,"show_unrated":false}});
    owner
        .request(
            Method::PATCH,
            &format!("/v1/admin/users/{account}"),
            Some(&limit),
            204,
        )
        .await;

    // History, person search and the library's missing list, each with a
    // closed title that the account without a limit gets.
    let lists = [
        ("/v1/profile/plays".to_owned(), grown),
        ("/v1/browse?view=search&q=Closed".to_owned(), person),
        (format!("/v1/libraries/{shows_library}/missing"), adults),
    ];
    for (path, closed) in &lists {
        let all = free.get(path).await.to_string();
        assert!(
            all.contains(&closed.to_string()),
            "{path} without a limit: {all}"
        );
        let own = limited.get(path).await.to_string();
        assert!(
            !own.contains(&closed.to_string()),
            "{path} names a closed one: {own}"
        );
    }
    let own = limited.get(&lists[2].0).await.to_string();
    assert!(own.contains(&kids.to_string()), "the open show: {own}");
    // The listening history holds no films or episodes for anybody.
    for api in [&limited, &free] {
        let history = api.get("/v1/profile/history").await;
        assert_eq!(history["entries"], json!([]));
    }

    // Every direct address answers as for an ID that does not exist.
    let mut wrong = Vec::new();
    let item = grown.to_string();
    for path in [
        format!("/v1/items/{item}"),
        format!("/v1/browse?view=detail&id={item}"),
        format!("/v1/items/{item}/artwork/poster"),
        format!("/v1/items/{item}/artwork/poster/palette"),
        format!("/v1/items/{item}/backdrops"),
        format!("/v1/items/{item}/subtitles"),
        format!("/v1/items/{item}/subtitles?file={file}"),
        format!("/v1/items/{item}/chapters"),
    ] {
        as_unknown(&limited, Method::GET, &path, &item, &mut wrong).await;
    }
    let address = file.to_string();
    for (method, path) in [
        (Method::POST, format!("/v1/files/{address}/ticket")),
        (Method::GET, format!("/v1/files/{address}/content")),
        (
            Method::GET,
            format!("/v1/files/{address}/content?ticket={ticket}"),
        ),
        (Method::GET, format!("/v1/files/{address}/artwork")),
        (Method::GET, format!("/v1/files/{address}/preview?at_ms=0")),
    ] {
        as_unknown(&limited, method, &path, &address, &mut wrong).await;
    }
    // The missing episodes of one series.
    let show = adults.to_string();
    let path = format!("/v1/series/{show}/missing");
    assert!(free.get(&path).await.to_string().contains("\"Gone\""));
    as_unknown(&limited, Method::GET, &path, &show, &mut wrong).await;
    // The stream and its subtitles, asked for with the address from before.
    for path in [
        format!("/v1/playback/{session}"),
        format!("/v1/playback/{session}/index.m3u8?ticket={ticket}"),
        format!("/v1/playback/{session}/stream.mp4?ticket={ticket}"),
        format!("/v1/playback/{session}/subtitles.vtt?ticket={ticket}"),
        format!("/v1/playback/{session}/subtitles.json?ticket={ticket}"),
    ] {
        as_unknown(&limited, Method::GET, &path, &session, &mut wrong).await;
    }
    let gone = limited.answer(Method::GET, &stream).await.0;
    assert_eq!(gone, 404, "the stream from before the limit");
    assert_eq!(wrong, Vec::<String>::new());
    server.stop().await;
}

/// The record of a film in the provider's catalog.
fn member(tmdb: u64) -> Uuid {
    Uuid::from_u128(0xf000_0000 + u128::from(tmdb))
}

/// A metadata service with one film collection of four films.
async fn collection_service() -> String {
    async fn record(UrlPath(id): UrlPath<Uuid>) -> impl IntoResponse {
        (
            [("etag", "\"fixture\""), ("x-heya-freshness", "fresh")],
            Json(json!({"revision":1,"record":{
                "id":id,"title":"Set","overview":"A set.","language":"en-US",
                "detail":{"kind":"collection"},"ids":{},"aliases":[],"genres":[],"ratings":[],
                "artwork":[
                    {"id":"1","source":"tmdb","category":"poster","path":"/own.jpg"},
                    {"id":"2","source":"tmdb","category":"backdrop","path":"/wide.jpg"}
                ],"counts":{},"evidence":{},"policy":1
            }})),
        )
    }
    async fn links(UrlQuery(query): UrlQuery<HashMap<String, String>>) -> Json<Value> {
        let link = |relation: &str, kind: &str, tmdb: u64, entity: Uuid| {
            json!({"relation":relation,"title":format!("Film {tmdb}"),"date":"2001-01-01",
                "target":{"kind":kind,"scheme":"tmdb","value":tmdb.to_string()},
                "entity_id":entity,"image":"/poster.jpg"})
        };
        let links: Vec<Value> = if query["relation"] == "collection" {
            vec![link("collection", "collection", 645, member(645))]
        } else {
            (1..=4)
                .map(|n| link("member", "movie", n, member(n)))
                .collect()
        };
        Json(json!({"revision":1,"links":links,"next":null}))
    }
    let app = Router::new()
        .route("/v1/catalog/{id}", get(record))
        .route("/v1/catalog/{id}/links", get(links));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_age_limit_holds_for_provider_titles() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.setting("HEYA_METADATA_URL", collection_service().await);
    service.cli(&["migrate"]).await;
    for name in ["films", "other"] {
        let folder = data.path().join(name);
        fs::create_dir_all(&folder).unwrap();
        service
            .json(&["library", "add", name, "movies", folder.to_str().unwrap()])
            .await;
    }
    let owner = service.create_account("owner", true).await;
    let limited = service.create_account("limited", false).await;
    let free = service.create_account("free", false).await;
    for name in ["limited", "free"] {
        service.cli(&["user", "grant", name, "films"]).await;
    }

    // Young and Grown are in the library. Far is in a library that neither
    // account can open, and the server knows its rating. No library has Gone.
    let collection = Uuid::from_u128(0xc1);
    sqlx::query(
        "INSERT INTO lists(origin,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,id,type,name,collection_key)
         VALUES('saved',false,'off',false,now(),ARRAY[]::text[],false,$1,'collection','Set','tmdb:collection:645')",
    )
    .bind(collection)
    .execute(&db)
    .await
    .unwrap();
    let mut films = Vec::new();
    for (n, title, library, age) in [
        (1_u64, "Young", "films", 7_i16),
        (2, "Grown", "films", 17),
        (3, "Far", "other", 17),
        (5, "Twin", "films", 7),
        (5, "Twin elsewhere", "other", 17),
    ] {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO entities(library_id,entity_key,title,sort_title,display_title,kind)
             SELECT id,$1,$1,lower($1),$1,'movie' FROM libraries WHERE name=$2 RETURNING id",
        )
        .bind(title)
        .bind(library)
        .fetch_one(&db)
        .await
        .unwrap();
        sqlx::query("UPDATE entities SET min_age=$2 WHERE id=$1")
            .bind(id)
            .bind(age)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value) VALUES('detail',$1,'tmdb',0,$2)",
        )
        .bind(id)
        .bind(n.to_string())
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key,language)
             VALUES($1,'ready',$2,'en-US')",
        )
        .bind(id)
        .bind(member(n))
        .execute(&db)
        .await
        .unwrap();
        if library == "films" {
            sqlx::query(
                "INSERT INTO list_items(origin,queue_removed,queue_shuffle_added,queue_dj_added,id,list_id,entity_id,position)
                 VALUES('saved',false,false,false,gen_random_uuid(),$1,$2,$3)",
            )
            .bind(collection)
            .bind(id)
            .bind(n as i32)
            .execute(&db)
            .await
            .unwrap();
        }
        films.push(id);
    }
    let young = films[0];
    // A show that neither account can open, with the numbers of three sources.
    let show: Uuid = sqlx::query_scalar(
        "INSERT INTO entities(library_id,entity_key,title,sort_title,display_title,kind)
         SELECT id,'show','Show','show','Show','series' FROM libraries WHERE name='other'
         RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query("UPDATE entities SET min_age=17 WHERE id=$1")
        .bind(show)
        .execute(&db)
        .await
        .unwrap();
    for (source, number) in [("tmdb", "6"), ("tvdb", "77"), ("imdb", "tt9")] {
        sqlx::query("INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value) VALUES('detail',$1,$2,0,$3)")
            .bind(show)
            .bind(source)
            .bind(number)
            .execute(&db)
            .await
            .unwrap();
    }

    // The titles that the provider links to Young, the ones a person is known
    // for and the entries of a viewing order. "Numbered" is Grown, named by its
    // TMDB number alone.
    let poster = "https://image.tmdb.org/t/p/original/poster.jpg";
    let related: Vec<Value> = [
        (member(2).to_string(), "Linked Grown"),
        ("tmdb:movie:2".to_owned(), "Linked Numbered"),
        (member(3).to_string(), "Linked Far"),
        (member(4).to_string(), "Linked Gone"),
    ]
    .into_iter()
    .map(|(id, title)| json!({"id":id,"title":title,"year":2001,"poster":poster}))
    .chain(
        [
            ("tmdb:movie:5".to_owned(), "Linked Twin", ""),
            ("tvdb:tv:77".to_owned(), "Linked Show", ""),
            // A record that the server does not have, known by another number.
            (member(90).to_string(), "Linked Imdb", "imdb:tv:tt9"),
            // A show with the number of a closed film is another title.
            ("tmdb:tv:2".to_owned(), "Linked Other", ""),
        ]
        .into_iter()
        .map(|(id, title, other)| json!({"id":id,"title":title,"refs":[other]})),
    )
    .collect();
    let key = format!("{:032x}", 7);
    let folder = data.path().join("metadata").join(&key[30..]);
    fs::create_dir_all(&folder).unwrap();
    let file = fs::File::create(folder.join(format!("{key}.json.gz"))).unwrap();
    let mut archive = GzEncoder::new(file, Compression::fast());
    let document = json!({"display_links":{"related":related},"record":null});
    archive.write_all(document.to_string().as_bytes()).unwrap();
    archive.finish().unwrap();
    sqlx::query("UPDATE entity_metadata SET document_key=$2 WHERE entity_id=$1")
        .bind(young)
        .bind(&key)
        .execute(&db)
        .await
        .unwrap();
    let known: Vec<Value> = [
        (1, Some(member(1)), "Known Young"),
        (2, Some(member(2)), "Known Grown"),
        (3, Some(member(3)), "Known Far"),
        (4, Some(member(4)), "Known Gone"),
    ]
    .into_iter()
    .map(|(tmdb, entity, title)| (tmdb, entity, title, "movie"))
    .chain([(6, None, "Known Show", "series")])
    .map(|(tmdb, entity, title, kind)| {
        json!({"title":title,"date":"2001-01-01","kind":kind,"role":"cast",
            "character":null,"job":null,"tmdb":tmdb,"entity":entity,"poster":poster})
    })
    .collect();
    let person = Uuid::from_u128(0xa1);
    sqlx::query("INSERT INTO people(id,name,details) VALUES($1,'Known Person',$2)")
        .bind(person)
        .bind(json!({"en-US":{"known_for":known}}))
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO item_credits(credit_type,ordinal,entity_id,person_id,role) VALUES('person',0,$1,$2,'cast')")
        .bind(young)
        .bind(person)
        .execute(&db)
        .await
        .unwrap();
    let order = Uuid::from_u128(0xc2);
    sqlx::query("INSERT INTO collection_orders(category,id,list_id,position,name) VALUES('viewing',$1,$2,0,'In order')")
        .bind(order)
        .bind(collection)
        .execute(&db)
        .await
        .unwrap();
    for (n, title) in [
        (1, "Order Young"),
        (2, "Order Grown"),
        (3, "Order Far"),
        (4, "Order Gone"),
    ] {
        sqlx::query(
            "INSERT INTO collection_slots(category,view_order_id,position,record,kind,title)
             VALUES('viewing',$1,$2,$3,'movie',$4)",
        )
        .bind(order)
        .bind(n)
        .bind(member(n as u64))
        .bind(title)
        .execute(&db)
        .await
        .unwrap();
    }

    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner).await;
    let limited = Api::login(&service, &server, &limited).await;
    let free = Api::login(&service, &server, &free).await;
    let account = text(&limited.get("/v1/sessions/current").await["id"]).to_owned();

    let detail = format!("/v1/browse?view=detail&id={young}");
    let known_for = format!("/v1/people/{person}");
    let missing = "/v1/collections/tmdb:collection:645/missing".to_owned();
    let orders = "/v1/collections/tmdb:collection:645/orders".to_owned();
    let routes = [
        (
            &detail,
            "Linked ",
            &[
                "Grown", "Numbered", "Far", "Gone", "Twin", "Show", "Imdb", "Other",
            ][..],
        ),
        (&known_for, "Known ", &["Grown", "Far", "Gone", "Show"][..]),
        (&missing, "Film ", &["3", "4"][..]),
        (&orders, "Order ", &["Grown", "Far", "Gone"][..]),
    ];
    for role in ["poster", "backdrop"] {
        assert!(free.get(&missing).await[role].is_string());
    }
    let mut wrong = Vec::new();
    let check = async |api: &Api<'_>, who: &str, shown: &[&str]| {
        let mut wrong = Vec::new();
        for (path, prefix, names) in &routes {
            let body = api.get(path).await.to_string();
            assert!(!body.contains("\"refs\""), "{path}: {body}");
            for name in *names {
                let expected = shown.contains(name);
                if body.contains(&format!("\"{prefix}{name}\"")) != expected {
                    let what = if expected { "misses" } else { "shows" };
                    wrong.push(format!("{who}: {path} {what} {prefix}{name}"));
                }
            }
        }
        wrong
    };
    wrong.extend(
        check(
            &free,
            "no limit",
            &[
                "Grown", "Numbered", "Far", "Gone", "Twin", "Show", "Imdb", "Other", "3", "4",
            ],
        )
        .await,
    );
    for (unrated, shown) in [(false, &[][..]), (true, &["Gone", "Other", "4"][..])] {
        let limit = json!({"age":{"max_age":12,"show_unrated":unrated}});
        owner
            .request(
                Method::PATCH,
                &format!("/v1/admin/users/{account}"),
                Some(&limit),
                204,
            )
            .await;
        let who = format!("limit, show_unrated {unrated}");
        // The pictures of the collection can show the film that is closed.
        let set = limited.get(&missing).await;
        assert_eq!(
            (&set["poster"], &set["backdrop"]),
            (&Value::Null, &Value::Null)
        );
        wrong.extend(check(&limited, &who, shown).await);
        // Their posters, against a title that the page does not have.
        for base in [
            format!("/v1/people/{person}/known-for/movie"),
            "/v1/collections/tmdb:collection:645/missing".to_owned(),
        ] {
            let none = limited
                .answer(Method::GET, &format!("{base}/999/poster"))
                .await;
            for n in if unrated { &[2, 3][..] } else { &[2, 3, 4][..] } {
                let path = format!("{base}/{n}/poster");
                let got = limited.answer(Method::GET, &path).await;
                if got != none {
                    wrong.push(format!(
                        "{who}: {path} answers {} {} and for no such film {} {}",
                        got.0,
                        String::from_utf8_lossy(&got.1),
                        none.0,
                        String::from_utf8_lossy(&none.1)
                    ));
                }
            }
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
    server.stop().await;
}
