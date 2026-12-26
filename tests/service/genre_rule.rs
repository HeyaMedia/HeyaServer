use std::sync::{Arc, Mutex};

use axum::{Json, Router, extract::State, routing::post};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Postgres, Service, eventually};

type Asked = Arc<Mutex<Vec<Value>>>;

/// Knows the records 1 to 3. Record 4 is unknown to it.
async fn genres(State(asked): State<Asked>, Json(query): Json<Value>) -> Json<Value> {
    asked.lock().unwrap().push(query["ids"].clone());
    let known = |number: u128, genres: Value| {
        let id = Uuid::from_u128(number);
        query["ids"]
            .as_array()
            .unwrap()
            .contains(&json!(id))
            .then(|| json!({"id":id,"genres":genres}))
    };
    Json(json!(
        [
            known(
                1,
                json!(["Electronic", "house", "House", "Special Purpose"])
            ),
            known(2, json!([])),
            known(3, json!(["Jazz"])),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
    ))
}

/// The genres of each title in their order, with where each comes from.
async fn stored(db: &PgPool) -> Vec<(String, i32, String)> {
    sqlx::query_as(
        "SELECT e.title,d.ordinal,d.value FROM entities_details d
         JOIN entities e ON e.id=d.entity_id WHERE d.key='genre' ORDER BY e.title,d.ordinal",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_new_rule_for_genres_reaches_titles_that_are_matched_already() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let asked = Asked::default();
    let app = Router::new()
        .route("/v1/catalog/genres", post(genres))
        .with_state(asked.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.setting("HEYA_METADATA_URL", origin);
    service.setting("HEYA_METADATA_TOKEN", "genre-fixture");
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
    // `Tagged` has a genre from its files, and a person chose those of `Edited`.
    sqlx::raw_sql(
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,changed_at)
         SELECT md5(title)::uuid,l.id,title,title,lower(title),title,'movie','2020-01-01'
         FROM libraries l, unnest(ARRAY['Edited','Emptied','Tagged','Unknown']) title;
         INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key)
         SELECT md5(name)::uuid,'ready',('00000000-0000-0000-0000-00000000000'||n)::uuid
         FROM (VALUES ('Tagged',1),('Emptied',2),('Edited',3),('Unknown',4)) v(name,n);
         INSERT INTO entities_details(entity_id,key,ordinal,value)
         SELECT md5(name)::uuid,'genre',ordinal,value FROM (VALUES
             ('Tagged',0,'House'),('Tagged',10000,'interview'),('Tagged',10001,'Electronic'),
             ('Emptied',10000,'offizielle charts'),('Unknown',10000,'Rock'),
             ('Edited',10000,'interview')) v(name,ordinal,value);
         INSERT INTO entity_overrides(entity_id,key,value)
         VALUES(md5('Edited')::uuid,'genre','[\"Mine\"]')",
    )
    .execute(&db)
    .await
    .unwrap();

    let worker = service.start("worker").await;
    let marker = async || -> Option<String> {
        sqlx::query_scalar("SELECT value FROM config WHERE account_id IS NULL AND key='genre_fill'")
            .fetch_optional(&db)
            .await
            .unwrap()
    };
    eventually("every title was asked about", async || {
        (marker().await.as_deref() == Some("1:done")).then_some(())
    })
    .await;
    worker.stop().await;
    let rows = stored(&db).await;
    let rows: Vec<_> = rows
        .iter()
        .map(|(title, ordinal, value)| (&title[..], *ordinal, &value[..]))
        .collect();
    assert_eq!(
        rows,
        [
            ("Edited", 10_000, "interview"),
            ("Tagged", 0, "House"),
            ("Tagged", 10_000, "Electronic"),
            ("Unknown", 10_000, "Rock"),
        ]
    );
    let changed: Vec<String> = sqlx::query_scalar(
        "SELECT title FROM entities WHERE changed_at>'2021-01-01' ORDER BY title",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(changed, ["Emptied", "Tagged"]);

    // Once is enough.
    let worker = service.start("worker").await;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    worker.stop().await;
    assert_eq!(asked.lock().unwrap().len(), 1);
    upstream.abort();
}
