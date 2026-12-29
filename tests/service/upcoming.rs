use std::{fs, io::Write};

use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};

use super::support::{Api, Postgres, Service};

/// "Running" has its last episode here and another coming, "Behind" lacks its
/// last one, "Finished" has ended and "Private" is in a library that is not shared.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn upcoming_episodes_follow_grants_and_files() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    for name in ["TV", "hidden"] {
        let folder = data.path().join(name);
        fs::create_dir_all(&folder).unwrap();
        service
            .json(&["library", "add", name, "tv", folder.to_str().unwrap()])
            .await;
    }
    let episode = |days: i64, number: i32| {
        let date = (chrono::Utc::now() + chrono::Duration::days(days)).date_naive();
        json!({"date": date, "season": 1, "number": number, "title": "Part"})
    };
    for (n, (show, library, status, previous, next)) in [
        (
            "Running",
            "TV",
            "Returning Series",
            episode(-4, 1),
            episode(5, 2),
        ),
        (
            "Behind",
            "TV",
            "Returning Series",
            episode(-4, 4),
            Value::Null,
        ),
        ("Finished", "TV", "Ended", episode(-4, 9), Value::Null),
        (
            "Private",
            "hidden",
            "Returning Series",
            Value::Null,
            episode(3, 1),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let key = format!("{n:032x}");
        let dir = data.path().join("metadata").join(&key[30..]);
        fs::create_dir_all(&dir).unwrap();
        let file = fs::File::create(dir.join(format!("{key}.json.gz"))).unwrap();
        let mut archive = GzEncoder::new(file, Compression::fast());
        let document = json!({"record": {"detail": {"data": {"broadcast": {
            "network": "One", "previous": previous, "next": next
        }}}}});
        archive.write_all(document.to_string().as_bytes()).unwrap();
        archive.finish().unwrap();
        for (kind, suffix, parent) in [
            ("series", "", None),
            ("season", "/s", Some(show.to_owned())),
            ("episode", "/e", Some(format!("{show}/s"))),
        ] {
            sqlx::query(
                "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
                 SELECT md5($1)::uuid,id,$1,$1,lower($1),$1,$2,md5($3)::uuid FROM libraries WHERE name=$4",
            )
            .bind(format!("{show}{suffix}"))
            .bind(kind)
            .bind(parent)
            .bind(library)
            .execute(&db)
            .await
            .unwrap();
        }
        for statement in [
            "INSERT INTO entity_specs(kind,anime,id,status) SELECT 'series',false,md5($1)::uuid,$2 WHERE $3<>''",
            "INSERT INTO entity_specs(kind,id,season_number) SELECT 'season',md5($1||'/s')::uuid,1 WHERE $2<>$3",
            "INSERT INTO entity_specs(kind,id,episode_number) SELECT 'episode',md5($1||'/e')::uuid,1 WHERE $2<>$3",
            "INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key,document_key)
             SELECT md5($1)::uuid,'ready',gen_random_uuid(),$3 WHERE $2<>''
             ON CONFLICT(entity_id) DO UPDATE SET match_state='ready',
               provider_entity_key=excluded.provider_entity_key,document_key=excluded.document_key",
        ] {
            sqlx::query(statement)
                .bind(show)
                .bind(status)
                .bind(&key)
                .execute(&db)
                .await
                .unwrap();
        }
    }
    listed_only(&db, data.path(), episode(-3, 2), episode(8, 3)).await;
    let viewer = service.account("viewer", "TV").await;
    sqlx::query(
        "INSERT INTO account_items(finished,play_count,continue_hidden,updated_at,shelf_changed_at,position_unknown,of_song,account_id,entity_id,position,position_unit)
         SELECT false,0,false,now(),now(),false,false,id,md5('Running/e')::uuid,5,'ms' FROM accounts WHERE username='viewer'",
    )
    .execute(&db)
    .await
    .unwrap();
    let server = service.start("serve").await;
    // The schedules are read once at the start: with the documents gone, even
    // the first answer has them.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    fs::rename(
        data.path().join("metadata"),
        data.path().join("metadata-away"),
    )
    .unwrap();
    let api = Api::login(&service, &server, &viewer).await;
    for _ in 0..2 {
        let answer = api.get("/v1/upcoming").await;
        let titles = |list: &str| {
            let list = answer[list].as_array().unwrap();
            list.iter()
                .map(|a| a["title"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(titles("coming"), ["Running", "Listed"]);
        assert_eq!(titles("missing"), ["Listed", "Behind"]);
        assert_eq!(answer["coming"][1]["number"], 3);
        assert_eq!(answer["missing"][0]["number"], 2);
        assert_eq!(answer["coming"][0]["started"], true);
        assert_eq!(answer["coming"][0]["number"], 2);
        assert_eq!(answer["missing"][1]["started"], false);
        assert_eq!(answer["missing"][1]["channel"], "One");
    }
    server.stop().await;
}

/// "Listed" has no broadcast, only the episodes of its season list: one that
/// aired and is not here, and one that is still to come.
async fn listed_only(db: &sqlx::PgPool, data: &std::path::Path, aired: Value, coming: Value) {
    let key = format!("{:032x}", 9);
    let dir = data.join("metadata").join(&key[30..]);
    fs::create_dir_all(&dir).unwrap();
    let file = fs::File::create(dir.join(format!("{key}.json.gz"))).unwrap();
    let mut archive = GzEncoder::new(file, Compression::fast());
    let listed = |e: &Value| {
        json!({"number": e["number"], "date": e["date"], "title": "Part",
               "id": "00000000-0000-7000-8000-000000000000"})
    };
    let document = json!({
        "record": {"detail": {"data": {"seasons": 1}}},
        "season_lists": [{"number": 1, "episodes": [listed(&aired), listed(&coming)]}]
    });
    archive.write_all(document.to_string().as_bytes()).unwrap();
    archive.finish().unwrap();
    for statement in [
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
         SELECT md5('Listed')::uuid,id,'Listed','Listed','listed','Listed','series'
         FROM libraries WHERE name='TV' AND $1<>''",
        "INSERT INTO entity_specs(kind,anime,id,status) SELECT 'series',false,md5('Listed')::uuid,'Returning Series' WHERE $1<>''",
        "INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key,document_key)
         SELECT md5('Listed')::uuid,'ready',gen_random_uuid(),$1",
    ] {
        sqlx::query(statement).bind(&key).execute(db).await.unwrap();
    }
}
