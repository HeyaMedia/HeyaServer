//! Removing missing files deletes rows, so it must refuse whenever it cannot
//! know that the files are gone.
use std::{fs, path::Path, time::Duration};

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use super::clean_up::{clean, part};
use super::support::{Api, Postgres, Service};

const FILMS: [&str; 5] = [
    "Alpha (2001).mkv",
    "Beta (2002).mkv",
    "Gamma (2003).mkv",
    "Delta (2004).mkv",
    "Epsilon (2005).mkv",
];
const STAYING: &str = "Gamma (2003).mkv";

async fn scan(api: &Api<'_>, db: &PgPool, library: &str) {
    let job = api
        .request(
            Method::POST,
            &format!("/v1/admin/libraries/{library}/scans"),
            Some(&json!({})),
            202,
        )
        .await["job_id"]
        .as_i64()
        .unwrap();
    timeout(Duration::from_secs(60), async {
        loop {
            let state: String = sqlx::query_scalar("SELECT state::text FROM river_job WHERE id=$1")
                .bind(job)
                .fetch_one(db)
                .await
                .unwrap();
            if state == "completed" {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("scan completion");
}

/// Everything that removing missing files can delete.
async fn rows(db: &PgPool) -> Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
             'files', (SELECT jsonb_agg(path||':'||status ORDER BY path) FROM library_files),
             'titles', (SELECT jsonb_agg(title ORDER BY title) FROM entities))",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

async fn number(db: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM library_files WHERE status='missing'")
        .fetch_one(db)
        .await
        .unwrap()
}

async fn title(db: &PgPool, title: &str) -> Uuid {
    sqlx::query_scalar("SELECT id FROM entities WHERE title=$1")
        .bind(title)
        .fetch_one(db)
        .await
        .unwrap()
}

/// The clean-up runs and leaves every row alone.
async fn refused(api: &Api<'_>, db: &PgPool, before: &Value) {
    clean(api, "missing_files").await;
    assert_eq!(&rows(db).await, before);
}

fn films(folder: &Path) {
    fs::create_dir(folder).unwrap();
    for name in FILMS {
        fs::write(folder.join(name), name).unwrap();
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn removing_missing_files_deletes_only_what_is_known_to_be_gone() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let workers = Service::new(url.clone());
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let credentials = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &credentials).await;

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let folder = base.join("Films");
    films(&folder);
    let library = api
        .request(
            Method::POST,
            "/v1/admin/libraries",
            Some(&json!({"name":"films","kind":"movies",
                "paths":[{"storage":"local","path":folder}]})),
            201,
        )
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let worker = workers.start("worker").await;
    scan(&api, &db, &library).await;
    // Titles are made after the scan job ends.
    timeout(Duration::from_secs(60), async {
        while sqlx::query_scalar::<_, i64>("SELECT count(*) FROM entities")
            .fetch_one(&db)
            .await
            .unwrap()
            < 5
        {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("indexed titles");

    // One title of each kind that must stay: progress, a list entry, an edit.
    sqlx::query(
        "INSERT INTO account_items(account_id,entity_id,position,position_unit)
         SELECT id,$1,500,'ms' FROM accounts WHERE username='owner'",
    )
    .bind(title(&db, "Alpha").await)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "WITH list AS (INSERT INTO lists(origin,id,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,account_id,type,name)
             SELECT 'saved',uuidv7(),false,'off',false,now(),'{}',false,id,'playlist','kept' FROM accounts WHERE username='owner' RETURNING id)
         INSERT INTO list_items(origin,id,queue_removed,queue_shuffle_added,queue_dj_added,list_id,entity_id,position) SELECT 'saved',uuidv7(),false,false,false,id,$1,0 FROM list",
    )
    .bind(title(&db, "Delta").await)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO entity_fields(field_type,entity_id,key,value) VALUES('edit',$1,'title','Epsilon')")
        .bind(title(&db, "Epsilon").await)
        .execute(&db)
        .await
        .unwrap();

    for name in FILMS.into_iter().filter(|name| *name != STAYING) {
        fs::remove_file(folder.join(name)).unwrap();
    }
    // The scan hides what is gone by itself. One that was already on its way
    // may answer for the request.
    timeout(Duration::from_secs(60), async {
        while number(&db).await != 4 {
            scan(&api, &db, &library).await;
            sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("files hidden");
    let before = rows(&db).await;

    // The folder is unplugged and an empty one stands in its place.
    let away = base.join("Away");
    fs::rename(&folder, &away).unwrap();
    refused(&api, &db, &before).await;
    fs::create_dir(&folder).unwrap();
    refused(&api, &db, &before).await;
    fs::remove_dir(&folder).unwrap();
    fs::rename(&away, &folder).unwrap();

    // With the folder in place, the missing files go and nothing else.
    let shown = clean(&api, "missing_files").await;
    let removed = &part(&shown, "missing_files")["last_result"];
    assert_eq!(
        (&removed["files"], &removed["titles"]),
        (&json!(4), &json!(1))
    );
    // What the probe made of the file that is there is not this test's matter.
    let files: Vec<(String, bool)> =
        sqlx::query_as("SELECT path,status='missing' FROM library_files")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(files, [(STAYING.to_owned(), false)]);
    assert_eq!(
        rows(&db).await["titles"],
        json!(["Alpha", "Delta", "Epsilon", "Gamma"])
    );
    worker.stop().await;
}
