//! Unwanted files go into the trash of their library folder and come back with
//! everything that was known of their titles.
use std::{collections::BTreeSet, fs, path::Path, time::Duration};

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use super::clean_up::{clean, part};
use super::support::{Api, Postgres, Service};

const TRASH: &str = "/v1/admin/trash";

/// Every file below a folder.
fn files(root: &Path) -> BTreeSet<String> {
    fn walk(root: &Path, dir: &Path, found: &mut BTreeSet<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, found);
            } else {
                found.insert(path.strip_prefix(root).unwrap().to_str().unwrap().into());
            }
        }
    }
    let mut found = BTreeSet::new();
    walk(root, root, &mut found);
    found
}

async fn number(db: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db).await.unwrap()
}

/// Wait until this counts so many.
async fn until(db: &PgPool, sql: &'static str, wanted: i64) {
    let waited = timeout(Duration::from_secs(60), async {
        while number(db, sql).await != wanted {
            sleep(Duration::from_millis(100)).await;
        }
    });
    assert!(waited.await.is_ok(), "{sql}: {}", number(db, sql).await);
}

const DONE: &str = "SELECT count(*) FROM river_job WHERE kind='library_scan'
    AND state NOT IN ('completed','cancelled','discarded')";
const SHOWN: &str = "SELECT count(*) FROM entities WHERE kind='movie' AND available";

async fn scan(api: &Api<'_>, db: &PgPool, library: &str) {
    let scans = format!("/v1/admin/libraries/{library}/scans");
    api.request(Method::POST, &scans, Some(&json!({})), 202)
        .await;
    until(db, DONE, 0).await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn unwanted_files_go_to_the_trash_and_come_back() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let workers = Service::new(url.clone());
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let other = Api::login(&service, &server, &viewer).await;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("Films");
    for (name, more) in [
        ("Alpha (2001)", &[".en.srt"][..]),
        ("Beta (2002)", &[]),
        ("Gamma (2003)", &[]),
    ] {
        let folder = root.join(name);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(format!("{name}.mkv")), name).unwrap();
        fs::write(folder.join("poster.jpg"), format!("picture of {name}")).unwrap();
        for ending in more {
            fs::write(folder.join(format!("{name}{ending}")), "words").unwrap();
        }
    }
    // Heya does not know this one, so it stays.
    fs::write(root.join("Beta (2002)/ticket.pdf"), "a ticket").unwrap();
    let all = files(&root);
    let library = api
        .request(
            Method::POST,
            "/v1/admin/libraries",
            Some(&json!({"name":"films","kind":"movies",
                "paths":[{"storage":"local","path":root}]})),
            201,
        )
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let _worker = workers.start("worker").await;
    scan(&api, &db, &library).await;
    until(&db, SHOWN, 3).await;
    let ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM entities WHERE kind='movie' ORDER BY title")
            .fetch_all(&db)
            .await
            .unwrap();
    let (alpha, beta) = (ids[0], ids[1]);
    sqlx::query(
        "WITH play AS (INSERT INTO account_items(account_id,entity_id,position,position_unit,play_count)
             SELECT id,$1,500,'ms',3 FROM accounts WHERE username='viewer'),
         list AS (INSERT INTO lists(origin,id,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,account_id,type,name)
             SELECT 'saved',uuidv7(),false,'off',false,now(),'{}',false,id,'playlist','kept' FROM accounts WHERE username='viewer' RETURNING id)
         INSERT INTO list_items(origin,id,queue_removed,queue_shuffle_added,queue_dj_added,list_id,entity_id,position) SELECT 'saved',uuidv7(),false,false,false,id,$1,0 FROM list",
    )
    .bind(alpha)
    .execute(&db)
    .await
    .unwrap();

    let chosen = json!({"items":[alpha, beta]});
    let preview = format!("{TRASH}/preview");
    other
        .request(Method::POST, &preview, Some(&chosen), 403)
        .await;
    let shown = api
        .request(Method::POST, &preview, Some(&chosen), 200)
        .await;
    let paths: BTreeSet<&str> = shown["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    let moving = [
        "Alpha (2001)/Alpha (2001).en.srt",
        "Alpha (2001)/Alpha (2001).mkv",
        "Alpha (2001)/poster.jpg",
        "Beta (2002)/Beta (2002).mkv",
        "Beta (2002)/poster.jpg",
    ];
    assert_eq!(paths, BTreeSet::from(moving));
    assert_eq!(shown["blocked"], json!([]));
    assert_eq!(shown["titles"][0]["plays"], 3);
    assert_eq!(shown["titles"][0]["playlists"], 1);
    assert_eq!(shown["titles"][0]["stays"], false);
    assert_eq!(shown["titles"][1]["plays"], 0);
    assert_eq!(files(&root), all, "a preview changes nothing");

    let confirm =
        |count: i64| json!({"items":[alpha, beta],"count":count,"size_bytes":shown["size_bytes"]});
    let refused = api
        .request(Method::POST, TRASH, Some(&confirm(4)), 409)
        .await;
    assert_eq!(refused["code"], "list_changed");
    assert_eq!(files(&root), all);
    // One file has changed since the scan.
    fs::write(root.join("Beta (2002)/Beta (2002).mkv"), "a better copy").unwrap();
    let removed = api
        .request(Method::POST, TRASH, Some(&confirm(5)), 200)
        .await;
    assert_eq!(removed["files"], 4);
    assert_eq!(removed["failed"][0]["path"], moving[3]);
    let removal = removed["id"].as_str().unwrap().to_owned();
    let there = files(&root);
    for path in moving {
        let kept = path == moving[3];
        assert_eq!(there.contains(path), kept, "{path}");
        let trashed = format!(".heya-trash/{removal}/{path}");
        assert_eq!(there.contains(&trashed), !kept, "{path}");
    }
    assert_eq!(there.len(), all.len());
    assert!(!root.join("Alpha (2001)").exists());
    until(&db, SHOWN, 2).await;

    let listed = api.get(TRASH).await;
    assert_eq!(listed[0]["id"], removal.as_str());
    assert_eq!(listed[0]["files"], 4);
    assert_eq!(listed[0]["removed_by"], "owner");
    assert_eq!(listed[0]["old"], false);
    let folder = root.join(".heya-trash").join(&removal);
    assert_eq!(listed[0]["folders"], json!([folder]));

    // A scan does not see the trash, and clearing missing files spares it.
    scan(&api, &db, &library).await;
    let trashed = "SELECT count(*) FROM library_files WHERE path LIKE '.heya-trash%'";
    assert_eq!(number(&db, trashed).await, 0);
    let shown = clean(&api, "missing_files").await;
    let missing = part(&shown, "missing_files");
    assert_eq!(
        (&missing["files"], &missing["last_result"]["files"]),
        (&json!(0), &json!(0))
    );
    assert_eq!(number(&db, SHOWN).await, 2);

    // Somebody put another poster at the old place. Theirs stays.
    let poster = root.join("Alpha (2001)/poster.jpg");
    fs::create_dir(root.join("Alpha (2001)")).unwrap();
    fs::write(&poster, "a new picture").unwrap();
    let restore = format!("{TRASH}/{removal}/restore");
    other.request(Method::POST, &restore, None, 403).await;
    let back = api.request(Method::POST, &restore, None, 200).await;
    assert_eq!(back["files"], 3);
    assert_eq!(back["failed"][0]["path"], "Alpha (2001)/poster.jpg");
    assert_eq!(fs::read(&poster).unwrap(), b"a new picture");
    assert!(folder.join("Alpha (2001)/poster.jpg").exists());
    until(&db, DONE, 0).await;
    until(&db, SHOWN, 3).await;
    let kept: Value = sqlx::query_scalar(
        "SELECT jsonb_build_array(e.available,p.play_count,
             (SELECT count(*) FROM list_items i WHERE i.origin='saved' AND i.entity_id=e.id))
         FROM entities e JOIN account_items p ON p.position_unit IS NOT NULL AND p.entity_id=e.id WHERE e.id=$1",
    )
    .bind(alpha)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(kept, json!([true, 3, 1]));

    // The rest comes back when its place is free.
    fs::remove_file(&poster).unwrap();
    let back = api.request(Method::POST, &restore, None, 200).await;
    assert_eq!(back["failed"], json!([]));
    assert_eq!(files(&root), all);
    assert_eq!(api.get(TRASH).await, json!([]));
    api.request(Method::POST, &restore, None, 404).await;
    until(&db, DONE, 0).await;

    // Deleting for good takes what the preview showed and nothing else.
    let chosen = json!({"items":[alpha]});
    let shown = api
        .request(Method::POST, &preview, Some(&chosen), 200)
        .await;
    let confirm = json!({"items":[alpha],"count":shown["count"],"size_bytes":shown["size_bytes"]});
    let removed = api.request(Method::POST, TRASH, Some(&confirm), 200).await;
    assert_eq!(removed["files"], 3);
    let removal = removed["id"].as_str().unwrap();
    let (delete, list) = (format!("{TRASH}/delete"), format!("{TRASH}/delete/preview"));
    let older = json!({"older_than_days":30});
    let none = api.request(Method::POST, &list, Some(&older), 200).await;
    assert_eq!(none["count"], 0, "it is not old yet");
    sqlx::query("UPDATE file_operations SET removed_at=removed_at-interval '31 days' WHERE operation='trash'")
        .execute(&db)
        .await
        .unwrap();
    other.request(Method::POST, &list, Some(&older), 403).await;
    let shown = api.request(Method::POST, &list, Some(&older), 200).await;
    assert_eq!(shown["count"], 3);
    assert_eq!(shown["removals"], json!([removal]));
    let confirm =
        |count: i64| json!({"removals":[removal],"count":count,"size_bytes":shown["size_bytes"]});
    other
        .request(Method::POST, &delete, Some(&confirm(3)), 403)
        .await;
    let before = files(&root);
    api.request(Method::POST, &delete, Some(&confirm(2)), 409)
        .await;
    assert_eq!(files(&root), before);
    // Somebody changed one of them in the trash. It stays.
    let changed = format!(".heya-trash/{removal}/Alpha (2001)/poster.jpg");
    fs::write(root.join(&changed), "painted over").unwrap();
    let deleted = api
        .request(Method::POST, &delete, Some(&confirm(3)), 200)
        .await;
    assert_eq!(deleted["files"], 2);
    assert_eq!(deleted["failed"][0]["path"], "Alpha (2001)/poster.jpg");
    let left: BTreeSet<String> = before
        .into_iter()
        .filter(|path| !path.starts_with(".heya-trash") || *path == changed)
        .collect();
    assert_eq!(files(&root), left);
    assert_eq!(api.get(TRASH).await[0]["files"], 1);
    let plays =
        "SELECT count(*) FROM account_items WHERE position_unit IS NOT NULL AND play_count=3";
    assert_eq!(number(&db, plays).await, 1);
}
