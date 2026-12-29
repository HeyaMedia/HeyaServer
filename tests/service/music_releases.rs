//! New releases of the artists of an account, from saved metadata.
use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{fs, path::Path};
use uuid::Uuid;

use super::support::{Api, Postgres, Service, eventually};

fn record(root: &Path, key: &str, items: &Value) {
    let folder = root.join("metadata").join(&key[30..]);
    fs::create_dir_all(&folder).unwrap();
    let file = fs::File::create(folder.join(format!("{key}.json.gz"))).unwrap();
    let mut encoder = GzEncoder::new(file, Compression::fast());
    serde_json::to_writer(
        &mut encoder,
        &json!({"display_links":{"discography":items}}),
    )
    .unwrap();
    encoder.finish().unwrap();
}

async fn day(db: &PgPool, days: i32) -> String {
    sqlx::query_scalar("SELECT ((now() AT TIME ZONE 'utc')::date+$1)::text")
        .bind(days)
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn new_releases_are_those_of_the_artists_of_the_account() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let folder = data.path().join("Music");
    fs::create_dir_all(&folder).unwrap();
    service
        .json(&["library", "add", "Music", "music", folder.to_str().unwrap()])
        .await;
    let viewer = service.account("viewer", "Music").await;
    let quiet = service.account("quiet", "Music").await;
    let id = |n: u128| json!(Uuid::from_u128(n));
    let (old, new, next) = (
        day(&db, -300).await,
        day(&db, -10).await,
        day(&db, 20).await,
    );
    let key = |end: &str| format!("{:0>32}", end);
    record(
        data.path(),
        &key("aa"),
        &json!([
            {"type":"Album","total":4,"items":[
                {"id":id(1),"title":"Tomorrow","date":next},
                {"id":id(2),"title":"Here Now","date":new,"cover":"https://example.org/x.jpg"},
                {"id":id(3),"title":"HERE NOW","date":new},
                {"id":id(4),"title":"Long Ago","date":old}]},
            {"type":"Single","total":1,"items":[{"id":id(5),"title":"One Song","date":new}]}]),
    );
    for (end, n, title) in [("bb", 6, "Loved One"), ("cc", 7, "Never Played")] {
        let items =
            json!([{"type":"EP","total":1,"items":[{"id":id(n),"title":title,"date":new}]}]);
        record(data.path(), &key(end), &items);
    }
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
         SELECT md5(k)::uuid,l.id,k,t,lower(t),t,v.kind,CASE WHEN p<>'' THEN md5(p)::uuid END
         FROM libraries l CROSS JOIN (VALUES
             (1,'ann','Ann','artist',''),(2,'bo','Bo','artist',''),(3,'cy','Cy','artist',''),
             (4,'here','Here Now','album','ann'),(5,'song','A Song','track','here')) v(n,k,t,kind,p)
         ORDER BY n;
         INSERT INTO entity_metadata(entity_id,kind,match_state,provider_entity_key,document_key)
         SELECT md5(k)::uuid,'artist','ready',md5('record '||k)::uuid,d FROM (VALUES
             ('ann','{}'),('bo','{}'),('cy','{}')) v(k,d)
         ON CONFLICT (entity_id) DO UPDATE SET match_state='ready',
             provider_entity_key=excluded.provider_entity_key,document_key=excluded.document_key;
         INSERT INTO account_album_plays(account_id,album_id,plays,taste)
         SELECT id,md5('here')::uuid,5,1 FROM accounts WHERE username='viewer'
         ON CONFLICT (account_id,album_id) DO UPDATE SET plays=5;
         WITH l AS (INSERT INTO lists(origin,id,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,account_id,type) SELECT 'saved',uuidv7(),false,'off',false,now(),ARRAY[]::text[],false,id,'loved' FROM accounts
                    WHERE username='viewer' RETURNING id)
         INSERT INTO list_items(origin,id,queue_removed,queue_shuffle_added,queue_dj_added,list_id,entity_id,position) SELECT 'saved',uuidv7(),false,false,false,id,md5('bo')::uuid,0 FROM l",
        key("aa"),
        key("bb"),
        key("cc")
    )))
    .execute(&db)
    .await
    .unwrap();

    let worker = service.start("worker").await;
    eventually("all three artists are read", async || {
        sqlx::query_scalar::<_, bool>("SELECT count(*)=3 FROM steps WHERE family='releases'")
            .fetch_one(&db)
            .await
            .unwrap()
            .then_some(())
    })
    .await;
    let running = service.start("serve").await;
    let api = Api::login(&service, &running, &viewer).await;
    let titles = |list: &Value| -> Vec<String> {
        let rows = list.as_array().unwrap().iter();
        rows.map(|r| r["title"].as_str().unwrap().to_owned())
            .collect()
    };
    let page = api.get("/v1/music/releases").await;
    // Both listings of one album are one, and the library has it.
    assert_eq!(titles(&page["recent"]), ["Here Now", "Loved One"], "{page}");
    assert_eq!(page["recent"][0]["type"], "Album");
    assert_eq!(page["recent"][0]["date"], json!(new));
    assert!(page["recent"][0]["album_id"].is_string(), "{page}");
    assert!(!page.to_string().contains("example.org"), "{page}");
    assert_eq!(page["recent"][1]["album_id"], Value::Null);
    assert_eq!(titles(&page["coming"]), ["Tomorrow"]);
    let all = api.get("/v1/music/releases?singles=true").await;
    assert_eq!(all["recent"].as_array().unwrap().len(), 3, "{all}");

    let api = Api::login(&service, &running, &quiet).await;
    assert_eq!(
        api.get("/v1/music/releases").await,
        json!({"recent":[],"coming":[]})
    );
    running.stop().await;
    worker.stop().await;
}
