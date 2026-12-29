//! The performers of a compilation whose files say only "Various Artists".
use axum::{Json, Router, extract::Path, routing};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Api, Postgres, Service, eventually};

const SONG: Uuid = Uuid::from_u128(0xa1);
const OTHER: Uuid = Uuid::from_u128(0xa2);

/// The first record credits two artists, the second one with the special name.
async fn service_of_records() -> String {
    let links = |Path(id): Path<Uuid>| async move {
        let mbid = |n: u128| json!({"kind":"artist","scheme":"musicbrainz","value":mbid(n)});
        let named = |title: &str, target: Value| json!({"title":title,"relation":"artist_credit","target":target,"credits":[]});
        let links = match id {
            SONG => vec![named("The Swimmers", mbid(1)), named("Ada Echo", mbid(2))],
            OTHER => vec![named("Later Band", mbid(3))],
            _ => vec![named("[unknown]", mbid(4))],
        };
        Json(json!({"revision":1,"next":null,"links":links}))
    };
    // Too large, so the client reads the records one by one.
    let exchange = |Json(sent): Json<Value>| async move {
        let many =
            |key: &str, answer: Value| vec![answer; sent[key].as_array().map_or(0, Vec::len)];
        let nothing = json!({"request_id":Uuid::nil(),"state":"no_match","candidates":[]});
        let nothing = json!({"status":200,"result":nothing});
        Json(json!({"receipts":many("receipts", nothing.clone()),
            "lookups":many("lookups", nothing),"records":many("records", json!({"status":413}))}))
    };
    let app = Router::new()
        .route("/v1/exchange", routing::post(exchange))
        .route("/v1/catalog/{id}/links", routing::get(links));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

fn mbid(n: u128) -> Uuid {
    Uuid::from_u128(0x1234_5678_9abc_4def_8123_4567_89ab_cd00 + n)
}

async fn id(db: &PgPool, key: &str) -> Uuid {
    sqlx::query_scalar("SELECT md5($1)::uuid")
        .bind(key)
        .fetch_one(db)
        .await
        .unwrap()
}

/// The performers of a song and the record that names each.
async fn credits(db: &PgPool, song: &str) -> Vec<(String, Option<Uuid>)> {
    sqlx::query_as(
        "SELECT a.title,c.record FROM item_credits c JOIN entities a ON c.credit_type='artist' AND a.id=c.artist_id
         WHERE c.entity_id=md5($1)::uuid ORDER BY c.position,a.title",
    )
    .bind(song)
    .fetch_all(db)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_compilation_names_the_performers_of_its_records() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.setting("HEYA_METADATA_URL", &service_of_records().await);
    service.cli(&["migrate"]).await;
    let folder = data.path().join("Music");
    std::fs::create_dir_all(&folder).unwrap();
    service
        .json(&["library", "add", "Music", "music", folder.to_str().unwrap()])
        .await;
    let viewer = service.account("viewer", "Music").await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id,available)
         SELECT md5(k)::uuid,l.id,k,t,lower(t),t,v.kind,CASE WHEN p<>'' THEN md5(p)::uuid END,true
         FROM libraries l CROSS JOIN (VALUES
             (1,'various','Various','artist',''),(2,'swim','The Swimmers','artist',''),
             (3,'dance','Dance 1','album','various'),(4,'one','Silver','track','dance'),
             (5,'two','Gold','track','dance'),(6,'three','Nameless','track','dance')) v(n,k,t,kind,p)
         ORDER BY n;
         INSERT INTO entity_specs(kind,id) SELECT 'artist',id FROM entities WHERE kind='artist' ON CONFLICT DO NOTHING;
         INSERT INTO entity_specs(kind,id,primary_artist_id)
             SELECT 'album',id,parent_id FROM entities WHERE kind='album' ON CONFLICT DO NOTHING;
         INSERT INTO entity_specs(kind,disc_number,id) SELECT 'track',1,id FROM entities WHERE kind='track' ON CONFLICT DO NOTHING;
         INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
             VALUES ('detail',md5('swim')::uuid,'musicbrainz',0,'{}');
         INSERT INTO music_contributors(entity_id,source,ordinal,role,label,name)
             SELECT md5(k)::uuid,'local',n,'performer','artist',name FROM (VALUES
                 ('one',0,'Various Artists'),('two',0,'Various Artists'),('two',1,'Tag Singer'),
                 ('three',0,'Various Artists')) v(k,n,name);
         INSERT INTO entity_metadata(entity_id,kind,match_state,provider_entity_key)
         SELECT md5(k)::uuid,'track','ready',r::uuid FROM (VALUES
             ('one','{SONG}'),('two','{SONG}'),('three','{}')) v(k,r)
         ON CONFLICT (entity_id) DO UPDATE SET match_state='ready',
             provider_entity_key=excluded.provider_entity_key",
        mbid(1),
        Uuid::from_u128(0xa3)
    )))
    .execute(&db)
    .await
    .unwrap();

    let worker = service.start("worker").await;
    eventually("the first song has its performers", async || {
        (credits(&db, "one").await.len() == 2).then_some(())
    })
    .await;
    let named = |name: &str, record| (name.to_owned(), record);
    assert_eq!(
        credits(&db, "one").await,
        [
            named("The Swimmers", Some(SONG)),
            named("Ada Echo", Some(SONG))
        ]
    );
    // A name in the tags goes before the record.
    assert_eq!(credits(&db, "two").await, [named("Tag Singer", None)]);
    assert_eq!(credits(&db, "three").await, []);
    let swimmers: i64 =
        sqlx::query_scalar("SELECT count(*) FROM entities WHERE title='The Swimmers'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(swimmers, 1, "the artist that is there is taken");
    worker.stop().await;

    // These songs have no files, so the pass took them for gone.
    let show = "UPDATE entities SET available=true";
    sqlx::query(show).execute(&db).await.unwrap();
    let running = service.start("serve").await;
    let api = Api::login(&service, &running, &viewer).await;
    let song = &api
        .get(&format!("/v1/items/{}", id(&db, "one").await))
        .await["item"];
    assert_eq!(song["creator"], "The Swimmers, Ada Echo", "{song}");
    assert_eq!(song["performers"][1]["title"], "Ada Echo");
    assert_eq!(song["performers"][0]["id"], json!(id(&db, "swim").await));
    let song = &api
        .get(&format!("/v1/items/{}", id(&db, "three").await))
        .await["item"];
    assert_eq!(song["creator"], "Various", "{song}");
    assert!(song.get("performers").is_none(), "{song}");
    running.stop().await;

    sqlx::query(show).execute(&db).await.unwrap();
    // Another match takes the performers of the first one along.
    sqlx::query(
        "UPDATE entity_metadata SET provider_entity_key=$1 WHERE entity_id=md5('one')::uuid",
    )
    .bind(OTHER)
    .execute(&db)
    .await
    .unwrap();
    let worker = service.start("worker").await;
    eventually("the new record names another", async || {
        (credits(&db, "one").await == [("Later Band".to_owned(), Some(OTHER))]).then_some(())
    })
    .await;
    worker.stop().await;
}
