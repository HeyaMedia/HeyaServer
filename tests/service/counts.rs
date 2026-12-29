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
         INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
           SELECT 'detail',md5(k)::uuid,'genre',0,genre FROM (VALUES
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
        "INSERT INTO library_deltas(measure,library_id,kind,genre,items)
         SELECT 'genre',id,'track','Kept',3 FROM libraries WHERE name='Records'",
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
    sqlx::query("INSERT INTO library_deltas(measure,library_id,files,bytes) SELECT 'files',id,10,0 FROM libraries")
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
            "SELECT e.title FROM work u JOIN entities e ON u.queue='unlisted' AND e.id=u.entity_id ORDER BY 1",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        let files: Vec<String> = sqlx::query_scalar(
            "SELECT f.path FROM work u JOIN library_files f ON u.queue='untitled' AND f.id=u.file_id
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

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_letters_of_a_list_come_from_the_kept_counts() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    sqlx::raw_sql(
        "INSERT INTO libraries(name,kind) VALUES ('Records','music');
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
           SELECT md5(k)::uuid,l.id,k,k,k,k,'artist' FROM libraries l
           CROSS JOIN (VALUES ('9lives'),('abba'),('air'),('blur'),('blue')) AS s(k);",
    )
    .execute(&db)
    .await
    .unwrap();
    let listener = service.account("listener", "Records").await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &listener).await;
    let list = |order: &'static str| {
        let api = &api;
        async move {
            let page = api
                .get(&format!(
                    "/v1/browse?view=library&group=music&row_type=artists&sort=title&order={order}"
                ))
                .await;
            (page["total"].clone(), page["letters"].clone())
        }
    };
    let forward =
        json!([{"letter":"#","offset":0},{"letter":"A","offset":1},{"letter":"B","offset":3}]);
    let back =
        json!([{"letter":"B","offset":0},{"letter":"A","offset":2},{"letter":"#","offset":4}]);
    assert_eq!(list("asc").await, (json!(5), forward.clone()));
    assert_eq!(list("desc").await, (json!(5), back.clone()));

    // A count that no title has shows where the answer comes from.
    let extra = "INSERT INTO library_deltas(measure,library_id,kind,first,items)
                 SELECT 'letter',id,'artist','c',2 FROM libraries";
    sqlx::query(extra).execute(&db).await.unwrap();
    assert_eq!(list("asc").await.0, json!(7));
    // An account with an age limit is counted title by title.
    sqlx::query("UPDATE accounts SET max_age=12 WHERE username='listener'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(list("asc").await, (json!(5), forward));
    assert_eq!(list("desc").await, (json!(5), back));
}

/// What a scan and an import pay for the lists and counts of migration 0142:
/// each step with and without them, in a transaction that is taken back.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_kept_lists_cost_a_scan_little() {
    use std::io::Write;
    use std::time::Instant;

    const ROUNDS: usize = 11;
    const BEFORE: &str = "ALTER TABLE library_files DISABLE TRIGGER library_files_untitled_new;
         ALTER TABLE library_files DISABLE TRIGGER library_files_untitled_class;
         ALTER TABLE entity_files DISABLE TRIGGER entity_files_titled;
         ALTER TABLE entities DISABLE TRIGGER entities_unlisted_new;
         ALTER TABLE entities DISABLE TRIGGER entities_letters_added;
         ALTER TABLE entities DISABLE TRIGGER entities_letters_changed;
         ALTER TABLE entity_metadata DISABLE TRIGGER entity_metadata_listed;";
    // Each new file becomes a song, as in an import.
    const STEPS: [(&str, &str); 5] = [
        (
            "512 new files",
            "INSERT INTO library_files(id,library_id,library_path_id,path,size_bytes,modified_at,
                 class,status,content_stamp)
             SELECT md5('new'||n)::uuid,p.library_id,p.id,'new'||n,1,now(),'primary','ok','s'
             FROM library_paths p CROSS JOIN generate_series(1,512) n",
        ),
        (
            "512 probes, one by one",
            "DO $$ BEGIN FOR n IN 1..512 LOOP
                 UPDATE library_files SET probed_at=now(),duration_ms=n,container='flac',status='ok'
                 WHERE id=md5('new'||n)::uuid;
             END LOOP; END $$",
        ),
        (
            "512 titles, one by one",
            "DO $$ BEGIN FOR n IN 1..512 LOOP
                 INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
                 SELECT md5('song'||n)::uuid,id,'song'||n,'song'||n,chr(97+n%26)||n,'song'||n,'track',
                        md5('album')::uuid
                 FROM libraries;
             END LOOP; END $$",
        ),
        (
            "their files, one by one",
            "DO $$ BEGIN FOR n IN 1..512 LOOP
                 INSERT INTO entity_files(entity_id,file_id,library_id)
                 SELECT md5('song'||n)::uuid,md5('new'||n)::uuid,id FROM libraries;
             END LOOP; END $$",
        ),
        (
            "their metadata, one by one",
            "DO $$ BEGIN FOR n IN 1..512 LOOP
                 INSERT INTO entity_metadata(entity_id,match_state)
                 VALUES (md5('song'||n)::uuid,'no_match');
             END LOOP; END $$",
        ),
    ];

    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    sqlx::raw_sql(
        "INSERT INTO libraries(name,kind) VALUES('Records','music');
         INSERT INTO library_paths(library_id,path) SELECT id,'/nowhere' FROM libraries;
         INSERT INTO library_files(id,library_id,library_path_id,path,size_bytes,modified_at,
             class,status,content_stamp)
         SELECT md5('old'||n)::uuid,p.library_id,p.id,'old'||n,1,now(),'primary','ok','s'
         FROM library_paths p CROSS JOIN generate_series(1,20000) n;
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
         SELECT md5(k)::uuid,l.id,k,k,k,k,k,md5(parent)::uuid FROM libraries l
         CROSS JOIN (VALUES ('artist',NULL),('album','artist')) s(k,parent);
         ANALYZE;",
    )
    .execute(&db)
    .await
    .unwrap();

    let mut times = vec![[Vec::new(), Vec::new()]; STEPS.len()];
    for round in 0..=ROUNDS {
        for kept in [round % 2, 1 - round % 2] {
            let mut tx = db.begin().await.unwrap();
            if kept == 0 {
                sqlx::raw_sql(BEFORE).execute(&mut *tx).await.unwrap();
            }
            for (step, (_, sql)) in STEPS.iter().enumerate() {
                let started = Instant::now();
                sqlx::raw_sql(*sql).execute(&mut *tx).await.unwrap();
                // The first round only warms the server.
                if round > 0 {
                    times[step][kept].push(started.elapsed().as_secs_f64() * 1000.0);
                }
            }
            tx.rollback().await.unwrap();
        }
    }
    let median = |times: &mut Vec<f64>| {
        times.sort_by(f64::total_cmp);
        times[times.len() / 2]
    };
    let (mut before, mut after) = (0.0, 0.0);
    for ((name, _), [old, new]) in STEPS.iter().zip(&mut times) {
        let (old, new) = (median(old), median(new));
        // Past the capture of the test runner, so that the log has the figures.
        writeln!(std::io::stderr(), "0142 {name}: {old:.1} -> {new:.1} ms").unwrap();
        before += old;
        after += new;
    }
    // Wide enough for a busy machine. A reader of the whole table fails it.
    assert!(
        after < before * 3.0 + 100.0,
        "{before:.1} ms became {after:.1} ms"
    );
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn mixed_catalog_changes_count_only_their_own_rows() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    Service::new(url).cli(&["migrate"]).await;
    sqlx::raw_sql(
        "INSERT INTO libraries(name,kind) VALUES ('Records','music');
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
         SELECT md5(k)::uuid,l.id,k,k,k,k,k,md5(parent)::uuid FROM libraries l
         CROSS JOIN (VALUES ('artist',NULL),('album','artist'),('track','album')) s(k,parent);
         INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value,name,position,source)
         VALUES ('detail',md5('artist')::uuid,'genre',0,'North',NULL,NULL,NULL),
                ('edit',md5('artist')::uuid,'genre',NULL,'Other;West',NULL,NULL,NULL),
                ('edit',md5('artist')::uuid,'musicbrainz',NULL,'Edited',NULL,NULL,NULL),
                ('name',md5('artist')::uuid,NULL,NULL,NULL,'North',0,'alias');
         INSERT INTO credit_entries(entry_type,library_id,entity_id,album_id,n,role,name,title,folded)
         SELECT t,l.id,md5('track')::uuid,md5('album')::uuid,1,v.role,v.name,v.title,v.folded FROM libraries l
         CROSS JOIN (VALUES ('person','composer','River',NULL,'river'),
                            ('work',NULL,NULL,'Lake','lake')) v(t,role,name,title,folded);",
    )
    .execute(&db)
    .await
    .unwrap();
    let genres = || async {
        sqlx::query_as::<_, (String, i64)>(
            "SELECT genre,sum(items)::bigint FROM library_deltas WHERE measure='genre'
             GROUP BY genre HAVING sum(items)<>0 ORDER BY genre",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    assert_eq!(genres().await, [("North".to_owned(), 1)]);
    sqlx::raw_sql(
        "UPDATE entity_fields SET value=CASE WHEN field_type='detail' THEN 'South' ELSE value END
         WHERE entity_id=md5('artist')::uuid AND field_type IN ('detail','edit','name');
         UPDATE entities SET available=false WHERE kind IN ('album','track');",
    )
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(genres().await, [("South".to_owned(), 1)]);
    let due = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT e.kind FROM work w JOIN entities e ON e.id=w.entity_id
             WHERE w.queue='credits' ORDER BY e.kind",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    assert_eq!(due().await, ["album", "track"]);
    sqlx::raw_sql(
        "INSERT INTO music_contributors(entity_id,source,ordinal,role,label,name)
         VALUES (md5('album')::uuid,'local',0,'composer','Composer','River');
         DELETE FROM work WHERE queue='credits';
         UPDATE music_contributors SET entity_id=md5('track')::uuid WHERE entity_id=md5('album')::uuid;",
    )
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(due().await, ["album", "track"]);
    sqlx::raw_sql(
        "DELETE FROM entity_fields WHERE entity_id=md5('artist')::uuid AND field_type IN ('detail','edit','name');
         DELETE FROM credit_entries WHERE entity_id=md5('track')::uuid AND entry_type IN ('person','work');
         SELECT album_labels_fold();",
    )
    .execute(&db)
    .await
    .unwrap();
    assert!(genres().await.is_empty());
    let names: Vec<(bool, String)> =
        sqlx::query_as("SELECT work,folded FROM work WHERE queue='credit_names' ORDER BY work")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(
        names,
        [(false, "river".to_owned()), (true, "lake".to_owned())]
    );
    let people: Vec<String> = sqlx::query_scalar("SELECT folded FROM work WHERE queue='names'")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(people, ["river"]);
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn artist_credits_follow_the_previous_and_current_identifiers() {
    let postgres = Postgres::start().await;
    let (_, db) = postgres.database("backend").await;
    sqlx::raw_sql(
        "INSERT INTO libraries(name,kind) VALUES ('Records','music');
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
         SELECT md5(k)::uuid,l.id,k,k,k,k,'artist' FROM libraries l
         CROSS JOIN (VALUES ('one'),('two')) s(k);
         INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
         VALUES ('detail',md5('one')::uuid,'musicbrainz',0,uuidv7()::text);
         DELETE FROM work WHERE queue='credits';
         UPDATE entity_fields SET entity_id=md5('two')::uuid
         WHERE field_type='detail' AND key='musicbrainz'",
    )
    .execute(&db)
    .await
    .unwrap();
    let due = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT e.title FROM work w JOIN entities e ON e.id=w.entity_id
             WHERE w.queue='credits' ORDER BY e.title",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    assert_eq!(due().await, ["one", "two"]);
    sqlx::raw_sql(
        "DELETE FROM work WHERE queue='credits';
         UPDATE entity_fields SET field_type='edit' WHERE field_type='detail' AND key='musicbrainz'",
    )
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(due().await, ["two"]);
}
