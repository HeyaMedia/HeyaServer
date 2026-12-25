use std::sync::{Arc, Mutex};

use axum::{Json, Router, extract::State, routing::get};
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

#[derive(Default)]
struct Feed {
    stream: Uuid,
    changes: Vec<Value>,
}

type Shared = Arc<Mutex<Feed>>;

async fn changes(State(feed): State<Shared>) -> Json<Value> {
    let feed = feed.lock().unwrap();
    let head = feed.changes.len();
    // Every page holds the whole feed: an old redirect arrives again each time.
    Json(json!({"stream_id":feed.stream,"head":head,"next":head,"changes":feed.changes}))
}

fn redirect(feed: &Shared, old: Uuid, new: Uuid) {
    let mut feed = feed.lock().unwrap();
    let seq = feed.changes.len() + 1;
    feed.changes.push(
        json!({"seq":seq,"entity_id":old,"language":"und","revision":1,
        "action":"redirect","target":new}),
    );
}

async fn sync(service: &Service, db: &PgPool) {
    sqlx::query("UPDATE metadata_sync SET cursor=0,last_sync_at=NULL")
        .execute(db)
        .await
        .unwrap();
    service.cli(&["metadata", "sync"]).await;
}

async fn sql(db: &PgPool, text: &'static str) {
    sqlx::raw_sql(text).execute(db).await.unwrap();
}

async fn id(db: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar("SELECT md5($1)::uuid")
        .bind(name)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn keys(db: &PgPool, person: Uuid) -> Option<Vec<String>> {
    sqlx::query_scalar("SELECT external_keys FROM people WHERE id=$1")
        .bind(person)
        .fetch_optional(db)
        .await
        .unwrap()
}

/// The titles of a person, with their places in the cast.
async fn cast(db: &PgPool, person: Uuid) -> Vec<(String, i32)> {
    sqlx::query_as(
        "SELECT e.title,c.ordinal FROM credits c JOIN entities e ON e.id=c.entity_id
         WHERE c.person_id=$1 ORDER BY e.title,c.ordinal",
    )
    .bind(person)
    .fetch_all(db)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn two_people_who_are_one_are_joined() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let feed = Shared::default();
    feed.lock().unwrap().stream = Uuid::new_v4();
    let stream = feed.lock().unwrap().stream;
    let app = Router::new()
        .route("/v1/changes", get(changes))
        .route(
            "/v1/completions",
            get(move || async move {
                Json(json!({"stream_id":stream,"head":0,"next":0,"completions":[]}))
            }),
        )
        .with_state(feed.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.setting("HEYA_METADATA_URL", origin);
    service.setting("HEYA_METADATA_TOKEN", "redirect-fixture");
    service.cli(&["migrate"]).await;
    let folder = data.path().join("Films");
    std::fs::create_dir_all(&folder).unwrap();
    service
        .json(&[
            "library",
            "add",
            "Films",
            "movies",
            folder.to_str().unwrap(),
        ])
        .await;
    let reader = service.account("reader", "Films").await;
    // The first read only takes the head of the feed.
    service.cli(&["metadata", "sync"]).await;

    let [only, old, new, last] = [1u128, 2, 3, 4].map(Uuid::from_u128);
    for film in ["First", "Second"] {
        sqlx::query(
            "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
             SELECT md5($1)::uuid,id,$1,$1,lower($1),$1,'movie' FROM libraries",
        )
        .bind(film)
        .execute(&db)
        .await
        .unwrap();
    }
    for (person, key) in [("only", only), ("gone", old), ("kept", new)] {
        sqlx::query(
            "INSERT INTO people(id,name,external_keys)
             VALUES(md5($1)::uuid,$1,ARRAY['provider:person:'||$2::uuid::text])",
        )
        .bind(person)
        .bind(key)
        .execute(&db)
        .await
        .unwrap();
    }
    sql(
        &db,
        "INSERT INTO credits(entity_id,person_id,role,character,ordinal)
         SELECT md5(film)::uuid,md5(person)::uuid,'cast',part,place FROM (VALUES
           ('First','only','Cook',3),('First','gone','Captain',0),
           ('First','kept','Captain',5),('Second','gone','Pilot',1))
           c(film,person,part,place);
         INSERT INTO lists(id,account_id,type,name,rules)
         SELECT md5('smart')::uuid,a.id,'list','Theirs',
             jsonb_build_object('rules',jsonb_build_array(
                 jsonb_build_object('field','person','id',md5('gone')::uuid)))
         FROM accounts a WHERE a.username='reader';",
    )
    .await;
    let (only_id, gone, kept) = (
        id(&db, "only").await,
        id(&db, "gone").await,
        id(&db, "kept").await,
    );

    // Nobody here has the new record: the person keeps the local ID.
    redirect(&feed, only, Uuid::from_u128(11));
    // Both are here: they become one.
    redirect(&feed, old, new);
    for delivery in 0..2 {
        sync(&service, &db).await;
        assert_eq!(
            keys(&db, only_id).await.unwrap(),
            [
                format!("provider:person:{}", Uuid::from_u128(11)),
                format!("provider:person:{only}")
            ],
            "delivery {delivery}"
        );
        assert_eq!(cast(&db, only_id).await, [("First".to_owned(), 3)]);
        assert_eq!(keys(&db, gone).await, None);
        assert_eq!(
            keys(&db, kept).await.unwrap(),
            [
                format!("provider:person:{new}"),
                format!("provider:person:{old}"),
                format!("local:{gone}")
            ],
            "delivery {delivery}"
        );
        // One credit where both had it, at the earlier place.
        assert_eq!(
            cast(&db, kept).await,
            [("First".to_owned(), 0), ("Second".to_owned(), 1)]
        );
    }
    let rules: String = sqlx::query_scalar("SELECT rules::text FROM lists WHERE name='Theirs'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(rules.contains(&kept.to_string()) && !rules.contains(&gone.to_string()));

    // A later redirect of the kept record ends the chain at its last record.
    redirect(&feed, new, last);
    sync(&service, &db).await;
    assert_eq!(
        keys(&db, kept).await.unwrap()[0],
        format!("provider:person:{last}")
    );

    sql(
        &db,
        "UPDATE people SET photo='https://static.tvmaze.com/uploads/images/1.jpg' WHERE name='kept'",
    )
    .await;
    // A page that still has the old ID shows the kept person and their titles.
    let running = service.start("serve").await;
    let api = Api::login(&service, &running, &reader).await;
    for person in [gone, kept] {
        let page = api.get(&format!("/v1/people/{person}")).await;
        assert_eq!(page["name"], "kept");
        assert!(page["photo"].is_string());
        assert_eq!(page["photo_credit"]["label"], "TVmaze");
        let titles = api
            .request(
                Method::GET,
                &format!("/v1/browse?view=person&person={person}"),
                None,
                200,
            )
            .await;
        assert_eq!(titles["items"].as_array().unwrap().len(), 2);
    }
    running.stop().await;
    upstream.abort();
}
