use std::collections::HashMap;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::support::{Api, Postgres, Service};

type Items = HashMap<String, String>;

async fn seed(db: &PgPool) -> Items {
    sqlx::raw_sql(r#"
        INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
        SELECT md5(item.key)::uuid,l.id,item.key,item.title,item.title,item.title,item.kind,md5(item.parent)::uuid
        FROM (VALUES
          ('show','The Show','series',NULL),
          ('specials','Specials','season','show'),
          ('special','Special','episode','specials'),
          ('one','Season One','season','show'),
          ('two','Season Two','season','show')
        ) AS item(key,title,kind,parent) CROSS JOIN libraries l WHERE l.name='shows';
        INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,duration_ms,parent_id,available)
          SELECT md5(n::text)::uuid,l.id,n::text,'Part '||n,'Part '||n,'Part '||n,'episode',100000,
              md5(CASE WHEN n<=201 THEN 'one' ELSE 'two' END)::uuid,n<>203
          FROM generate_series(1,203) n CROSS JOIN libraries l WHERE l.name='shows';
        INSERT INTO tv_series(id) VALUES (md5('show')::uuid);
        INSERT INTO tv_seasons(id,season_number) VALUES
          (md5('specials')::uuid,0),(md5('one')::uuid,1),(md5('two')::uuid,2);
        INSERT INTO tv_episodes(id,episode_number) VALUES (md5('special')::uuid,1);
        INSERT INTO tv_episodes(id,episode_number)
          SELECT md5(n::text)::uuid,CASE WHEN n<=201 THEN n ELSE n-201 END FROM generate_series(1,203) n;
        INSERT INTO library_files(id,library_path_id,path,class,size_bytes,modified_at,content_stamp,duration_ms,probed_at,library_id)
          SELECT e.id,p.id,e.entity_key||'.mkv','primary',123,now(),e.entity_key,100000,now(),e.library_id
          FROM entities e JOIN library_paths p ON p.library_id=e.library_id WHERE e.kind='episode';
        INSERT INTO file_streams(file_id,kind,codec) SELECT id,'video','h264' FROM entities WHERE kind='episode';
        INSERT INTO entity_files(entity_id,file_id,part_number,library_id) SELECT id,id,1,library_id FROM entities WHERE kind='episode';
        INSERT INTO file_segments(file_id,kind,title,start_ms,end_ms)
          VALUES (md5('202')::uuid,'chapter','End Credits',80000,100000);
    "#).execute(db).await.unwrap();
    sqlx::query_as::<_, (String, String)>("SELECT entity_key,id::text FROM entities")
        .fetch_all(db)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

struct Progress<'a> {
    api: Api<'a>,
    ids: &'a Items,
}

impl Progress<'_> {
    fn route(&self, key: &str) -> String {
        format!("/v1/items/{}", self.ids[key])
    }

    async fn item(&self, key: &str) -> Value {
        self.api.get(&self.route(key)).await["item"].take()
    }

    async fn browse(&self, key: &str, suffix: &str) -> Value {
        self.api
            .get(&format!(
                "/v1/browse?view=detail&id={}{suffix}",
                self.ids[key]
            ))
            .await
    }

    async fn detail(&self, key: &str) -> Value {
        self.browse(key, "").await["detail"].take()
    }

    async fn home(&self) -> (Value, u64) {
        let mut home = self.api.get("/v1/browse?view=home").await;
        (
            home["shelves"]["continuing"].take(),
            home["totals"]["in_progress_tv"].as_u64().unwrap_or(0),
        )
    }

    async fn write(
        &self,
        key: &str,
        suffix: &str,
        method: Method,
        body: Value,
        code: u16,
    ) -> Value {
        self.api
            .request(
                method,
                &format!("{}{suffix}", self.route(key)),
                Some(&body),
                code,
            )
            .await
    }

    async fn update(&self, key: &str, position: u64) -> Value {
        self.write(
            key,
            "/progress?return_item=true",
            Method::PUT,
            json!({"position": position, "unit": "ms"}),
            200,
        )
        .await
    }

    async fn watched(&self, key: &str, finished: bool) -> Value {
        self.write(
            key,
            "/watched?return_item=true",
            Method::PUT,
            json!({"finished": finished}),
            200,
        )
        .await
    }

    async fn undo(&self, key: &str, receipt: &Value) -> Value {
        self.write(key, "/watched/undo", Method::POST, receipt.clone(), 200)
            .await
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn watch_progress_across_devices() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    service
        .cli(&[
            "library",
            "add",
            "shows",
            "tv",
            folder.path().to_str().unwrap(),
        ])
        .await;
    let first = service.account("viewer", "shows").await;
    let second = service.account("other", "shows").await;
    let ids = seed(&db).await;
    let server = service.start("serve").await;
    let viewer = Progress {
        api: Api::login(&service, &server, &first).await,
        ids: &ids,
    };
    let device = Progress {
        api: Api::login(&service, &server, &first).await,
        ids: &ids,
    };
    let other = Progress {
        api: Api::login(&service, &server, &second).await,
        ids: &ids,
    };
    let empty = (json!([]), 0);

    assert_eq!(
        device.detail("show").await["primary"],
        json!({"action":"play","item_id":ids["1"],"position_ms":0,"season":1,"number":1})
    );
    assert_eq!(
        device.detail("show").await["sections"][0]["layout"],
        "seasons"
    );
    assert_eq!(device.detail("specials").await["next_id"], ids["one"]);
    let season_two = device.detail("two").await;
    assert_eq!(season_two["previous_id"], ids["one"]);
    assert!(season_two["next_id"].is_null());
    assert_eq!(device.detail("201").await["next_id"], ids["202"]);
    assert_eq!(season_two["sections"][0]["total"], 1);
    let show = device.item("show").await;
    assert_eq!(show["next"]["id"], ids["1"]);
    assert_eq!(show["playable"], true);
    assert_eq!(device.item("one").await["next"]["playable"], true);
    let last = device.item("201").await;
    assert_eq!(last["previous_id"], ids["200"]);
    assert_eq!(last["next_id"], ids["202"]);
    assert!(device.item("1").await["previous_id"].is_null());
    assert!(device.item("202").await["next_id"].is_null());
    viewer.watched("2", true).await;
    assert_eq!(device.item("show").await["next"]["id"], ids["3"]);
    assert_eq!(device.home().await, (json!([ids["3"]]), 1));
    viewer.watched("2", false).await;
    assert_eq!(device.item("show").await["total_count"], 202);
    assert_eq!(device.item("specials").await["next"]["id"], ids["special"]);
    assert_eq!(device.item("1").await["season"], 1);
    assert_eq!(viewer.update("201", 500).await["resume_position"], 0);
    assert_eq!(device.home().await, empty);
    let played = viewer.update("201", 50_000).await;
    assert_eq!(played["progress_fraction"], 0.5);
    assert_eq!(played["resume_position"], 50_000);
    assert_eq!(
        viewer.update("201", 50_000).await["progress_at"],
        played["progress_at"]
    );
    assert_eq!(
        viewer
            .write(
                "201",
                "/progress?return_item=true",
                Method::PUT,
                json!({"position":12000,"unit":"ms","observed_at":"2000-01-01T00:00:00Z"}),
                200
            )
            .await["position"],
        50_000
    );
    viewer
        .write(
            "201",
            "/progress",
            Method::PUT,
            json!({"position":90000,"unit":"ms","file_id":ids["2"]}),
            404,
        )
        .await;
    assert_eq!(device.home().await, (json!([ids["201"]]), 1));
    assert_eq!(device.item("show").await["next"]["id"], ids["201"]);
    assert_eq!(other.item("show").await["watch_state"], "unwatched");

    let season = device.browse("one", "").await;
    assert!(
        !season["shelves"]["children"]
            .as_array()
            .unwrap()
            .contains(&json!(ids["201"]))
    );
    let plan = &season["detail"];
    assert_eq!(plan["previous_id"], ids["specials"]);
    assert_eq!(plan["next_id"], ids["two"]);
    assert_eq!(
        plan["primary"],
        json!({"action":"resume","item_id":ids["201"],"position_ms":50000,"season":1,"number":201})
    );
    assert_eq!(device.detail("show").await["primary"], plan["primary"]);
    assert_eq!(device.detail("201").await["primary"], plan["primary"]);
    assert_eq!(other.detail("one").await["primary"]["item_id"], ids["1"]);
    assert_eq!(plan["sections"].as_array().unwrap().len(), 1);
    let episodes = &plan["sections"][0];
    assert_eq!(episodes["total"], 201);
    assert_eq!(episodes["shelf"], "children");
    assert_eq!(
        episodes["more"],
        json!({"view":"detail","id":ids["one"],"offset":200,"library_id":null})
    );
    let tail = device.browse("one", "&offset=200").await;
    assert_eq!(tail["shelves"]["children"], json!([ids["201"]]));
    assert!(tail["detail"]["sections"][0]["more"].is_null());
    let row = season["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == ids["one"])
        .unwrap();
    assert_eq!(row["next"]["number"], 201);
    assert_eq!(row["next"]["position"], 50_000);
    assert_eq!(row["started_count"], 1);
    assert!((row["progress_fraction"].as_f64().unwrap() - 0.5 / 201.0).abs() < 1e-8);

    assert_eq!(viewer.update("201", 95_000).await["finished"], true);
    let bulk = viewer.watched("one", true).await;
    assert_eq!(bulk["watch_state"], "watched");
    assert_eq!(bulk["changed"], 200);
    let undo = json!({"undo": bulk["undo"]});
    let no_restore = json!({"restored": 0, "skipped": 0});
    assert_eq!(other.undo("one", &undo).await, no_restore);
    assert_eq!(device.undo("two", &undo).await["restored"], 0);
    viewer.update("2", 17_000).await;
    assert_eq!(
        device.undo("one", &undo).await,
        json!({"restored": 199, "skipped": 1})
    );
    assert_eq!(device.undo("one", &undo).await, no_restore);
    assert_eq!(device.item("2").await["resume_position"], 17_000);
    assert_eq!(device.item("one").await["watched_count"], 1);
    assert_eq!(viewer.watched("one", true).await["watched_count"], 201);
    let show = device.item("show").await;
    assert_eq!(show["watched_count"], 201);
    assert_eq!(show["total_count"], 202);
    assert_eq!(show["next"]["id"], ids["202"]);
    assert_eq!(show["next"]["season"], 2);
    assert_eq!(device.home().await, (json!([ids["202"]]), 1));
    viewer
        .write(
            "202",
            "/continue",
            Method::PUT,
            json!({"hidden": true}),
            204,
        )
        .await;
    assert_eq!(device.home().await, empty);
    assert_eq!(device.item("show").await["continue_hidden"], true);
    assert_eq!(viewer.update("202", 79_000).await["finished"], false);
    assert_eq!(device.home().await, (json!([ids["202"]]), 1));
    assert_eq!(viewer.update("202", 80_000).await["finished"], true);
    assert_eq!(device.item("show").await["finished"], true);
    assert_eq!(device.item("special").await["finished"], false);
    assert_eq!(
        device.detail("show").await["primary"],
        json!({"action":"replay","item_id":ids["1"],"position_ms":0,"season":1,"number":1})
    );
    assert_eq!(device.home().await, empty);
    assert_eq!(
        viewer.watched("show", false).await["watch_state"],
        "unwatched"
    );
    assert_eq!(
        viewer.watched("show", true).await["progress_fraction"].as_f64(),
        Some(1.0)
    );
    assert_eq!(device.item("1").await["resume_position"], 0);
    let unavailable: i64 =
        sqlx::query_scalar("SELECT count(*) FROM entity_progress WHERE entity_id=md5('203')::uuid")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(unavailable, 0);
    assert_eq!(other.item("show").await["watched_count"], 0);
    sqlx::query("UPDATE entities SET available=false WHERE entity_key IN ('specials','two')")
        .execute(&db)
        .await
        .unwrap();
    let long_show = device.browse("show", "").await;
    assert_eq!(long_show["detail"]["sections"][0]["layout"], "seasons");
    assert_eq!(long_show["shelves"]["previews"], json!([ids["1"]]));
    let season = device.detail("one").await;
    assert!(season["previous_id"].is_null() && season["next_id"].is_null());
    service.cli(&["user", "revoke", "viewer", "shows"]).await;
    device
        .api
        .request(
            Method::GET,
            &format!("/v1/browse?view=detail&id={}", ids["one"]),
            None,
            404,
        )
        .await;
    device
        .api
        .request(Method::GET, &device.route("show"), None, 404)
        .await;
    device
        .write(
            "one",
            "/watched",
            Method::PUT,
            json!({"finished": false}),
            404,
        )
        .await;
    assert_eq!(device.home().await, empty);
    server.stop().await;
}
