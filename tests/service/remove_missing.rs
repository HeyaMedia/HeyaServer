//! Removing missing files deletes rows, so it must refuse whenever it cannot
//! know that the files are gone.
use std::{fs, path::Path, time::Duration};

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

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

async fn title(db: &PgPool, title: &str) -> Uuid {
    sqlx::query_scalar("SELECT id FROM entities WHERE title=$1")
        .bind(title)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn refused(api: &Api<'_>, db: &PgPool, missing: &str, before: &Value) {
    let answer = api.request(Method::DELETE, missing, None, 409).await;
    assert_eq!(answer["code"], "library_folder_unavailable");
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
    let library_id: Uuid = library.parse().unwrap();
    let missing = format!("/v1/admin/libraries/{library}/missing");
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
        "INSERT INTO entity_progress(account_id,entity_id,position,position_unit)
         SELECT id,$1,500,'ms' FROM accounts WHERE username='owner'",
    )
    .bind(title(&db, "Alpha").await)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "WITH list AS (INSERT INTO lists(account_id,type,name)
             SELECT id,'playlist','kept' FROM accounts WHERE username='owner' RETURNING id)
         INSERT INTO list_items(list_id,entity_id,position) SELECT id,$1,0 FROM list",
    )
    .bind(title(&db, "Delta").await)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO entity_overrides(entity_id,key,value) VALUES($1,'title','Epsilon')")
        .bind(title(&db, "Epsilon").await)
        .execute(&db)
        .await
        .unwrap();

    for name in FILMS.into_iter().filter(|name| *name != STAYING) {
        fs::remove_file(folder.join(name)).unwrap();
    }
    // A scan marks nothing on its own: it holds what it did not find. One that
    // was already on its way may answer for the request.
    let held = format!("{missing}/held");
    let seen = timeout(Duration::from_secs(60), async {
        loop {
            let seen = api.get(&held).await;
            if seen["total"] == 4 {
                break seen;
            }
            scan(&api, &db, &library).await;
            sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("files held");
    api.request(
        Method::POST,
        &held,
        Some(&json!({"as_of":seen["as_of"],"total":seen["total"]})),
        200,
    )
    .await;
    assert_eq!(api.get(&missing).await["files"], 4);
    let before = rows(&db).await;

    // The folder is unplugged and an empty one stands in its place.
    let away = base.join("Away");
    fs::rename(&folder, &away).unwrap();
    fs::create_dir(&folder).unwrap();
    refused(&api, &db, &missing, &before).await;
    fs::remove_dir(&folder).unwrap();
    fs::rename(&away, &folder).unwrap();

    // A folder is added after the folders were read and before the library is
    // locked. Holding the row keeps the request between the two.
    let other = base.join("Other");
    films(&other);
    let mut holder = db.begin().await.unwrap();
    sqlx::query("SELECT id FROM libraries WHERE id=$1 FOR UPDATE")
        .bind(library_id)
        .execute(&mut *holder)
        .await
        .unwrap();
    let request = refused(&api, &db, &missing, &before);
    let add = async {
        timeout(Duration::from_secs(20), async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM pg_stat_activity
                     WHERE datname=current_database() AND wait_event_type='Lock'
                       AND query LIKE 'SELECT kind FROM libraries%')",
            )
            .fetch_one(&db)
            .await
            .unwrap()
            {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the request waits for the library");
        sqlx::query(
            "WITH path AS (INSERT INTO library_paths(library_id,path) VALUES($1,$2) RETURNING id)
             INSERT INTO libraries_config(library_id,library_path_id,key,value)
             SELECT $1,id,'share_type','local' FROM path",
        )
        .bind(library_id)
        .bind(other.to_str().unwrap())
        .execute(&mut *holder)
        .await
        .unwrap();
        holder.commit().await.unwrap();
    };
    tokio::join!(request, add);
    sqlx::query("DELETE FROM library_paths WHERE library_id=$1 AND path=$2")
        .bind(library_id)
        .bind(other.to_str().unwrap())
        .execute(&db)
        .await
        .unwrap();

    // With the folder in place, the missing files go and nothing else.
    let removed = api.request(Method::DELETE, &missing, None, 200).await;
    assert_eq!(removed["removed_files"], 4);
    assert_eq!(removed["kept_files"], 0);
    assert_eq!(removed["removed_titles"], 1);
    assert_eq!(removed["kept_titles"], 3);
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
