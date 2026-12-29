use std::sync::{Arc, Mutex};

use axum::{Json, Router, extract::State, routing::post};
use reqwest::{Method, Url};
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{Api, Postgres, Service, eventually};

type Asked = Arc<Mutex<Vec<Value>>>;

/// Knows the song 1, the album 2 and the artist 3, and no other record.
async fn names(State(asked): State<Asked>, Json(query): Json<Value>) -> Json<Value> {
    asked.lock().unwrap().push(query["ids"].clone());
    Json(json!([
        {"id":Uuid::from_u128(1),"names":[
            {"name":"Heavy Rotation","language":"ja","source":"release"},
            {"name":"Hevy Rotasion","source":"hint"},
            {"name":"Something new","source":"not yet known"}]},
        {"id":Uuid::from_u128(2),"names":[]},
        {"id":Uuid::from_u128(3),"names":[{"name":"Paper Lantern","source":"release"}]},
    ]))
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_japanese_song_is_found_by_its_english_and_romaji_names() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let asked = Asked::default();
    let app = Router::new()
        .route("/v1/catalog/names", post(names))
        .with_state(asked.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.setting("HEYA_METADATA_URL", origin);
    service.cli(&["migrate"]).await;
    let folder = data.path().join("Music");
    std::fs::create_dir_all(&folder).unwrap();
    service
        .json(&["library", "add", "Music", "music", folder.to_str().unwrap()])
        .await;
    let viewer = service.account("viewer", "Music").await;
    // `matched` has a record. `copy` is the same song without one, and nobody
    // knows `kana`. `other` only has the words in its title.
    sqlx::raw_sql(
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind,parent_id)
         SELECT md5(k)::uuid,l.id,k,t,lower(t),t,heya_search_fold(t||' '||a),v.kind,CASE WHEN p<>'' THEN md5(p)::uuid END
         FROM libraries l CROSS JOIN (VALUES
             (1,'artist','AKB48','','artist',''),
             (2,'album','Best','AKB48','album','artist'),
             (3,'matched','ヘビーローテーション','AKB48','track','album'),
             (4,'copy','ヘビーローテーション','AKB48','track','album'),
             (5,'kana','さくら','AKB48','track','album'),
             (6,'other','A heavy rotation of songs','AKB48','track','album'),
             (7,'korean','종이등','','artist','')) v(n,k,t,a,kind,p) ORDER BY n;
         INSERT INTO entity_specs(kind,id) VALUES('artist',md5('artist')::uuid),('artist',md5('korean')::uuid);
         INSERT INTO entity_specs(kind,id,primary_artist_id) VALUES('album',md5('album')::uuid,md5('artist')::uuid);
         INSERT INTO entity_specs(kind,disc_number,id,track_number)
         SELECT 'track',1,md5(k)::uuid,n FROM (VALUES ('matched',1),('copy',2),('kana',3),('other',4)) v(k,n);
         INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key,language)
         VALUES(md5('matched')::uuid,'ready','00000000-0000-0000-0000-000000000001','en-US'),
               (md5('album')::uuid,'ready','00000000-0000-0000-0000-000000000002','en-US'),
               (md5('korean')::uuid,'ready','00000000-0000-0000-0000-000000000003','en-US')
         ON CONFLICT(entity_id) DO UPDATE SET match_state='ready',language=excluded.language,
             provider_entity_key=excluded.provider_entity_key",
    )
    .execute(&db)
    .await
    .unwrap();

    let worker = service.start("worker").await;
    eventually("every song has its names", async || {
        let done: i64 = sqlx::query_scalar(
            "SELECT count(DISTINCT entity_id) FROM entity_fields WHERE field_type='name'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        (done == 4).then_some(())
    })
    .await;
    worker.stop().await;
    let sources: Vec<String> = sqlx::query_scalar(
        "SELECT source||':'||name FROM entity_fields WHERE field_type='name' AND entity_id=md5('matched')::uuid
         ORDER BY position",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        sources,
        [
            "release:Heavy Rotation",
            "hint:Hevy Rotasion",
            "sound:hebiirooteeshon",
            "sound:hebiroteshon"
        ]
    );
    // Nobody asks for the album: its title is in Latin letters.
    let songs = json!([Uuid::from_u128(1)]);
    let artists = json!([Uuid::from_u128(3)]);
    assert_eq!(*asked.lock().unwrap(), [songs, artists]);

    let running = service.start("serve").await;
    let api = Api::login(&service, &running, &viewer).await;
    let search = async |group: &str, query: &str| -> Vec<(String, Value)> {
        let mut url = Url::parse("http://localhost/v1/browse").unwrap();
        url.query_pairs_mut()
            .append_pair("view", "search")
            .append_pair("group", group)
            .append_pair("q", query);
        let path = format!("/v1/browse?{}", url.query().unwrap());
        let page = api.request(Method::GET, &path, None, 200).await;
        // The items also hold the albums and artists of the songs.
        let items = page["items"].as_array().unwrap();
        let shelf = page["search"]["sections"][0]["shelf"].as_str();
        let hits = shelf.and_then(|shelf| page["shelves"][shelf].as_array());
        hits.into_iter()
            .flatten()
            .map(|id| items.iter().find(|item| item["id"] == *id).unwrap())
            .map(|song| {
                let title = song["title"].as_str().unwrap().to_owned();
                (title, song["known_as"].clone())
            })
            .collect()
    };
    let titles = async |query: &str| search("songs", query).await;
    let japanese = ("ヘビーローテーション".to_owned(), json!("Heavy Rotation"));
    // The name counts like a title: before a title that only holds the words.
    let found = titles("heavy rotation").await;
    assert_eq!(found[..2], [japanese.clone(), japanese.clone()]);
    assert_eq!(found[2], ("A heavy rotation of songs".into(), Value::Null));
    for query in [
        "hebi rotation",
        "heavy rotation akb48",
        "ヘビーローテーション",
    ] {
        let found = titles(query).await;
        assert!(
            found.starts_with(&[japanese.clone(), japanese.clone()]),
            "{query}: {found:?}"
        );
    }
    // How it sounds is for search only.
    assert_eq!(titles("sakura").await, [("さくら".into(), Value::Null)]);

    // An artist is found by the name that releases use.
    let korean = [("종이등".into(), json!("Paper Lantern"))];
    assert_eq!(search("music", "paper lantern").await, korean);

    // A song that loses its record loses the names that came with it.
    sqlx::raw_sql(
        "UPDATE entity_metadata SET provider_entity_key=NULL,match_state='no_match'
         WHERE entity_id=md5('matched')::uuid;
         UPDATE entities SET display_title='Cherry' WHERE id=md5('kana')::uuid",
    )
    .execute(&db)
    .await
    .unwrap();
    let worker = service.start("worker").await;
    eventually("the names are gone", async || {
        let left: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM entity_fields WHERE field_type='name' AND source='release'
                 AND entity_id=md5('matched')::uuid",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        (left == 0).then_some(())
    })
    .await;
    worker.stop().await;
    // A title that is in Latin letters now has no other names either.
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM entity_fields WHERE field_type='name' AND entity_id=md5('kana')::uuid")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(left, 0);
    upstream.abort();
}
