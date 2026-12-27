//! A series of albums is found by its names, follows the library and shows an
//! account only what is open to it.
use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{Api, Postgres, Service, eventually};

async fn settled(db: &sqlx::PgPool) {
    eventually("the series are known", async || {
        sqlx::query_scalar::<_, bool>("SELECT NOT EXISTS(SELECT FROM music_collections_due)")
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
        "UPDATE music_collections SET musicbrainz_id=md5('x')::uuid;
         INSERT INTO music_collection_places(collection_id,place,position,label,title,year)
         SELECT id,9,4,'Vol. 4','Night Trains, Vol. 4',2000 FROM music_collections",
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
