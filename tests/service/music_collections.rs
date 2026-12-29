//! A series of albums is found by its names, follows the library and shows an
//! account only what is open to it.
use axum::{Json, Router, routing::post};
use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{Api, Postgres, Service, eventually};

async fn settled(db: &sqlx::PgPool) {
    eventually("the series are known", async || {
        sqlx::query_scalar::<_, bool>(
            "SELECT NOT EXISTS(SELECT FROM work WHERE queue='collections')",
        )
        .fetch_one(db)
        .await
        .unwrap()
        .then_some(())
    })
    .await;
}

fn album(name: &str) -> Value {
    json!(Uuid::from_bytes(md5(name)))
}

fn md5(name: &str) -> [u8; 16] {
    use md5::{Digest, Md5};
    Md5::digest(name).into()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_series_follows_the_library_and_the_rights() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    for name in ["Music", "Other"] {
        let folder = data.path().join(name);
        std::fs::create_dir_all(&folder).unwrap();
        service
            .json(&["library", "add", name, "music", folder.to_str().unwrap()])
            .await;
    }
    let viewer = service.account("viewer", "Music").await;
    let stranger = service.account("stranger", "Other").await;
    // Volume 2 is there twice, and the copy has fewer songs.
    sqlx::raw_sql(
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id,year)
         SELECT md5(k)::uuid,l.id,k,t,lower(t),t,v.kind,CASE WHEN p<>'' THEN md5(p)::uuid END,y
         FROM libraries l CROSS JOIN (VALUES
             (1,'various','Various Artists','artist','',NULL::integer),
             (2,'one','Night Trains, Vol. 1','album','various',1997),
             (3,'two','Night Trains Vol.2','album','various',1998),
             (4,'copy','Night Trains 2','album','various',2010),
             (5,'three','Night Trains Volume 3: Winter','album','various',1999),
             (6,'best','Best of Night Trains','album','various',2005),
             (7,'other','Day Boats','album','various',2006)) v(n,k,t,kind,p,y)
         WHERE l.name='Music' ORDER BY n;
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id,duration_ms)
         SELECT md5(a.entity_key||n)::uuid,a.library_id,a.entity_key||n,'s','s','s','track',a.id,1000
         FROM entities a CROSS JOIN generate_series(1,3) n WHERE a.kind='album' AND NOT (a.entity_key='copy' AND n=3)",
    )
    .execute(&db)
    .await
    .unwrap();

    let worker = service.start("worker").await;
    let running = service.start("serve").await;
    settled(&db).await;
    let api = Api::login(&service, &running, &viewer).await;
    let list = api.get("/v1/music/collections").await;
    let [series] = list["collections"].as_array().unwrap().as_slice() else {
        panic!("{list}");
    };
    let id = series["id"].as_str().unwrap().to_owned();
    assert_eq!(
        *series,
        json!({"id":id,"title":"Night Trains","artist":null,"owned":3,"total":null,
               "first_year":1997,"last_year":1999,"songs":12,"duration_ms":12000,
               "covers":[album("one"),album("two"),album("three")]})
    );
    let path = format!("/v1/music/collections/{id}");
    let page = api.get(&path).await;
    let shelves = page["shelves"].as_array().unwrap();
    assert_eq!(shelves.len(), 2);
    let labels: Vec<&Value> = shelves[0]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| &entry["label"])
        .collect();
    assert_eq!(labels, ["Vol. 1", "Vol. 2", "Vol. 3"]);
    let second = &shelves[0]["entries"][1];
    assert_eq!(second["album_id"], album("two"));
    assert_eq!(second["editions"], json!([album("copy")]));
    assert_eq!(second["year"], 1998);
    assert_eq!(shelves[1]["kind"], "special");
    assert_eq!(shelves[1]["entries"][0]["album_id"], album("best"));

    // Another library, and an ID that nothing has, look the same.
    let other = Api::login(&service, &running, &stranger).await;
    assert_eq!(
        other.get("/v1/music/collections").await,
        json!({"collections":[]})
    );
    other.request(Method::GET, &path, None, 404).await;

    // An album that is gone is left out at once, and with two volumes left
    // there is no series. The ID is the same when the album comes back.
    let show = async |shown: bool| {
        sqlx::query("UPDATE entities SET available=$1 WHERE id=md5('three')::uuid")
            .bind(shown)
            .execute(&db)
            .await
            .unwrap();
    };
    show(false).await;
    settled(&db).await;
    api.request(Method::GET, &path, None, 404).await;
    show(true).await;
    settled(&db).await;
    assert_eq!(api.get(&path).await["owned"], 3);

    // A volume that a source names and no library has stands in its place, but
    // one that is only closed to the account does not.
    sqlx::raw_sql(
        "UPDATE collection_orders SET musicbrainz_id=md5('x')::uuid WHERE category='series';
         INSERT INTO collection_slots(category,special,collection_id,place,volume_number,label,title,year)
         SELECT 'series',false,id,9,4,'Vol. 4','Night Trains, Vol. 4',2000 FROM collection_orders WHERE category='series'",
    )
    .execute(&db)
    .await
    .unwrap();
    let page = api.get(&path).await;
    assert_eq!((&page["owned"], &page["total"]), (&json!(3), &json!(4)));
    let missing = &page["shelves"][0]["entries"][3];
    assert_eq!(missing["title"], "Night Trains, Vol. 4");
    assert_eq!(missing["album_id"], Value::Null);
    sqlx::query("UPDATE entities SET available=false WHERE id=md5('one')::uuid")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        api.get("/v1/music/collections").await["collections"][0]["owned"],
        2
    );
    running.stop().await;
    worker.stop().await;
}

/// Two series: the volumes of one, and three albums by several artists whose
/// titles have no number.
async fn known_series(Json(query): Json<Value>) -> Json<Value> {
    let record = |n: u128| Uuid::from_u128(0x1234_5678_9abc_4def_8123_4567_89ab_cd00 + n);
    if !query["albums"]
        .as_array()
        .unwrap()
        .contains(&json!(record(11)))
    {
        return Json(json!([]));
    }
    Json(json!([
        {"id":record(1),"title":"Night Trains","albums":[
            {"id":record(20),"title":"Night Trains: The Lost Ones","year":2003},
            {"id":record(11),"title":"Night Trains, Vol. 1","year":1996,"number":"1"},
            {"id":record(12),"title":"Night Trains, Vol. 2","year":1998,"number":"2"},
            {"id":record(13),"title":"Night Trains, Vol. 3","year":1999,"number":"3"},
            {"id":record(14),"title":"Night Trains, Vol. 4","year":2000,"number":"4"}]},
        {"id":record(2),"title":"Sea Air","albums":[
            {"id":record(31),"title":"Sea Air: Dawn","number":"1"},
            {"id":record(32),"title":"Sea Air: Noon","number":"2"},
            {"id":record(33),"title":"Sea Air: Dusk","number":"3"}]},
        {"id":record(3),"title":"Too Few","albums":[
            {"id":record(31),"title":"Too Few 1","number":"1"},
            {"id":record(40),"title":"Too Few 2","number":"2"}]}
    ]))
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn musicbrainz_adds_the_missing_volumes_and_keeps_the_id() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let app = Router::new().route("/v1/catalog/album-series", post(known_series));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let folder = data.path().join("Music");
    std::fs::create_dir_all(&folder).unwrap();
    service
        .json(&["library", "add", "Music", "music", folder.to_str().unwrap()])
        .await;
    let viewer = service.account("viewer", "Music").await;
    // Volume 3 was matched to the record of volume 1.
    sqlx::raw_sql(
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id,year)
         SELECT md5(k)::uuid,l.id,k,t,lower(t),t,v.kind,CASE WHEN p<>'' THEN md5(p)::uuid END,2020
         FROM libraries l CROSS JOIN (VALUES
             (1,'various','Various Artists','artist',''),(2,'ann','Ann','artist',''),(3,'bo','Bo','artist',''),
             (4,'one','Night Trains, Vol. 1','album','various'),(5,'two','Night Trains 2','album','various'),
             (6,'three','Night Trains Vol. 3','album','various'),
             (7,'dawn','Sea Air: Dawn','album','ann'),(8,'noon','Sea Air: Noon','album','bo'),
             (9,'dusk','Sea Air: Dusk','album','ann')) v(n,k,t,kind,p) ORDER BY n;
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
         SELECT md5(a.entity_key||n)::uuid,a.library_id,a.entity_key||n,'s','s','s','track',a.id
         FROM entities a CROSS JOIN generate_series(1,2) n WHERE a.kind='album';
         INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
         SELECT 'detail',md5(k)::uuid,'musicbrainz',0,'12345678-9abc-4def-8123-456789abcd'||r FROM (VALUES
             ('one','0b'),('two','0c'),('three','0b'),('dawn','1f'),('noon','20'),('dusk','21')) v(k,r)",
    )
    .execute(&db)
    .await
    .unwrap();
    // First by the names alone.
    let worker = service.start("worker").await;
    settled(&db).await;
    worker.stop().await;
    let id: Uuid = sqlx::query_scalar("SELECT id FROM collection_orders WHERE category='series'")
        .fetch_one(&db)
        .await
        .unwrap();

    service.setting("HEYA_METADATA_URL", origin);
    sqlx::raw_sql(
        "DELETE FROM libraries_config WHERE key='metadata_lookups';
         INSERT INTO libraries_config(library_id,key,value) SELECT id,'metadata_lookups','true' FROM libraries",
    )
    .execute(&db)
    .await
    .unwrap();
    let worker = service.start("worker").await;
    eventually("both series are known", async || {
        let known: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM collection_orders WHERE category='series' AND musicbrainz_id IS NOT NULL",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        (known == 2).then_some(())
    })
    .await;
    let running = service.start("serve").await;
    let api = Api::login(&service, &running, &viewer).await;
    let list = api.get("/v1/music/collections").await;
    let list = list["collections"].as_array().unwrap();
    assert_eq!(list.len(), 2, "{list:?}");
    let trains = list.iter().find(|c| c["id"] == json!(id)).unwrap();
    assert_eq!((&trains["owned"], &trains["total"]), (&json!(3), &json!(4)));
    assert_eq!(trains["first_year"], 1996);
    let sea = list.iter().find(|c| c["id"] != json!(id)).unwrap();
    assert_eq!(sea["title"], "Sea Air");
    assert_eq!(sea["artist"], Value::Null);
    assert_eq!((&sea["owned"], &sea["total"]), (&json!(3), &json!(3)));

    let path = format!("/v1/music/collections/{id}");
    let volumes = async || -> Vec<(Value, Value)> {
        let page = api.get(&path).await;
        let shelves = page["shelves"].as_array().unwrap();
        shelves
            .iter()
            .flat_map(|shelf| shelf["entries"].as_array().unwrap())
            .map(|entry| (entry["title"].clone(), entry["album_id"].clone()))
            .collect()
    };
    let expected = [
        (json!("Night Trains, Vol. 1"), album("one")),
        (json!("Night Trains 2"), album("two")),
        (json!("Night Trains Vol. 3"), album("three")),
        (json!("Night Trains, Vol. 4"), Value::Null),
        (json!("Night Trains: The Lost Ones"), Value::Null),
    ];
    assert_eq!(volumes().await, expected);
    // The volumes of the source stay when an album goes, also below three.
    let show = async |shown: bool| {
        sqlx::query("UPDATE entities SET available=$1 WHERE id=md5('two')::uuid")
            .bind(shown)
            .execute(&db)
            .await
            .unwrap();
        settled(&db).await;
    };
    show(false).await;
    let left = volumes().await;
    assert_eq!(left[1], (json!("Night Trains, Vol. 2"), Value::Null));
    show(true).await;
    assert_eq!(volumes().await, expected);
    running.stop().await;
    worker.stop().await;
    upstream.abort();
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn album_series_and_viewing_orders_cannot_take_each_others_keys() {
    let pg = Postgres::start().await;
    let (_, db) = pg.database("backend").await;
    sqlx::raw_sql(
        "INSERT INTO lists(origin,id,type,name,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned)
         VALUES ('saved',md5('videos')::uuid,'collection','Videos',false,'off',false,now(),'{}',false);
         INSERT INTO collection_orders(category,id,list_id,name,position)
         VALUES ('viewing',md5('films')::uuid,md5('videos')::uuid,'First',0);
         INSERT INTO collection_orders(category,id,title) VALUES ('series',md5('albums')::uuid,'Albums');
         INSERT INTO collection_slots(category,view_order_id,position,record,kind,title)
         VALUES ('viewing',md5('films')::uuid,0,uuidv7(),'movie','Film');
         INSERT INTO collection_slots(category,collection_id,place,special)
         VALUES ('series',md5('albums')::uuid,1,false)",
    )
    .execute(&db)
    .await
    .unwrap();

    // A second parent would let either deletion take the row with it.
    for change in [
        "UPDATE collection_orders SET list_id=md5('videos')::uuid,name='Second' WHERE category='series'",
        "UPDATE collection_orders SET artist_key='a',title_key='b' WHERE category='viewing'",
        "UPDATE collection_orders SET musicbrainz_id=uuidv7() WHERE category='viewing'",
        "UPDATE collection_slots SET view_order_id=md5('films')::uuid WHERE category='series'",
        "UPDATE collection_slots SET collection_id=md5('albums')::uuid WHERE category='viewing'",
    ] {
        let error = sqlx::query(change).execute(&db).await.unwrap_err();
        assert!(
            error.as_database_error().unwrap().is_check_violation(),
            "{error}"
        );
    }
}
