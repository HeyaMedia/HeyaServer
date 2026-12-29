use serde_json::Value;

use super::support::{Api, Postgres, Service};

/// A page of one kind is picked from each library's title index and merged.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_page_of_a_kind_runs_across_libraries_and_keeps_the_age_limit() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    for name in ["first", "second"] {
        let path = root.path().join(name);
        std::fs::create_dir(&path).unwrap();
        let path = path.to_str().unwrap();
        service.cli(&["library", "add", name, "movies", path]).await;
    }
    let grown = service.account("grown", "first").await;
    service.cli(&["user", "grant", "grown", "second"]).await;
    let child = service.account("child", "first").await;
    service.cli(&["user", "grant", "child", "second"]).await;
    sqlx::query("UPDATE accounts SET max_age=12,show_unrated=false WHERE username='child'")
        .execute(&db)
        .await
        .unwrap();
    // Twelve films, by title in turn in each library. Film 2 and 5 are for
    // adults, film 6 is unrated.
    for n in 0..12 {
        let title = format!("Film {n:02}");
        let age: Option<i16> = match n {
            2 | 5 => Some(18),
            6 => None,
            _ => Some(7),
        };
        let id: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO entities(library_id,entity_key,title,sort_title,display_title,kind)
             SELECT id,$1,$1,lower($1),$1,'movie' FROM libraries WHERE name=$2 RETURNING id",
        )
        .bind(&title)
        .bind(if n % 2 == 0 { "first" } else { "second" })
        .fetch_one(&db)
        .await
        .unwrap();
        sqlx::query("UPDATE entities SET min_age=$2 WHERE id=$1")
            .bind(id)
            .bind(age)
            .execute(&db)
            .await
            .unwrap();
    }
    let running = service.start("serve").await;
    let titles = async |account: &Value, query: &str| -> Vec<String> {
        let api = Api::login(&service, &running, account).await;
        let page = api.get(&format!("/v1/items?kind=movie{query}")).await;
        let rows = page.as_array().unwrap().iter();
        rows.map(|item| item["title"].as_str().unwrap().to_owned())
            .collect()
    };
    let films = |numbers: &[u32]| -> Vec<String> {
        numbers.iter().map(|n| format!("Film {n:02}")).collect()
    };
    assert_eq!(titles(&grown, "&limit=4").await, films(&[0, 1, 2, 3]));
    assert_eq!(
        titles(&grown, "&limit=4&offset=4").await,
        films(&[4, 5, 6, 7])
    );
    assert_eq!(titles(&grown, "&limit=4&offset=10").await, films(&[10, 11]));
    assert_eq!(titles(&child, "&limit=4").await, films(&[0, 1, 3, 4]));
    assert_eq!(
        titles(&child, "&limit=4&offset=4").await,
        films(&[7, 8, 9, 10])
    );
    // The same page as the general list, which a flat list without a kind takes.
    let api = Api::login(&service, &running, &child).await;
    let all = api.get("/v1/items?flat=true&limit=4&offset=4").await;
    let all: Vec<&str> = all
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["title"].as_str().unwrap())
        .collect();
    assert_eq!(all, films(&[7, 8, 9, 10]));
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn music_cards_rank_the_first_audio_stream_of_available_files() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    sqlx::raw_sql(
        "INSERT INTO libraries(name,kind) VALUES ('Records','music');
         INSERT INTO library_paths(library_id,path) SELECT id,'/nowhere' FROM libraries;
         INSERT INTO entities(id,library_id,entity_key,kind,parent_id,title,sort_title,display_title)
         SELECT md5(k)::uuid,l.id,k,k,md5(parent)::uuid,k,k,k FROM libraries l
         CROSS JOIN (VALUES ('artist',NULL),('album','artist'),('track','album')) s(k,parent);
         INSERT INTO library_files(id,library_id,library_path_id,path,size_bytes,modified_at,
                                   class,status,content_stamp,probed_at)
         SELECT md5(k)::uuid,p.library_id,p.id,k,100,now(),'primary',status,'stamp',now()
         FROM library_paths p CROSS JOIN (VALUES ('first','ok'),('second','ok'),('third','error')) s(k,status);
         INSERT INTO entity_files(entity_id,file_id,library_id)
         SELECT md5('track')::uuid,id,library_id FROM library_files;
         INSERT INTO file_streams(file_id,stream_index,kind,codec,bitrate_bps) VALUES
           (md5('first')::uuid,0,'audio','mp3',320000),
           (md5('first')::uuid,1,'audio','flac',NULL),
           (md5('second')::uuid,0,'video','mjpeg',NULL),
           (md5('second')::uuid,1,'audio','flac',NULL),
           (md5('third')::uuid,0,'audio','flac',NULL);
         INSERT INTO file_stream_facts(file_id,ordinal,bits_per_raw_sample,bits_per_sample,sample_rate) VALUES
           (md5('first')::uuid,1,'32',NULL,'192000'),
           (md5('second')::uuid,1,'24','16','96000'),
           (md5('third')::uuid,0,'32',NULL,'384000');",
    )
    .execute(&db)
    .await
    .unwrap();
    let user = service.account("listener", "Records").await;
    let running = service.start("serve").await;
    let api = Api::login(&service, &running, &user).await;
    for kind in ["track", "album"] {
        let rows = api.get(&format!("/v1/items?kind={kind}")).await;
        assert_eq!(rows[0]["quality"], "FLAC 24/96");
    }
    sqlx::query("UPDATE library_files SET status='missing' WHERE id=md5('second')::uuid")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        api.get("/v1/items?kind=album").await[0]["quality"],
        "MP3 320"
    );
}
