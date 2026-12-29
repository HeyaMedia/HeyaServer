use std::collections::{BTreeMap, BTreeSet};

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::reading_fixtures::{LONG_BOOK, make_audio, make_documents, observe};
use super::support::{Api, Postgres, Service};

fn path(item: &str, suffix: &str) -> String {
    format!("/v1/items/{item}{suffix}")
}
fn id(row: &Value) -> &str {
    row["id"].as_str().unwrap()
}

async fn detail(api: &Api<'_>, item: &str) -> Value {
    api.get(&path(item, "")).await["item"].take()
}

async fn continues(api: &Api<'_>, item: &str) -> bool {
    api.get("/v1/browse?view=home").await["shelves"]["continuing"]
        .as_array()
        .unwrap()
        .contains(&json!(item))
}

async fn chapters(api: &Api<'_>, book: &str, query: &str) -> Value {
    api.get(&path(book, &format!("/chapters{query}"))).await
}

async fn watched(api: &Api<'_>, item: &str, finished: bool, chapter: Option<&str>) -> Value {
    let mut value = json!({"finished":finished});
    if let Some(chapter) = chapter {
        value["chapter_id"] = json!(chapter);
    }
    update(api, item, "/watched?return_item=true", value, 200).await
}

async fn update(api: &Api<'_>, item: &str, suffix: &str, body: Value, status: u16) -> Value {
    api.request(Method::PUT, &path(item, suffix), Some(&body), status)
        .await
}

async fn undo(api: &Api<'_>, item: &str, receipt: &Value, status: u16) -> Value {
    api.request(
        Method::POST,
        &path(item, "/watched/undo"),
        Some(&json!({"undo":receipt})),
        status,
    )
    .await
}

fn uuid(value: &Value) -> Uuid {
    Uuid::parse_str(value.as_str().unwrap()).unwrap()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn reading_progress_across_devices() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let temp = tempfile::tempdir().unwrap();
    let spoken = temp.path().join("spoken");
    let reading = temp.path().join("reading");
    make_audio(&spoken).await;
    make_documents(&reading);
    for (name, kind, folder) in [
        ("spoken", "audiobooks", spoken),
        ("reading", "books", reading),
    ] {
        service
            .cli(&["library", "add", name, kind, folder.to_str().unwrap()])
            .await;
        let scan = service.json(&["library", "scan", name]).await;
        assert_eq!(scan["invalid_media"], 0, "{scan}");
    }
    let ids = sqlx::query_as::<_, (String, String)>("SELECT title,id::text FROM entities")
        .fetch_all(&db)
        .await
        .unwrap()
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    let files = service.json(&["library", "files", "reading"]).await;
    let files = files
        .as_array()
        .unwrap()
        .iter()
        .map(|file| (file["path"].as_str().unwrap(), file))
        .collect::<BTreeMap<_, _>>();
    let owner = service.account("reader", "spoken").await;
    service.cli(&["user", "grant", "reader", "reading"]).await;
    let stranger = service.account("other-reader", "spoken").await;
    service
        .cli(&["user", "grant", "other-reader", "reading"])
        .await;
    let server = service.start("serve").await;
    let player = Api::login(&service, &server, &owner).await;
    let remote = Api::login(&service, &server, &owner).await;
    let other = Api::login(&service, &server, &stranger).await;
    let long = &ids["Long Story"];
    let receipt = audiobook(
        &db,
        &player,
        &remote,
        &other,
        long,
        &ids["Separately Spoken"],
    )
    .await;
    documents(&db, &player, &remote, &other, &ids, &files).await;
    service.cli(&["user", "revoke", "reader", "spoken"]).await;
    remote
        .request(Method::GET, &path(long, "/chapters"), None, 404)
        .await;
    update(
        &remote,
        long,
        "/progress",
        json!({"position":0,"unit":"ms"}),
        404,
    )
    .await;
    update(&remote, long, "/watched", json!({"finished":true}), 404).await;
    undo(&remote, long, &receipt, 404).await;
    service.cli(&["user", "revoke", "reader", "reading"]).await;
    remote
        .request(Method::GET, &path(&ids["Letters"], ""), None, 404)
        .await;
    update(
        &remote,
        &ids["Letters"],
        "/progress",
        json!({"position":0,"unit":"chapter"}),
        404,
    )
    .await;
    assert_eq!(
        remote.get("/v1/browse?view=home").await["shelves"]["continuing"],
        json!([])
    );
    server.stop().await;
}

async fn audiobook(
    db: &PgPool,
    player: &Api<'_>,
    remote: &Api<'_>,
    other: &Api<'_>,
    long: &str,
    standalone: &str,
) -> Value {
    let first = chapters(remote, long, "").await;
    assert_eq!(first["total"], LONG_BOOK);
    assert_eq!(first["next_offset"], 50);
    let (c1, c2) = (&first["items"][0], &first["items"][1]);
    assert_eq!(c1["number"], 1);
    assert_eq!(c1["title"], "Section 1");
    assert_eq!(c1["start_ms"], 0);
    assert_eq!(c2["file_id"], c1["file_id"]);
    assert_ne!(c2["file_id"], c1["id"]);
    assert_ne!(c2["id"], c1["id"]);
    assert_eq!(c2["start_ms"], 1000);
    assert_eq!(c2["duration_ms"], 1000);
    assert_eq!(detail(remote, long).await["next"]["id"], c1["id"]);
    let beyond = chapters(remote, long, "?offset=200&limit=2").await;
    let [c201, c202] = beyond["items"].as_array().unwrap().as_slice() else {
        panic!("expected two chapters")
    };
    assert_eq!(c201["number"], 201);
    assert_eq!(beyond["next_offset"], 202);
    assert_eq!(
        chapters(remote, long, "?offset=213").await,
        json!({"items":[],"total":LONG_BOOK,"next_offset":null})
    );
    assert_eq!(
        chapters(remote, long, "?limit=999").await["items"]
            .as_array()
            .unwrap()
            .len(),
        200
    );
    let parts = chapters(remote, standalone, "").await;
    let [first_file, second_file] = parts["items"].as_array().unwrap().as_slice() else {
        panic!("expected two standalone files")
    };
    assert_eq!(first_file["id"], first_file["file_id"]);
    assert_eq!(first_file["title"], "Part One");
    assert_eq!(second_file["id"], second_file["file_id"]);
    assert_eq!(second_file["start_ms"], 0);
    sqlx::query(
        "INSERT INTO entity_progress(account_id,entity_id,position,position_unit,finished,updated_at,last_played_at)
        SELECT id,$1,1200,'ms',false,'2020-01-01','2020-01-01' FROM accounts WHERE username='reader'",
    )
    .bind(Uuid::parse_str(standalone).unwrap())
    .execute(db)
    .await
    .unwrap();
    assert_eq!(
        chapters(remote, standalone, "").await["items"][0]["resume_position"],
        1200
    );
    assert_eq!(detail(remote, standalone).await["next"]["position"], 1200);
    assert_eq!(
        observe(player, standalone, 3500, "ms", json!({})).await["next"]["id"],
        second_file["id"]
    );
    assert_eq!(detail(remote, standalone).await["next"]["position"], 500);
    assert_eq!(
        observe(player, standalone, 3500, "ms", json!({"finished":true})).await["finished"],
        true
    );
    assert_eq!(
        detail(remote, standalone).await["next"]["id"],
        first_file["id"]
    );

    let played = observe(player, long, 800, "ms", json!({"chapter_id":c1["id"]})).await;
    assert_eq!(played["position"], 800);
    assert_eq!(played["next"]["position"], 800);
    assert_eq!(played["started_count"], 1);
    assert_eq!(played["watched_count"], 0);
    assert!((played["progress_fraction"].as_f64().unwrap() - 0.8 / LONG_BOOK as f64).abs() < 1e-8);
    assert_eq!(detail(other, long).await["next"]["position"], 0);
    assert!(continues(remote, long).await && !continues(other, long).await);
    let stale = observe(
        remote,
        long,
        350,
        "ms",
        json!({"chapter_id":c1["id"],"observed_at":"2020-01-01T00:00:00Z"}),
    )
    .await;
    assert_eq!(stale["next"]["position"], 800);
    sqlx::query("UPDATE segments SET start_ms=100,title='Retagged' WHERE owner='file' AND id=$1")
        .bind(uuid(&c1["id"]))
        .execute(db)
        .await
        .unwrap();
    let retagged = chapters(remote, long, "?limit=1").await["items"][0].take();
    assert_eq!(retagged["id"], c1["id"]);
    assert_eq!(retagged["title"], "Retagged");
    assert_eq!(retagged["resume_position"], 800);
    assert_eq!(detail(remote, long).await["next"]["start_ms"], 100);

    update(
        player,
        standalone,
        "/progress",
        json!({"position":10,"unit":"ms","chapter_id":c1["id"]}),
        404,
    )
    .await;
    let step = observe(
        player,
        long,
        900,
        "ms",
        json!({"chapter_id":c1["id"],"finished":true}),
    )
    .await;
    assert_eq!(step["watched_count"], 1);
    assert_eq!(step["finished"], false);
    assert_eq!(step["next"]["id"], c2["id"]);
    let step = observe(
        remote,
        long,
        1000,
        "ms",
        json!({"chapter_id":c201["id"],"finished":true}),
    )
    .await;
    assert_eq!(step["next"]["id"], c202["id"]);
    assert_eq!(step["position"], 200_900);
    let page = remote
        .get(&format!("/v1/browse?view=detail&id={long}"))
        .await;
    let row = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == long)
        .unwrap();
    assert_eq!(row["next"], step["next"]);
    assert!(continues(remote, long).await);
    update(remote, long, "/continue", json!({"hidden":true}), 204).await;
    assert!(!continues(player, long).await);
    assert_eq!(detail(remote, long).await["next"]["id"], c202["id"]);
    assert_eq!(
        observe(player, long, 450, "ms", json!({"chapter_id":c202["id"]})).await["next"]["position"],
        450
    );
    assert!(continues(remote, long).await);

    let requested = [id(c202), id(second_file), id(c201), id(c202)];
    let restored = remote
        .request(
            Method::POST,
            "/v1/browse/resolve",
            Some(&json!({"ids":requested})),
            200,
        )
        .await;
    assert_eq!(restored["shelves"]["results"], json!(requested));
    let items = restored["items"].as_array().unwrap();
    assert_eq!(
        items.iter().map(id).collect::<BTreeSet<_>>(),
        BTreeSet::from([long, standalone])
    );
    assert!(items.iter().all(|row| row.get("files").is_none()));
    let records = restored["chapters"].as_array().unwrap();
    assert_eq!(records.len(), 3);
    let records = records
        .iter()
        .map(|row| (id(row), row))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        records.keys().copied().collect::<BTreeSet<_>>(),
        BTreeSet::from(requested)
    );
    let mut expected = c202.clone();
    expected.as_object_mut().unwrap().extend(
        json!({"kind":"chapter","parent_id":long,"resume_position":450,"progress_fraction":0.45})
            .as_object()
            .unwrap()
            .clone(),
    );
    assert_eq!(records[id(c202)], &expected);
    assert_eq!(records[id(c201)]["finished"], true);
    assert_eq!(records[id(second_file)]["parent_id"], standalone);
    let isolated = other
        .request(
            Method::POST,
            "/v1/browse/resolve",
            Some(&json!({"ids":[c202["id"]]})),
            200,
        )
        .await;
    assert_eq!(isolated["chapters"][0]["resume_position"], 0);
    remote
        .request(
            Method::POST,
            "/v1/browse/resolve",
            Some(&json!({"ids":vec![id(c1);101]})),
            400,
        )
        .await;

    let targeted = watched(player, long, true, Some(id(c202))).await;
    assert_eq!(targeted["changed"], 1);
    assert_eq!(targeted["next"]["number"], 203);
    assert_eq!(
        undo(other, long, &targeted["undo"], 200).await,
        json!({"restored":0,"skipped":0})
    );
    assert_eq!(
        undo(remote, long, &targeted["undo"], 200).await,
        json!({"restored":1,"skipped":0})
    );
    assert_eq!(detail(player, long).await["next"]["position"], 450);
    let bulk = watched(player, long, true, None).await;
    // The book has one position, so marking it is one change.
    assert_eq!(bulk["changed"], 1);
    assert_eq!(bulk["finished"], true);
    assert_eq!(bulk["next"]["id"], c1["id"]);
    assert_eq!(bulk["next"]["position"], 0);
    assert!(!continues(remote, long).await);
    observe(remote, long, 610, "ms", json!({"chapter_id":c202["id"]})).await;
    assert_eq!(
        undo(player, long, &bulk["undo"], 200).await,
        json!({"restored":0,"skipped":0})
    );
    assert_eq!(
        undo(player, long, &bulk["undo"], 200).await,
        json!({"restored":0,"skipped":0})
    );
    let resumed = detail(remote, long).await;
    assert_eq!(resumed["next"]["id"], c202["id"]);
    assert_eq!(resumed["next"]["position"], 610);
    assert_eq!(resumed["watched_count"], 201);
    assert_eq!(resumed["finished"], false);
    assert_eq!(detail(other, long).await["watched_count"], 0);
    watched(player, long, false, None).await["undo"].take()
}

async fn documents(
    db: &PgPool,
    player: &Api<'_>,
    remote: &Api<'_>,
    other: &Api<'_>,
    ids: &BTreeMap<String, String>,
    files: &BTreeMap<&str, &Value>,
) {
    let (epub, pdf, cbz) = (&ids["Letters"], &ids["Printed"], &ids["Graphic"]);
    let epub_file = files["Letters.epub"];
    let pdf_file = files["Printed.pdf"];
    let locator = json!({"href":"OPS/First Page.xhtml","progression":0.4});
    let fresh = detail(remote, epub).await;
    assert_eq!(
        fresh["reader"],
        json!({"file_id":epub_file["id"],"format":"epub"})
    );
    assert!(fresh["locator"].is_null());
    let started = observe(player, epub, 0, "chapter", json!({"locator":locator})).await;
    assert_eq!(started["position"], 0);
    assert_eq!(started["locator"], locator);
    assert_eq!(started["watch_state"], "in_progress");
    let weights: Vec<f64> = sqlx::query_scalar(
        "SELECT value::float8 FROM library_files_details
         WHERE file_id=$1 AND key='book_spine_chars' ORDER BY ordinal",
    )
    .bind(uuid(&epub_file["id"]))
    .fetch_all(db)
    .await
    .unwrap();
    let total: f64 = weights.iter().sum();
    assert!(
        (started["progress_fraction"].as_f64().unwrap() - weights[0] * 0.4 / total).abs() < 1e-8
    );
    assert_eq!(detail(remote, epub).await["locator"], locator);
    assert!(detail(other, epub).await["locator"].is_null());
    assert!(continues(remote, epub).await && !continues(other, epub).await);
    let items = remote.get("/v1/items?kind=book&continuing=true").await;
    assert_eq!(
        items.as_array().unwrap().iter().map(id).collect::<Vec<_>>(),
        [epub.as_str()]
    );
    let browse = remote
        .get("/v1/browse?view=library&group=books&filter=in_progress&sort=progress")
        .await;
    assert_eq!(browse["shelves"]["results"], json!([epub]));
    assert_eq!(browse["items"][0]["locator"], locator);
    assert!(!browse.to_string().contains("spine"));
    update(remote, epub, "/continue", json!({"hidden":true}), 204).await;
    assert!(!continues(player, epub).await);
    assert_eq!(detail(player, epub).await["locator"], locator);
    let stale = observe(remote, epub, 0, "chapter", json!({"locator":{"href":"OPS/First Page.xhtml","progression":0.1},"observed_at":"2020-01-01T00:00:00Z"})).await;
    assert_eq!(stale["locator"], locator);
    assert_eq!(stale["continue_hidden"], true);
    for (position, unit, bad) in [
        (
            0,
            "chapter",
            json!({"href":"OPS/First%20Page.xhtml","progression":0.5}),
        ),
        (
            0,
            "chapter",
            json!({"href":"../First Page.xhtml","progression":0.5}),
        ),
        (
            0,
            "chapter",
            json!({"href":"OPS/First Page.xhtml","progression":1.1}),
        ),
        (1, "chapter", locator),
        (0, "page", Value::Null),
        (2, "chapter", Value::Null),
    ] {
        update(
            player,
            epub,
            "/progress",
            json!({"position":position,"unit":unit,"locator":bad}),
            400,
        )
        .await;
    }
    let next = observe(
        remote,
        epub,
        1,
        "chapter",
        json!({"locator":{"href":"OPS/Next.xhtml","progression":0.25}}),
    )
    .await;
    assert!(
        (next["progress_fraction"].as_f64().unwrap() - (weights[0] + weights[1] * 0.25) / total)
            .abs()
            < 1e-8
    );
    assert!(continues(player, epub).await);
    sqlx::query("INSERT INTO entity_files(entity_id,file_id,part_number,library_id) SELECT id,$2,99,library_id FROM entities WHERE id=$1")
        .bind(Uuid::parse_str(epub).unwrap())
        .bind(uuid(&pdf_file["id"]))
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE library_files SET status='missing' WHERE id=$1")
        .bind(uuid(&epub_file["id"]))
        .execute(db)
        .await
        .unwrap();
    let fallback = detail(player, epub).await;
    assert_eq!(
        fallback["reader"],
        json!({"file_id":pdf_file["id"],"format":"pdf"})
    );
    assert!(fallback["locator"].is_null());
    assert_eq!(fallback["position"], 0);
    update(
        player,
        epub,
        "/progress",
        json!({"position":1,"unit":"chapter","file_id":epub_file["id"],"locator":next["locator"]}),
        404,
    )
    .await;
    sqlx::query("UPDATE library_files SET status='ok' WHERE id=$1")
        .bind(uuid(&epub_file["id"]))
        .execute(db)
        .await
        .unwrap();
    assert_eq!(detail(remote, epub).await["locator"], next["locator"]);

    for (item, format, total) in [(pdf, "pdf", 2), (cbz, "cbz", 3)] {
        let first = detail(remote, item).await;
        assert_eq!(first["reader"]["format"], format);
        assert_eq!(first["position"], 0);
        assert_eq!(first["pages"], total);
        let opened = observe(player, item, 1, "page", json!({})).await;
        assert_eq!(opened["progress_fraction"], 1.0 / total as f64);
        assert_eq!(detail(remote, item).await["position"], 1);
        update(
            player,
            item,
            "/progress",
            json!({"position":total+1,"unit":"page"}),
            400,
        )
        .await;
        assert_eq!(
            observe(remote, item, total, "page", json!({"finished":true})).await["finished"],
            true
        );
        assert!(!continues(player, item).await);
        assert_eq!(detail(player, item).await["resume_position"], 0);
    }
}
