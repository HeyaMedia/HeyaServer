use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

/// What an app's `getGenres` lists, as name, songs and albums.
async fn genres(service: &Service, url: &str) -> Vec<(String, i64, i64)> {
    let answer: Value = service
        .get(url, 200)
        .await
        .json()
        .await
        .expect("JSON answer");
    let answer = &answer["subsonic-response"];
    assert_eq!(answer["status"], "ok", "{answer}");
    answer["genres"]["genre"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|genre| {
            (
                genre["value"].as_str().expect("name").to_owned(),
                genre["songCount"].as_i64().expect("songs"),
                genre["albumCount"].as_i64().expect("albums"),
            )
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn app_genres_come_from_the_kept_counts_of_the_accounts_libraries() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    sqlx::raw_sql(
        "INSERT INTO libraries(name,kind) VALUES ('Records','music'),('Private','music');
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
           SELECT md5(k)::uuid,l.id,k,k,k,k,s.kind,md5(above)::uuid FROM (VALUES
               ('artist','artist','Records',NULL),('album','album','Records','artist'),
               ('one','track','Records','album'),('two','track','Records','album'),
               ('band','artist','Private',NULL),('secret','album','Private','band'),
               ('hidden','track','Private','secret')) AS s(k,kind,library,above)
           JOIN libraries l ON l.name=s.library;
         INSERT INTO entities_details(entity_id,key,ordinal,value)
           SELECT md5(k)::uuid,'genre',0,genre FROM (VALUES
               ('album','Jazz'),('one','Jazz'),('two','Ambient'),('hidden','Secret')) AS s(k,genre);
         INSERT INTO config(key,value) VALUES ('subsonic_api','true');",
    )
    .execute(&db)
    .await
    .unwrap();
    let listener = service.account("listener", "Records").await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &listener).await;
    let made = api
        .request(
            Method::POST,
            "/v1/account/app-passwords",
            Some(&json!({"name":"phone"})),
            201,
        )
        .await;
    let url = server.url(&format!(
        "/rest/getGenres?v=1.16.1&c=test&f=json&apiKey={}",
        made["password"].as_str().expect("password")
    ));
    let row = |name: &str, songs, albums| (name.to_owned(), songs, albums);
    assert_eq!(
        genres(&service, &url).await,
        [row("Ambient", 1, 0), row("Jazz", 1, 1)]
    );

    // A song that goes is no longer counted, and a genre without any is gone.
    sqlx::query("UPDATE entities SET available=false WHERE id=md5('two')::uuid")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(genres(&service, &url).await, [row("Jazz", 1, 1)]);

    // An account with an age limit is counted item by item.
    sqlx::query("UPDATE entities SET min_age=18 WHERE id=md5('one')::uuid")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE accounts SET max_age=12 WHERE username='listener'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(genres(&service, &url).await, [row("Jazz", 0, 1)]);
    sqlx::query("UPDATE accounts SET max_age=NULL WHERE username='listener'")
        .execute(&db)
        .await
        .unwrap();

    // The list is read from the counts that the database keeps.
    sqlx::query(
        "INSERT INTO genre_counts(library_id,kind,genre,items)
         SELECT id,'track','Kept',3 FROM libraries WHERE name='Records'",
    )
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(
        genres(&service, &url).await,
        [row("Jazz", 1, 1), row("Kept", 3, 0)]
    );
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_library_numbers_of_the_dashboard_are_kept_up_with_the_files() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let numbers = || async { api.get("/v1/admin/overview").await["stats"]["library"].clone() };
    let expected = |files, identified, review, media, sidecars| {
        json!({"libraries":1,"files":files,"identified":identified,"needs_review":review,
               "invalid_media":media,"invalid_sidecars":sidecars})
    };
    // Nothing is in it yet.
    let folder: Uuid = sqlx::query_scalar(
        "WITH l AS (INSERT INTO libraries(name,kind) VALUES('films','movies') RETURNING id)
         INSERT INTO library_paths(library_id,path) SELECT id,'/nowhere' FROM l RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(numbers().await, expected(0, 0, 0, 0, 0));

    sqlx::query(
        "INSERT INTO library_files(id,library_id,library_path_id,path,size_bytes,modified_at,
             class,status,content_stamp,inspection_pending)
         SELECT md5(f.path)::uuid,p.library_id,p.id,f.path,1,now(),f.class,f.status,'s',f.pending
         FROM library_paths p CROSS JOIN (VALUES
             ('linked','primary','ok',false),('new','primary','ok',true),
             ('unknown','primary','encrypted',false),('gone','primary','missing',false),
             ('extra','extra','error',false),('sidecar','sidecar','error',false),
             ('poster','artwork','ok',false)) AS f(path,class,status,pending)
         WHERE p.id=$1",
    )
    .bind(folder)
    .execute(&db)
    .await
    .unwrap();
    // Two titles in one file count it once.
    sqlx::raw_sql(
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
           SELECT md5(k)::uuid,id,k,k,k,k,'movie' FROM libraries CROSS JOIN (VALUES ('a'),('b')) AS s(k);
         INSERT INTO entity_files(entity_id,file_id,library_id)
           SELECT md5(k)::uuid,md5('linked')::uuid,id FROM libraries CROSS JOIN (VALUES ('a'),('b')) AS s(k);",
    )
    .execute(&db)
    .await
    .unwrap();
    // Six files are there, one of the three primary files has a title, and of
    // the other two one still waits to be looked at.
    assert_eq!(numbers().await, expected(6, 1, 1, 2, 1));

    sqlx::query("UPDATE library_files SET status='missing' WHERE path='extra'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(numbers().await, expected(5, 1, 1, 1, 1));

    // The number of files is the one that the database keeps.
    sqlx::query("INSERT INTO library_sizes(library_id,files,bytes) SELECT id,10,0 FROM libraries")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(numbers().await, expected(15, 1, 1, 1, 1));
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn titles_without_a_row_and_files_without_a_title_are_listed() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let run = |sql: &'static str| {
        let db = db.clone();
        async move { sqlx::raw_sql(sql).execute(&db).await.unwrap() }
    };
    let listed = || async {
        let titles: Vec<String> = sqlx::query_scalar(
            "SELECT e.title FROM entities_unlisted u JOIN entities e ON e.id=u.entity_id ORDER BY 1",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        let files: Vec<String> = sqlx::query_scalar(
            "SELECT f.path FROM library_files_untitled u JOIN library_files f ON f.id=u.file_id
             ORDER BY 1",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        (titles.join(" "), files.join(" "))
    };
    let lists = |titles: &str, files: &str| (titles.to_owned(), files.to_owned());
    run("INSERT INTO libraries(name,kind) VALUES('films','movies');
         INSERT INTO library_paths(library_id,path) SELECT id,'/nowhere' FROM libraries;
         INSERT INTO library_files(id,library_id,library_path_id,path,size_bytes,modified_at,
             class,status,content_stamp)
           SELECT md5(f.path)::uuid,p.library_id,p.id,f.path,1,now(),f.class,'ok','s'
           FROM library_paths p CROSS JOIN (VALUES
               ('one','primary'),('two','primary'),('extra','extra')) AS f(path,class);
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
           SELECT md5(k)::uuid,id,k,k,k,k,'movie' FROM libraries
           CROSS JOIN (VALUES ('a'),('b'),('c')) AS s(k);")
    .await;
    assert_eq!(listed().await, lists("a b c", "one two"));

    // A title that gets a row and a file that gets a title are no longer named.
    run("INSERT INTO entity_metadata(entity_id,match_state)
           VALUES (md5('a')::uuid,'no_match'),(md5('b')::uuid,'no_match');
         INSERT INTO entity_files(entity_id,file_id,library_id)
           SELECT md5('a')::uuid,md5('one')::uuid,id FROM libraries;")
    .await;
    assert_eq!(listed().await, lists("c", "two"));

    // Without them they are named again.
    run("DELETE FROM entity_metadata WHERE entity_id=md5('b')::uuid;
         DELETE FROM entity_files;
         UPDATE library_files SET class='primary' WHERE path='extra';")
    .await;
    assert_eq!(listed().await, lists("b c", "extra one two"));

    // What is gone is in no list.
    run("DELETE FROM entities WHERE title IN ('a','b');
         DELETE FROM library_files WHERE path='one';")
    .await;
    assert_eq!(listed().await, lists("c", "extra two"));
}
