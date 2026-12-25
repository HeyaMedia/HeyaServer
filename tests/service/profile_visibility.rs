use std::fs;
use std::path::Path;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::super::command_line::confirm_missing;
use super::super::play_tracks::ffmpeg;
use super::super::scanner::{completed, processed, processing};
use super::super::support::eventually;
use super::{Api, Media, Postgres, Profile, Service, catalog, grant, rows};

async fn unchanged(profile: &Profile<'_>, prior: &Value) {
    let next = profile.feed(Some(&prior["cursor"]), 200).await;
    // The same cursor says that nothing was read; a new one reads the same.
    if next["cursor"] == prior["cursor"] {
        assert_eq!(next["sections"], json!({}));
    } else {
        assert_eq!(next["sections"], prior["sections"]);
    }
}

async fn refreshed(profile: &Profile<'_>, cursor: &Value) -> Value {
    let next = profile.feed(Some(cursor), 200).await;
    assert_ne!(&next["cursor"], cursor);
    next
}

fn active(feed: &Value) -> &Value {
    &feed["sections"]["queue"]["entries"]["active"]
}

async fn delayed_removal(service: &Service, db: &PgPool, folder: &Path) {
    let root = folder.join("cinema");
    fs::create_dir(&root).unwrap();
    let source = folder.join("synthetic.mp4");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=blue:s=320x180:d=2",
            "-c:v",
            "libx264",
            "-threads:v",
            "2",
        ],
        &source,
    )
    .await;
    let first_file = root.join("First (2023).mp4");
    fs::copy(&source, &first_file).unwrap();
    fs::copy(&source, root.join("Second (2023).mp4")).unwrap();
    let id = service
        .json(&["library", "add", "cinema", "movies", root.to_str().unwrap()])
        .await;
    let library: Uuid = serde_json::from_value(id).unwrap();
    let scan = ["library", "scan", "cinema"];
    service.cli(&scan).await;
    let (first, second): (Uuid, Uuid) = sqlx::query_as(
        "SELECT
        (SELECT id FROM entities WHERE library_id=$1 AND title='First'),
        (SELECT id FROM entities WHERE library_id=$1 AND title='Second')",
    )
    .bind(library)
    .fetch_one(db)
    .await
    .unwrap();
    let credentials = service.account("inventory-owner", "cinema").await;
    let outsider = service.account("inventory-other", "reading").await;
    let server = service.start("serve").await;
    let player = Profile {
        api: Api::login(service, &server, &credentials).await,
    };
    let remote = Profile {
        api: Api::login(service, &server, &credentials).await,
    };
    let other = Profile {
        api: Api::login(service, &server, &outsider).await,
    };
    player
        .create(
            "queue",
            json!({"active":{"items":[first,second],"index":1}}),
        )
        .await;
    let initial = player.feed(None, 200).await;
    let private = other.feed(None, 200).await;
    sqlx::query("INSERT INTO entity_overrides(entity_id,key,value) VALUES($1,'title','Edited')")
        .bind(first)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE entities SET display_title='Edited',sort_title='edited',changed_at=now() WHERE id=$1").bind(first).execute(db).await.unwrap();
    unchanged(&remote, &initial).await;
    processing(db, true).await;
    // Return this exact file later. A new copy has a different object key.
    let offline = folder.join("offline.mp4");
    fs::rename(&first_file, &offline).unwrap();
    let queued = service
        .json(&["library", "scan", "cinema", "--queue"])
        .await;
    let worker = service.start("worker").await;
    completed(db, &queued["job_id"]).await;
    confirm_missing(service, "cinema", 1).await;
    let published: bool = sqlx::query_scalar("SELECT available FROM entities WHERE id=$1")
        .bind(first)
        .fetch_one(db)
        .await
        .unwrap();
    // A confirmed removal changes availability at once, even while deferred
    // file processing is paused.
    assert!(!published);
    let inventory = refreshed(&remote, &initial["cursor"]).await;
    assert!(!inventory.to_string().contains(&first.to_string()));
    assert_eq!(active(&inventory)["items"], json!([second]));
    assert_eq!(active(&inventory)["index"], 0);
    worker.stop().await;
    processing(db, false).await;
    let worker = service.start("worker").await;
    processed(db, library).await;
    worker.stop().await;
    unchanged(&remote, &inventory).await;
    let current = remote.feed(None, 200).await;
    assert!(!current.to_string().contains(&first.to_string()));
    assert_eq!(active(&current)["items"], json!([second]));
    assert_eq!(active(&current)["index"], 0);
    fs::rename(&offline, &first_file).unwrap();
    assert_eq!(service.json(&scan).await["restored"], 1);
    let restored = refreshed(&remote, &current["cursor"]).await;
    assert_eq!(active(&restored)["items"], json!([first, second]));
    assert_eq!(active(&restored)["index"], 1);
    service.cli(&scan).await;
    unchanged(&remote, &restored).await;
    fs::copy(&source, root.join("Third (2025).mp4")).unwrap();
    service.cli(&scan).await;
    unchanged(&remote, &restored).await;
    unchanged(&other, &private).await;
    server.stop().await;
}

async fn file_status(db: &PgPool, id: Uuid, status: &str) {
    sqlx::query("UPDATE library_files SET status=$2 WHERE id=$1")
        .bind(id)
        .bind(status)
        .execute(db)
        .await
        .unwrap();
}

async fn chapters(service: &Service, db: &PgPool, ids: &Media) {
    let source = Uuid::parse_str("9c82d0ff-82ae-4156-9895-72d0ace0fca2").unwrap();
    let other = Uuid::parse_str("9c82d0ff-82ae-4156-9895-72d0ace0fca3").unwrap();
    let intro = Uuid::parse_str("9c82d0ff-82ae-890f-8f6d-1d4f94de50e7").unwrap();
    let main = Uuid::parse_str("9c82d0ff-82ae-81a8-a416-d8613397097a").unwrap();
    let another = Uuid::parse_str("9c82d0ff-82ae-8a13-b20a-3ec661d08d87").unwrap();
    let a = ids.id("audiobook");
    let b = ids.id("other_book");
    let chapter = ids.id("chapter");
    for (file, book) in [(source, a), (other, b)] {
        sqlx::query("INSERT INTO library_files(id,library_path_id,path,size_bytes,modified_at,class,content_stamp,duration_ms,probed_at,library_id) SELECT $1,id,$3,123,now(),'primary',$3,90000,now(),library_id FROM library_paths WHERE library_id=$2")
            .bind(file).bind(ids.id("spoken")).bind(format!("{file}.m4b")).execute(db).await.unwrap();
        sqlx::query("INSERT INTO entity_files(entity_id,file_id,part_number,library_id) SELECT id,$2,2,library_id FROM entities WHERE id=$1")
            .bind(book)
            .bind(file)
            .execute(db)
            .await
            .unwrap();
    }
    let segment = "INSERT INTO file_segments(id,file_id,kind,title,start_ms,end_ms,ordinal) VALUES($1,$2,'audiobook_chapter',$3,$4,$5,$6)";
    for (id, file, title, start, end, ordinal) in [
        (intro, source, "Intro", 0_i64, 30000_i64, 0),
        (main, source, "Part two", 30000, 90000, 1),
        (another, other, "Other intro", 0, 30000, 0),
        (Uuid::new_v4(), other, "Other part", 30000, 90000, 1),
    ] {
        sqlx::query(segment)
            .bind(id)
            .bind(file)
            .bind(title)
            .bind(start)
            .bind(end)
            .bind(ordinal)
            .execute(db)
            .await
            .unwrap();
    }
    let credentials = service.account("chapter-owner", "spoken").await;
    let server = service.start("serve").await;
    let player = Profile {
        api: Api::login(service, &server, &credentials).await,
    };
    let remote = Profile {
        api: Api::login(service, &server, &credentials).await,
    };
    let listed = remote.api.get(&format!("/v1/items/{a}/chapters")).await;
    let segments: Vec<_> = rows(&listed["items"])
        .iter()
        .filter(|row| row["file_id"] == source.to_string())
        .map(|row| row["id"].clone())
        .collect();
    assert_eq!(segments, [json!(intro), json!(main)]);
    assert!(
        rows(&listed["items"])
            .iter()
            .all(|row| row["id"] != another.to_string())
    );
    let queue = [intro, main, another, chapter];
    let result = player.replace(&queue, 1, None).await;
    assert_eq!(result["state"]["entries"]["active"]["items"], json!(queue));
    assert_eq!(remote.entries("queue").await["active"]["index"], 1);
    let key = format!("{main}@12");
    let mut bookmark = json!({"parent":b,"item":main,"title":"Part two","at":12});
    player
        .change(
            "audio_bookmarks",
            super::text(&result["applied_revision"]),
            json!({key.clone():bookmark}),
            404,
        )
        .await;
    bookmark["parent"] = json!(a);
    let bookmark = json!({key:bookmark});
    player.create("audio_bookmarks", bookmark.clone()).await;
    player
        .change(
            "queue",
            &player.revision().await,
            json!({"active":{"items":[Uuid::new_v4()],"index":0}}),
            404,
        )
        .await;
    let cursor = remote.feed(None, 200).await["cursor"].take();
    file_status(db, source, "encrypted").await;
    let hidden = refreshed(&remote, &cursor).await;
    assert!(!hidden.to_string().contains(&main.to_string()));
    assert_eq!(remote.entries("audio_bookmarks").await, json!({}));
    assert_eq!(
        remote.entries("queue").await["active"]["items"],
        json!([another, chapter])
    );
    file_status(db, source, "ok").await;
    let restored = refreshed(&remote, &hidden["cursor"]).await;
    assert_eq!(remote.entries("audio_bookmarks").await, bookmark);
    assert_eq!(
        remote.entries("queue").await["active"],
        json!({"items":queue,"index":1,"position_ms":0})
    );
    grant(service, "chapter-owner", "spoken", false).await;
    let revoked = refreshed(&remote, &restored["cursor"]).await;
    let wire = revoked.to_string();
    assert!(queue.iter().all(|id| !wire.contains(&id.to_string())));
    let denied = remote
        .api
        .request(
            Method::POST,
            "/v1/browse/resolve",
            Some(&json!({"ids":queue})),
            200,
        )
        .await;
    assert!(rows(&denied["items"]).is_empty());
    assert!(denied["chapters"].as_array().is_none_or(Vec::is_empty));
    assert!(rows(&denied["shelves"]["results"]).is_empty());
    grant(service, "chapter-owner", "spoken", true).await;
    assert_eq!(
        remote.entries("queue").await["active"]["items"],
        json!(queue)
    );
    let cursor = remote.feed(None, 200).await["cursor"].take();
    sqlx::query("DELETE FROM file_segments WHERE id=$1")
        .bind(main)
        .execute(db)
        .await
        .unwrap();
    let deleted = remote.feed(Some(&cursor), 200).await;
    assert!(!deleted.to_string().contains(&main.to_string()));
    assert_eq!(remote.entries("audio_bookmarks").await, json!({}));
    assert_eq!(
        remote.entries("queue").await["active"]["items"],
        json!([intro, another, chapter])
    );
    sqlx::query(segment)
        .bind(main)
        .bind(source)
        .bind("Part two")
        .bind(30000_i64)
        .bind(90000_i64)
        .bind(1)
        .execute(db)
        .await
        .unwrap();
    assert_eq!(remote.entries("audio_bookmarks").await, json!({}));
    assert_eq!(
        remote.entries("queue").await["active"]["items"],
        json!([intro, another, chapter])
    );
    server.stop().await;
}

async fn hierarchy(service: &Service, db: &PgPool, ids: &Media) {
    let owner = service.account("hierarchy-owner", "video").await;
    let server = service.start("serve").await;
    let profile = Profile {
        api: Api::login(service, &server, &owner).await,
    };
    let initial = profile.feed(None, 200).await;
    let alternate: Uuid = sqlx::query_scalar("INSERT INTO entities(library_id,entity_key,title,sort_title,display_title,kind) VALUES($1,'alternate','Alternate','alternate','Alternate','series') RETURNING id").bind(ids.id("video")).fetch_one(db).await.unwrap();
    sqlx::query("INSERT INTO tv_series(id) VALUES($1)")
        .bind(alternate)
        .execute(db)
        .await
        .unwrap();
    let sql = "UPDATE entities SET parent_id=$1 WHERE id=$2";
    sqlx::query(sql)
        .bind(alternate)
        .bind(ids.id("season"))
        .execute(db)
        .await
        .unwrap();
    unchanged(&profile, &initial).await;
    let reference = format!("{alternate}/{}", ids.id("episode"));
    let request = json!({"active":{"items":[reference],"index":0}});
    profile.change("queue", "0", request.clone(), 200).await;
    assert_eq!(
        profile.entries("queue").await["active"]["items"],
        json!([ids.id("episode")])
    );
    let current = profile.feed(None, 200).await;
    sqlx::query(sql)
        .bind(ids.id("series"))
        .bind(ids.id("season"))
        .execute(db)
        .await
        .unwrap();
    // A reparented episode stays in the queue by ID, but the old composite
    // reference no longer describes its hierarchy and cannot be submitted.
    unchanged(&profile, &current).await;
    profile
        .change("queue", &profile.revision().await, request, 404)
        .await;
    assert_eq!(
        profile.entries("queue").await["active"]["items"],
        json!([ids.id("episode")])
    );
    server.stop().await;
}

async fn revoke_during_change(service: &Service, db: &PgPool, ids: &Media) {
    const USER: &str = "grant-test";
    let credentials = service.account(USER, "spoken").await;
    grant(service, USER, "video", true).await;
    let server = service.start("serve").await;
    let profile = Profile {
        api: Api::login(service, &server, &credentials).await,
    };
    let items = [ids.id("movie"), ids.id("chapter")];
    profile
        .create("queue", json!({"active":{"items":items,"index":0}}))
        .await;
    let mut revoke = db.begin().await.unwrap();
    let account: Uuid = sqlx::query_scalar("SELECT id FROM accounts WHERE username=$1 FOR UPDATE")
        .bind(USER)
        .fetch_one(&mut *revoke)
        .await
        .unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *revoke)
        .await
        .unwrap();
    let edit = profile.change(
        "queue",
        "1",
        json!({"active":{"items":items,"index":1}}),
        404,
    );
    let apply = async {
        eventually("profile update waits for the account lock", async || {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM pg_stat_activity WHERE datname=current_database() AND $1=ANY(pg_blocking_pids(pid)))").bind(pid).fetch_one(db).await.unwrap();
            waiting.then_some(())
        }).await;
        sqlx::query("DELETE FROM library_access WHERE account_id=$1")
            .bind(account)
            .execute(&mut *revoke)
            .await
            .unwrap();
        revoke.commit().await.unwrap();
    };
    tokio::join!(edit, apply);
    assert!(rows(&profile.entries("queue").await["active"]["items"]).is_empty());
    grant(service, USER, "spoken", true).await;
    grant(service, USER, "video", true).await;
    assert_eq!(
        profile.entries("queue").await["active"],
        json!({"items":items,"index":0,"position_ms":0})
    );
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn profile_visibility_across_inventory_chapters_and_grants() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let ids = catalog(&db, root.path()).await;
    delayed_removal(&service, &db, root.path()).await;
    chapters(&service, &db, &ids).await;
    hierarchy(&service, &db, &ids).await;
    revoke_during_change(&service, &db, &ids).await;
}
