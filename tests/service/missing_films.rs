use std::{
    collections::HashMap,
    fs,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

/// The stub's collections. 645 answers "pending" once, 7 does not answer and
/// every film names the collection that its ID selects.
#[derive(Default)]
struct Stub {
    films: HashMap<Uuid, u64>,
    records: HashMap<Uuid, u64>,
    requests: usize,
    fetches: usize,
}

type Shared = Arc<Mutex<Stub>>;

fn record_id(collection: u64) -> Uuid {
    Uuid::from_u128(0xc000_0000 + u128::from(collection))
}

fn member(tmdb: u64) -> Uuid {
    Uuid::from_u128(0xf000_0000 + u128::from(tmdb))
}

async fn record(State(stub): State<Shared>, Path(id): Path<Uuid>) -> Response {
    let collection = {
        let mut stub = stub.lock().unwrap();
        stub.requests += 1;
        let collection = stub.records[&id];
        if collection == 645 {
            stub.fetches += 1;
            if stub.fetches == 1 {
                return (
                    StatusCode::ACCEPTED,
                    [("retry-after", "1")],
                    Json(json!({"request_id": Uuid::from_u128(1)})),
                )
                    .into_response();
            }
        }
        collection
    };
    if collection == 7 {
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
    (
        [("etag", "\"fixture\""), ("x-heya-freshness", "fresh")],
        Json(json!({"revision":1,"record":{
            "id":id,"title":"Spy Collection","overview":"Every mission.","language":"en-US",
            "detail":{"kind":"collection"},"ids":{},"aliases":[],"genres":[],"ratings":[],
            "artwork":[
                {"id":"1","source":"tmdb","category":"poster","path":"/own-poster.jpg"},
                {"id":"2","source":"tmdb","category":"backdrop","path":"/own-backdrop.jpg"}
            ],"counts":{},"evidence":{},"policy":1
        }})),
    )
        .into_response()
}

#[derive(serde::Deserialize)]
struct Page {
    relation: String,
    offset: Option<usize>,
}

async fn links(
    State(stub): State<Shared>,
    Path(id): Path<Uuid>,
    Query(page): Query<Page>,
) -> Json<Value> {
    let mut stub = stub.lock().unwrap();
    stub.requests += 1;
    let link = |relation: &str, kind: &str, tmdb: u64, entity: Uuid, date: Value| {
        json!({"relation":relation,"title":format!("Film {tmdb}"),"date":date,
            "target":{"kind":kind,"scheme":"tmdb","value":tmdb.to_string()},
            "entity_id":entity,"image":"/poster.jpg"})
    };
    if page.relation == "collection" {
        let collection = stub.films[&id];
        let target = record_id(collection);
        stub.records.insert(target, collection);
        let found = link("collection", "collection", collection, target, Value::Null);
        return Json(json!({"revision":1,"links":[found],"next":null}));
    }
    // Two pages, out of release order.
    let films = [
        (6, Value::Null),
        (5, json!("2999-01-01")),
        (4, json!("1971-12-14")),
        (1, json!("1962-10-05")),
        (2, json!("1963-10-10")),
        (3, json!("1964-09-17")),
    ];
    let start = page.offset.unwrap_or(0);
    let next = (start + 4 < films.len()).then_some(start + 4);
    let links: Vec<_> = films
        .into_iter()
        .skip(start)
        .take(4)
        .map(|(tmdb, date)| link("member", "movie", tmdb, member(tmdb), date))
        .collect();
    Json(json!({"revision":1,"links":links,"next":next}))
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn missing_collection_films_follow_grants_and_the_metadata_service() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let stub = Shared::default();
    let app = Router::new()
        .route("/v1/catalog/{id}", get(record))
        .route("/v1/catalog/{id}/links", get(links))
        .with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.setting("HEYA_METADATA_URL", origin);
    service.cli(&["migrate"]).await;
    for name in ["Films", "Extra", "Hidden", "Quiet", "Empty"] {
        let folder = data.path().join(name);
        fs::create_dir_all(&folder).unwrap();
        service
            .json(&["library", "add", name, "movies", folder.to_str().unwrap()])
            .await;
    }
    sqlx::query(
        "UPDATE libraries_config SET value='false' WHERE key='metadata_lookups'
         AND library_id=(SELECT id FROM libraries WHERE name='Quiet')",
    )
    .execute(&db)
    .await
    .unwrap();
    for (key, name) in [
        (Some("tmdb:collection:645"), "Spy Collection"),
        (Some("tmdb:collection:7"), "Slow Collection"),
        (Some("tmdb:collection:8"), "Lost Collection"),
        (Some("tmdb:collection:9"), "Quiet Collection"),
        (Some("tmdb:collection:10"), "Secret Collection"),
        (None, "Handmade"),
    ] {
        sqlx::query(
            "INSERT INTO lists(origin,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,id,type,name,collection_key)
             VALUES('saved',false,'off',false,now(),ARRAY[]::text[],false,md5($1)::uuid,'collection',$1,$2)",
        )
        .bind(name)
        .bind(key)
        .execute(&db)
        .await
        .unwrap();
    }
    // Name, library, TMDB ID, provider record and collection.
    for (film, library, tmdb, record, list) in [
        (
            "Listed",
            "Films",
            Some(1),
            Some(member(1)),
            Some("Spy Collection"),
        ),
        // Not listed in the collection: one known by TMDB ID, one by its record.
        ("By number", "Extra", Some(2), None, None),
        ("By record", "Extra", None, Some(member(3)), None),
        (
            "Elsewhere",
            "Hidden",
            Some(4),
            Some(member(4)),
            Some("Spy Collection"),
        ),
        (
            "Slow",
            "Films",
            Some(70),
            Some(member(70)),
            Some("Slow Collection"),
        ),
        (
            "Lost",
            "Films",
            Some(80),
            Some(member(80)),
            Some("Lost Collection"),
        ),
        (
            "Quiet",
            "Quiet",
            Some(90),
            Some(member(90)),
            Some("Quiet Collection"),
        ),
        (
            "Secret",
            "Hidden",
            Some(100),
            Some(member(100)),
            Some("Secret Collection"),
        ),
        ("Handmade film", "Films", None, None, Some("Handmade")),
    ] {
        sqlx::query(
            "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
             SELECT md5($1)::uuid,id,$1,$1,lower($1),$1,'movie' FROM libraries WHERE name=$2",
        )
        .bind(film)
        .bind(library)
        .execute(&db)
        .await
        .unwrap();
        if let Some(tmdb) = tmdb {
            sqlx::query(
                "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
                 VALUES('detail',md5($1)::uuid,'tmdb',0,$2)",
            )
            .bind(film)
            .bind(i32::to_string(&tmdb))
            .execute(&db)
            .await
            .unwrap();
        }
        if let Some(record) = record {
            sqlx::query(
                "INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key,language)
                 VALUES(md5($1)::uuid,'ready',$2,'en-US')",
            )
            .bind(film)
            .bind(record)
            .execute(&db)
            .await
            .unwrap();
        }
        if let Some(list) = list {
            sqlx::query(
                "INSERT INTO list_items(origin,queue_removed,queue_shuffle_added,queue_dj_added,id,list_id,entity_id,position)
                 VALUES('saved',false,false,false,gen_random_uuid(),md5($1)::uuid,md5($2)::uuid,
                        (SELECT count(*) FROM list_items WHERE origin='saved' AND list_id=md5($1)::uuid))",
            )
            .bind(list)
            .bind(film)
            .execute(&db)
            .await
            .unwrap();
        }
    }
    {
        let mut stub = stub.lock().unwrap();
        stub.films.extend([
            (member(1), 645),
            (member(70), 7),
            // The record names another collection than the library does.
            (member(80), 81),
        ]);
    }
    let viewer = service.account("viewer", "Films").await;
    for library in ["Extra", "Quiet"] {
        service.cli(&["user", "grant", "viewer", library]).await;
    }
    let outsider = service.account("outsider", "Empty").await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &viewer).await;
    let other = Api::login(&service, &server, &outsider).await;
    let path = |id: u64| format!("/v1/collections/tmdb:collection:{id}/missing");

    let ids: HashMap<String, Uuid> = sqlx::query_as("SELECT title,id FROM entities")
        .fetch_all(&db)
        .await
        .unwrap()
        .into_iter()
        .collect();
    let next = |title: &str, date: Value, year: Value| json!({"item_id":ids[title],"title":title,"date":date,"year":year});
    // Without the provider's films: the one film that the catalog lists and
    // the account can open, and nothing missing.
    let none = |state: &str, held: &str| {
        json!({"state":state,"overview":null,"poster":null,"backdrop":null,"total":0,"owned":1,"watched":0,
            "next":next(held, Value::Null, Value::Null),"parts":[]})
    };
    // Nothing reaches the service for these.
    for id in [9, 999] {
        let status = if id == 9 { 200 } else { 404 };
        let answer = api
            .request(reqwest::Method::GET, &path(id), None, status)
            .await;
        if id == 9 {
            assert_eq!(answer, none("unavailable", "Quiet"));
        }
    }
    let handmade: Uuid = sqlx::query_scalar("SELECT md5('Handmade')::uuid")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(
        api.get(&format!("/v1/collections/{handmade}/missing"))
            .await,
        none("unavailable", "Handmade film")
    );
    for id in [10, 645] {
        let client = if id == 10 { &api } else { &other };
        client
            .request(reqwest::Method::GET, &path(id), None, 404)
            .await;
    }
    assert_eq!(stub.lock().unwrap().requests, 0);

    assert_eq!(api.get(&path(645)).await, none("pending", "Listed"));
    let mut answer = api.get(&path(645)).await;
    for part in answer["parts"].as_array_mut().unwrap() {
        let image = part.as_object_mut().unwrap().remove("image").unwrap();
        let own = format!("{}/{}/poster?", path(645), part["tmdb_id"]);
        assert!(image.as_str().unwrap().starts_with(&own), "{image}");
    }
    // Its own pictures, by an address of this server.
    for role in ["poster", "backdrop"] {
        let path = answer.as_object_mut().unwrap().remove(role).unwrap();
        let path = path.as_str().unwrap().to_owned();
        let own = format!("/v1/pictures/artwork/{role}?");
        assert!(path.starts_with(&own), "{path}");
        assert!(!path.contains("own-"), "{path}");
    }
    let part = |tmdb: u64, date: Value, year: Value, released: bool| {
        json!({"title":format!("Film {tmdb}"),"date":date,"year":year,
            "tmdb_id":tmdb,"released":released})
    };
    assert_eq!(
        answer,
        json!({"state":"ready","overview":"Every mission.","total":6,"owned":3,"watched":0,
            "next":next("Listed", json!("1962-10-05"), json!(1962)),"parts":[
            part(4, json!("1971-12-14"), json!(1971), true),
            part(5, json!("2999-01-01"), json!(2999), false),
            part(6, Value::Null, Value::Null, false),
        ]})
    );
    // The answer is kept, and the account's libraries are read each time.
    let requests = stub.lock().unwrap().requests;
    service.cli(&["user", "grant", "viewer", "Hidden"]).await;
    let granted = api.get(&path(645)).await;
    assert_eq!(granted["total"], 6);
    assert_eq!(granted["owned"], 4);
    assert_eq!(granted["parts"].as_array().unwrap().len(), 2);
    assert_eq!(granted["parts"][0]["tmdb_id"], 5);
    assert_eq!(stub.lock().unwrap().requests, requests);

    assert_eq!(api.get(&path(8)).await, none("unavailable", "Lost"));
    let started = Instant::now();
    assert_eq!(api.get(&path(7)).await, none("unavailable", "Slow"));
    assert!(started.elapsed() < Duration::from_secs(8));

    upstream.abort();
    let _ = upstream.await;
    // Collection 10 was never read, and its film is now visible.
    assert_eq!(api.get(&path(10)).await, none("unavailable", "Secret"));
    server.stop().await;
}
