use serde_json::Value;
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_empty_search_page_shows_only_what_the_account_may_see() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    for name in ["films", "adult", "music"] {
        let path = root.path().join(name);
        std::fs::create_dir(&path).unwrap();
        let kind = if name == "music" { "music" } else { "movies" };
        let path = path.to_str().unwrap();
        service.cli(&["library", "add", name, kind, path]).await;
    }
    let grown = service.account("grown", "films").await;
    service.cli(&["user", "grant", "grown", "adult"]).await;
    service.cli(&["user", "grant", "grown", "music"]).await;
    let child = service.account("child", "films").await;
    sqlx::query("UPDATE accounts SET max_age=12,show_unrated=false WHERE username='child'")
        .execute(&db)
        .await
        .unwrap();

    let actor: Uuid =
        sqlx::query_scalar("INSERT INTO people(name) VALUES('Ada Actor') RETURNING id")
            .fetch_one(&db)
            .await
            .unwrap();
    // Ten films for children and, in a library of their own, ten for adults.
    for (library, genre, age) in [("films", "Family", 7_i16), ("adult", "Horror", 18)] {
        for n in 0..10 {
            let title = format!("{genre} {n}");
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO entities(library_id,entity_key,title,sort_title,display_title,kind,rating)
                 SELECT id,$1,$1,lower($1),$1,'movie',8 FROM libraries WHERE name=$2
                 RETURNING id",
            )
            .bind(&title)
            .bind(library)
            .fetch_one(&db)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
                 VALUES('detail',$1,'genre',0,$2),('detail',$1,'artwork_poster',0,'/'||$1::text||'.jpg'),
                       ('detail',$1,'artwork_backdrop',0,'/wide'||$1::text||'.jpg')",
            )
            .bind(id)
            .bind(genre)
            .execute(&db)
            .await
            .unwrap();
            // The server works the age out as the details are written.
            sqlx::query("UPDATE entities SET min_age=$2 WHERE id=$1")
                .bind(id)
                .bind(age)
                .execute(&db)
                .await
                .unwrap();
            sqlx::query("INSERT INTO item_credits(credit_type,ordinal,entity_id,person_id,role) VALUES('person',0,$1,$2,'cast')")
                .bind(id)
                .bind(actor)
                .execute(&db)
                .await
                .unwrap();
        }
    }
    let running = service.start("serve").await;
    let read = async |account: &Value| {
        let api = Api::login(&service, &running, account).await;
        api.get("/v1/search/start").await
    };
    let tiles = |page: &Value| -> Vec<(String, i64)> {
        let tiles = page["tiles"].as_array().unwrap().iter();
        tiles
            .map(|t| {
                (
                    t["value"].as_str().unwrap().into(),
                    t["count"].as_i64().unwrap(),
                )
            })
            .collect()
    };
    let row = |page: &Value, id: &str| -> Option<Value> {
        let rows = page["rows"].as_array().unwrap();
        rows.iter().find(|row| row["id"] == id).cloned()
    };

    let page = read(&grown).await;
    assert_eq!(
        tiles(&page),
        [("Family".to_string(), 10), ("Horror".to_string(), 10)],
        "{page}"
    );
    let pictures: Vec<_> = page["tiles"].as_array().unwrap().iter().collect();
    assert!(
        pictures.iter().all(|t| t["image_url"].is_string()),
        "{page}"
    );
    assert!(page["backdrop"]["image_url"].is_string(), "{page}");
    let unwatched = row(&page, "unwatched").expect("unwatched");
    assert_eq!(unwatched["items"].as_array().unwrap().len(), 12, "{page}");
    let acting = row(&page, "person").expect("person");
    assert_eq!(acting["title_item"]["title"], "Ada Actor", "{page}");
    // The other eight of the twenty: no title is in two rows.
    assert_eq!(acting["items"].as_array().unwrap().len(), 8, "{page}");
    assert!(row(&page, "not_heard").is_none(), "{page}");
    // The same all day.
    assert_eq!(read(&grown).await["rows"], page["rows"]);

    let page = read(&child).await;
    assert_eq!(tiles(&page), [("Family".to_string(), 10)], "{page}");
    assert!(!page.to_string().contains("Horror"), "{page}");
    let unwatched = row(&page, "unwatched").expect("unwatched");
    assert_eq!(unwatched["items"].as_array().unwrap().len(), 10, "{page}");
    running.stop().await;
}
