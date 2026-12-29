use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_editor_walks_a_series_level_by_level() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().canonicalize().unwrap();
    service.setting("HEYA_LIBRARY_ROOTS", folder.to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let viewer = service.create_account("viewer", false).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let library = api
        .request(
            Method::POST,
            "/v1/admin/libraries",
            Some(&json!({"name":"tv","kind":"tv",
                "paths":[{"storage":"local","path":folder}]})),
            201,
        )
        .await["id"]
        .take();
    let library = Uuid::parse_str(library.as_str().unwrap()).unwrap();

    let item = async |kind: &str, parent: Option<Uuid>, title: &str| {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO entities(id,library_id,entity_key,kind,parent_id,title,sort_title,display_title)
             VALUES($1,$2,$1::text,$3,$4,$5,lower($5),$5)",
        )
        .bind(id)
        .bind(library)
        .bind(kind)
        .bind(parent)
        .bind(title)
        .execute(&db)
        .await
        .unwrap();
        id
    };
    let series = item("series", None, "Harbor").await;
    let other = item("series", None, "Atoll").await;
    sqlx::query("INSERT INTO entity_specs(kind,anime,id) SELECT 'series',false,unnest($1::uuid[])")
        .bind(vec![series, other])
        .execute(&db)
        .await
        .unwrap();
    let mut seasons = Vec::new();
    for number in [0, 2, 1] {
        let id = item("season", Some(series), &format!("Season {number}")).await;
        sqlx::query("INSERT INTO entity_specs(kind,id,season_number) VALUES('season',$1,$2)")
            .bind(id)
            .bind(number)
            .execute(&db)
            .await
            .unwrap();
        seasons.push(id);
    }
    let mut episodes = Vec::new();
    for number in [2, 1] {
        let id = item("episode", Some(seasons[2]), &format!("Part {number}")).await;
        sqlx::query("INSERT INTO entity_specs(kind,id,episode_number) VALUES('episode',$1,$2)")
            .bind(id)
            .bind(number)
            .execute(&db)
            .await
            .unwrap();
        episodes.push(id);
    }

    let tree = format!("/v1/admin/libraries/{library}/metadata/tree");
    let names = |page: &Value| {
        page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let read = async |query: String| {
        api.request(Method::GET, &format!("{tree}?{query}"), None, 200)
            .await
    };
    // A page at a time, by sort title.
    let first = read("limit=1".into()).await;
    assert_eq!(names(&first), ["Atoll"]);
    let next = first["next"].as_str().unwrap();
    let second = read(format!("limit=1&after={next}")).await;
    assert_eq!(names(&second), ["Harbor"]);
    assert_eq!(second["next"], Value::Null, "{second}");
    assert_eq!(second["rows"][0]["has_children"], true);
    assert_eq!(second["rows"][0]["missing_picture"], true);
    assert_eq!(second["rows"][0]["state"], "none");

    // Specials come last.
    let below = read(format!("parent={series}&limit=2")).await;
    assert_eq!(names(&below), ["Season 1", "Season 2"]);
    let next = below["next"].as_str().unwrap();
    let rest = read(format!("parent={series}&limit=2&after={next}")).await;
    assert_eq!(names(&rest), ["Season 0"]);
    let parts = read(format!("parent={}", seasons[2])).await;
    assert_eq!(names(&parts), ["Part 1", "Part 2"]);
    assert_eq!(parts["rows"][0]["number"], json!({"season":1,"episode":1}));

    let way = api
        .request(
            Method::GET,
            &format!("/v1/admin/metadata/{}/path", episodes[0]),
            None,
            200,
        )
        .await;
    assert_eq!(way["library_id"], json!(library));
    let steps: Vec<&str> = way["path"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["name"].as_str().unwrap())
        .collect();
    assert_eq!(steps, ["Harbor", "Season 1", "Part 2"]);
    assert_eq!(way["row"]["id"], json!(episodes[0]));

    // A search names what is above each item, and a filter needs no name.
    let search = format!("/v1/admin/libraries/{library}/metadata/search");
    let found = async |query: &str| {
        api.request(Method::GET, &format!("{search}?{query}"), None, 200)
            .await
    };
    let parts = found("q=PART&count=true&limit=1").await;
    assert_eq!(names(&parts), ["Part 1"]);
    assert_eq!(parts["total"], 2, "{parts}");
    let under: Vec<&str> = parts["rows"][0]["under"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["name"].as_str().unwrap())
        .collect();
    assert_eq!(under, ["Harbor", "Season 1"]);
    let next = parts["next"].as_str().unwrap();
    let after = found(&format!("q=part&after={next}")).await;
    assert_eq!(names(&after), ["Part 2"]);
    assert!(names(&found("q=%25").await).is_empty());
    let bare = found("missing_picture=true&kind=series").await;
    assert_eq!(names(&bare), ["Atoll", "Harbor"]);
    assert_eq!(names(&found("state=none&kind=series").await).len(), 2);
    assert!(names(&found("state=review").await).is_empty());
    sqlx::query("INSERT INTO entity_fields(field_type,entity_id,key,value) VALUES('edit',$1,'title','Atoll')")
        .bind(other)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(names(&found("edited=true").await), ["Atoll"]);

    // The whole name first, then its beginning, then the beginning of a word,
    // then the rest; a series before its seasons and they before the episodes.
    let reef = item("series", None, "Reef").await;
    let shore = item("season", Some(reef), "The Reef").await;
    for name in ["Barreef", "Into the Reef", "Reef at Night"] {
        item("episode", Some(shore), name).await;
    }
    let first = found("q=reef&limit=2").await;
    assert_eq!(names(&first), ["Reef", "Reef at Night"]);
    let next = first["next"].as_str().unwrap();
    let second = found(&format!("q=reef&limit=2&after={next}")).await;
    assert_eq!(names(&second), ["The Reef", "Into the Reef"]);
    let next = second["next"].as_str().unwrap();
    let last = found(&format!("q=reef&limit=2&after={next}")).await;
    assert_eq!(names(&last), ["Barreef"]);
    assert!(last["next"].is_null(), "{last}");
    api.request(Method::GET, &search, None, 400).await;

    // An edit of an older reading is refused.
    let fields = format!("/v1/admin/metadata/{series}/fields");
    let read = api.request(Method::GET, &fields, None, 200).await;
    let edit = json!({"revision":read["revision"],"fields":{"title":"Harbor Lights"}});
    api.request(Method::PATCH, &fields, Some(&edit), 200).await;
    let refused = api.request(Method::PATCH, &fields, Some(&edit), 409).await;
    assert_eq!(refused["code"], "item_changed", "{refused}");

    let stranger = Api::login(&service, &server, &viewer).await;
    stranger.request(Method::GET, &tree, None, 403).await;
}
