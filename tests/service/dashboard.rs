use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use reqwest::{Method, Url};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::reading_fixtures::{make_audio, make_documents, observe};
use super::support::{Api, Postgres, Service};

async fn read(api: &Api<'_>, query: Value, code: u16) -> Value {
    let mut url = Url::parse("http://127.0.0.1/v1/browse").unwrap();
    url.query_pairs_mut().extend_pairs(
        query
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, value)| !value.is_null())
            .map(|(key, value)| {
                (
                    key,
                    value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned),
                )
            }),
    );
    api.request(
        Method::GET,
        &format!("/v1/browse?{}", url.query().unwrap()),
        None,
        code,
    )
    .await
}

fn visible(page: &Value) -> BTreeSet<&str> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect()
}

async fn dashboard(api: &Api<'_>, group: &str, library: Option<&str>) -> Value {
    let page = read(
        api,
        json!({"view":"dashboard","group":group,"library_id":library}),
        200,
    )
    .await;
    let label = &page["dashboard"];
    assert_eq!(label["group"], group);
    assert_eq!(label["library_id"], json!(library));
    let visible = visible(&page);
    for row in label["sections"].as_array().unwrap() {
        let members = page["shelves"][row["shelf"].as_str().unwrap()]
            .as_array()
            .unwrap();
        let total = row["total"].as_u64().unwrap() as usize;
        assert!(!members.is_empty() && members.len() <= total.min(24));
        assert!(
            members
                .iter()
                .all(|member| visible.contains(member.as_str().unwrap()))
        );
        if !row["more"].is_null() {
            let more = read(api, row["more"].clone(), 200).await;
            assert_eq!(more["total"], row["total"]);
            let results = more["shelves"]["results"].as_array().unwrap();
            assert_eq!(&results[..members.len()], members);
        }
    }
    page
}

async fn seed(db: &PgPool) -> BTreeMap<String, String> {
    sqlx::raw_sql(r#"
        INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
        SELECT md5('film'||n)::uuid,l.id,'film'||n,'Film '||n,'film '||n,'Film '||n,'movie'
          FROM generate_series(1,35) n CROSS JOIN libraries l WHERE l.name='Library';
        INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
        SELECT md5(i.key)::uuid,l.id,i.key,i.title,lower(i.title),i.title,i.kind FROM (VALUES
            ('more','Foreign','One more','movie'), ('private','hidden','Private','movie'),
            ('anime','Anime','Animation','series'), ('tv','TV','Drama','series')
        ) AS i(key,library,title,kind) JOIN libraries l ON l.name=i.library;
        INSERT INTO entity_specs(kind,id,anime) VALUES ('series',md5('tv')::uuid,false),('series',md5('anime')::uuid,true);
        INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
        SELECT md5(i.key)::uuid,l.id,i.key,i.title,lower(i.title),i.title,i.kind,md5(i.parent)::uuid FROM (VALUES
            ('s','TV','Season 1','season','tv'), ('e1','TV','Episode 1','episode','s'),
            ('e2','TV','Episode 2','episode','s'), ('sp','Anime','Specials','season','anime'),
            ('special','Anime','Special','episode','sp')
        ) AS i(key,library,title,kind,parent) JOIN libraries l ON l.name=i.library;
        INSERT INTO entity_specs(kind,id,season_number) VALUES ('season',md5('s')::uuid,1),('season',md5('sp')::uuid,0);
        INSERT INTO entity_specs(kind,id,episode_number) VALUES ('episode',md5('e1')::uuid,1),('episode',md5('e2')::uuid,2),('episode',md5('special')::uuid,1);
        UPDATE entities SET rating=85 WHERE entity_key IN ('more','film1','private');
        INSERT INTO entity_fields(field_type,ordinal,entity_id,key,value)
          SELECT 'detail',0,id,'genre','Drama' FROM entities WHERE entity_key IN ('more','film1','private');
        INSERT INTO lists(origin,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,
              id,type,collection_key,name) VALUES ('saved',false,'off',false,now(),'{}',false,md5('set-1')::uuid,'collection','set-1','One set');
        INSERT INTO list_items(origin,id,queue_removed,queue_shuffle_added,queue_dj_added,
              list_id,entity_id,position) VALUES
          ('saved',uuidv7(),false,false,false,md5('set-1')::uuid,md5('more')::uuid,0),
          ('saved',uuidv7(),false,false,false,md5('set-1')::uuid,md5('film1')::uuid,1),
          ('saved',uuidv7(),false,false,false,md5('set-1')::uuid,md5('private')::uuid,2);
        WITH histories AS (
          SELECT a.id AS account_id,i.id AS entity_id,i.entity_key,
                 now()-CASE WHEN i.kind='episode' THEN interval '2 days' ELSE interval '1 minute' END AS played
          FROM entities i CROSS JOIN accounts a WHERE a.username='first'
          AND (i.library_id=(SELECT id FROM libraries WHERE name='Library') OR i.entity_key='e1')
        ) INSERT INTO account_items(play_count,continue_hidden,position_unknown,of_song,
              account_id,entity_id,position,position_unit,finished,updated_at,last_played_at,shelf_changed_at)
          SELECT 0,false,false,false,account_id,entity_id,40000,'ms',entity_key='e1',played,played,played FROM histories;
    "#).execute(db).await.unwrap();
    sqlx::query_as::<_, (String, String)>("SELECT entity_key,id::text FROM entities")
        .fetch_all(db)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn dashboards_respect_grants_and_history() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    make_audio(&root.path().join("spoken")).await;
    make_documents(&root.path().join("books"));
    let kinds = [
        ("Library", "movies"),
        ("Foreign", "movies"),
        ("hidden", "movies"),
        ("Anime", "anime"),
        ("TV", "tv"),
        ("spoken", "audiobooks"),
        ("books", "books"),
    ];
    let mut ids = BTreeMap::new();
    for (name, kind) in kinds {
        let folder = root.path().join(name);
        fs::create_dir_all(&folder).unwrap();
        let id = service
            .json(&["library", "add", name, kind, folder.to_str().unwrap()])
            .await;
        ids.insert(name, id.as_str().unwrap().to_owned());
        if matches!(name, "books" | "spoken") {
            service.cli(&["library", "scan", name]).await;
        }
    }
    let owner = service.account("first", "Library").await;
    let guest = service.account("second", "Foreign").await;
    for (name, _) in kinds {
        if !matches!(name, "hidden" | "Library") {
            service.cli(&["user", "grant", "first", name]).await;
        }
    }
    let keys = seed(&db).await;
    let server = service.start("serve").await;
    read(
        &Api::public(&service, &server),
        json!({"view":"dashboard","group":"movies"}),
        401,
    )
    .await;
    let api = Api::login(&service, &server, &owner).await;
    let other = Api::login(&service, &server, &guest).await;
    read(&api, json!({"view":"dashboard","group":"music"}), 400).await;
    for lib in ["hidden", "Anime"] {
        read(
            &api,
            json!({"view":"dashboard","group":"movies","library_id":ids[lib]}),
            404,
        )
        .await;
    }
    assert_eq!(
        dashboard(&other, "tv", None).await["dashboard"]["empty"],
        "no_grants"
    );
    assert_eq!(
        dashboard(&other, "movies", None).await["dashboard"]["summary"]["in_progress"],
        0
    );
    let home = api.get("/v1/browse?view=home").await;
    let continuing = home["shelves"]["continuing"].as_array().unwrap();
    assert_eq!(continuing.len(), 24);
    assert!(!continuing.contains(&json!(keys["e2"])));
    let films = dashboard(&api, "movies", None).await;
    let summary = &films["dashboard"]["summary"];
    assert_eq!(summary["titles"], 36);
    assert_eq!(summary["in_progress"], 35);
    assert_eq!(films["shelves"]["suggested"], json!([keys["more"]]));
    assert_eq!(films["shelves"]["recent"].as_array().unwrap().len(), 16);
    assert_eq!(
        films["shelves"][&ids["Library"]].as_array().unwrap().len(),
        12
    );
    assert_eq!(films["shelves"][&ids["Foreign"]], json!([keys["more"]]));
    assert!(!visible(&films).contains(keys["private"].as_str()));
    assert_eq!(
        read(&api, films["dashboard"]["roulette"].clone(), 200).await["shelves"]["results"],
        json!([keys["more"]])
    );
    // A reel's worth draws every unstarted title; filters narrow the draw.
    let mut spin = films["dashboard"]["roulette"].clone();
    spin["limit"] = json!(30);
    assert_eq!(
        read(&api, spin.clone(), 200).await["shelves"]["results"],
        json!([keys["more"]])
    );
    spin["decade"] = json!(1000);
    assert_eq!(
        read(&api, spin.clone(), 200).await["shelves"]["results"],
        json!([])
    );
    // What nobody has started tells what others have, so it needs the right.
    let drawn_from = spin["filter"].clone();
    spin["filter"] = json!("unwatched_everyone");
    read(&api, spin.clone(), 403).await;
    spin["filter"] = drawn_from;
    spin["limit"] = json!(31);
    read(&api, spin, 400).await;
    assert!(
        dashboard(&api, "movies", Some(&ids["Library"])).await["dashboard"]["roulette"].is_null()
    );
    let [collection] = films["dashboard"]["collections"]
        .as_array()
        .unwrap()
        .as_slice()
    else {
        panic!("expected one collection")
    };
    assert_eq!(collection["count"], 2);
    assert_eq!(collection["name"], "One set");
    assert!(
        films["shelves"]["collections"]
            .as_array()
            .unwrap()
            .contains(&collection["cover_item_id"])
    );
    libraries_count_a_copy_once(&api, &db, &ids["Library"]).await;
    collections_in_order(&api, &db, collection["id"].as_str().unwrap()).await;
    let more = read(&api, collection["more"].clone(), 200).await;
    let members = more["shelves"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        members,
        BTreeSet::from([keys["film1"].as_str(), keys["more"].as_str()])
    );
    api.request(
        Method::PATCH,
        "/v1/profile/saved",
        Some(&json!({"revision":"0","set":{(keys["more"].as_str()):true}})),
        200,
    )
    .await;
    let saved = dashboard(&api, "movies", None).await;
    assert_ne!(saved["revision"]["content"], films["revision"]["content"]);
    assert_eq!(saved["shelves"]["saved"], json!([keys["more"]]));

    let tv = dashboard(&api, "tv", None).await;
    assert_eq!(tv["dashboard"]["summary"]["titles"], 2);
    assert_eq!(tv["dashboard"]["summary"]["episodes"], 3);
    assert_eq!(tv["shelves"]["watching"], json!([keys["e2"]]));
    let titles = visible(&tv);
    assert!(
        ["tv", "s", "e2"]
            .iter()
            .all(|key| titles.contains(keys[*key].as_str()))
    );
    let roulette = tv["dashboard"]["roulette"].clone();
    assert_eq!(
        read(&api, roulette.clone(), 200).await["shelves"]["results"],
        json!([keys["anime"]])
    );
    sqlx::query(
        "INSERT INTO account_items(play_count,continue_hidden,updated_at,shelf_changed_at,position_unknown,of_song,
            account_id,entity_id,position,position_unit,finished,last_played_at)
        SELECT 0,false,now(),now(),false,false,id,md5('special')::uuid,1,'ms',false,now() FROM accounts WHERE username='first'",
    )
    .execute(&db)
    .await
    .unwrap();
    assert!(dashboard(&api, "tv", None).await["dashboard"]["roulette"].is_null());
    assert_eq!(
        read(&api, roulette, 200).await["shelves"]["results"],
        json!([])
    );

    let books = dashboard(&api, "books", None).await;
    assert_eq!(books["dashboard"]["summary"]["titles"], 3);
    assert_eq!(books["dashboard"]["summary"]["audiobooks"], 2);
    let book = &books["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["title"] == "Printed")
        .unwrap()["id"];
    let audio = &books["shelves"]["audiobooks"][0];
    observe(&api, book.as_str().unwrap(), 1, "page", json!({})).await;
    observe(&api, audio.as_str().unwrap(), 300, "ms", json!({})).await;
    let ongoing = dashboard(&api, "books", None).await;
    assert_eq!(ongoing["shelves"]["reading"], json!([book]));
    assert_eq!(ongoing["shelves"]["listening"], json!([audio]));
    assert_eq!(ongoing["dashboard"]["summary"]["in_progress"], 2);
    service.cli(&["user", "revoke", "first", "Foreign"]).await;
    let after = dashboard(&api, "movies", None).await;
    assert!(!visible(&after).contains(keys["more"].as_str()));
    assert_eq!(after["dashboard"]["summary"]["saved"], 0);
    assert_eq!(after["dashboard"]["collections"][0]["count"], 1);
    read(
        &api,
        json!({"view":"dashboard","group":"movies","library_id":ids["Foreign"]}),
        404,
    )
    .await;
    server.stop().await;
}

async fn seed_music_shelves(db: &PgPool) -> BTreeMap<String, String> {
    sqlx::raw_sql(r#"
        INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
        SELECT md5(l.name)::uuid,l.id,l.name,l.name,l.name,l.name,'artist'
        FROM libraries l WHERE l.name IN ('Records','Private records');
        INSERT INTO entity_specs(kind,id) SELECT 'artist',id FROM entities WHERE kind='artist';
        INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id,release_date,year,available)
        SELECT md5(x.key)::uuid,l.id,x.key,x.key,x.key,x.key,'album',md5(l.name)::uuid,x.date,x.year,x.available
        FROM (VALUES
            ('new-release','Records',DATE '2026-03-26',2026,true),
            ('old-release','Records',DATE '2025-11-20',2025,true),
            ('year-only','Records',NULL,2030,true),
            ('undated','Records',NULL,NULL,true),
            ('unavailable-release','Records',DATE '2040-01-01',2040,false),
            ('private-release','Private records',DATE '2041-01-01',2041,true)
        ) AS x(key,library,date,year,available) JOIN libraries l ON l.name=x.library;
        INSERT INTO entity_specs(kind,id,primary_artist_id) SELECT 'album',id,parent_id FROM entities WHERE kind='album';
        INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id,available)
        SELECT md5(x.key)::uuid,a.library_id,x.key,x.key,x.key,x.key,'track',a.id,x.available
        FROM (VALUES
            ('new-track-1','new-release',true), ('new-track-2','new-release',true),
            ('old-track','old-release',true), ('unavailable-track','new-release',false),
            ('unavailable-album-track','unavailable-release',true),
            ('private-track','private-release',true), ('year-track','year-only',true)
        ) AS x(key,album,available) JOIN entities a ON a.entity_key=x.album;
        INSERT INTO entity_specs(kind,disc_number,id) SELECT 'track',1,id FROM entities WHERE kind='track';
        INSERT INTO account_items(play_count,updated_at,shelf_changed_at,position_unknown,of_song,
            account_id,entity_id,position,position_unit,finished,continue_hidden,last_played_at)
        SELECT 0,now(),now(),false,false,a.id,t.id,3000,'ms',true,true,now()-make_interval(days=>x.days) FROM (VALUES
            ('listener','new-track-1',4), ('listener','new-track-2',3), ('listener','old-track',2),
            ('listener','unavailable-track',1), ('listener','unavailable-album-track',1),
            ('listener','private-track',1), ('other-listener','year-track',1)
        ) AS x(username,track,days) JOIN accounts a ON a.username=x.username
        JOIN entities t ON t.entity_key=x.track;
    "#).execute(db).await.unwrap();
    sqlx::query_as::<_, (String, String)>("SELECT entity_key,id::text FROM entities")
        .fetch_all(db)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn music_album_shelves_keep_order_and_scope_across_pages() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    sqlx::query(
        "INSERT INTO libraries(name,kind) VALUES ('Records','music'),('Private records','music')",
    )
    .execute(&db)
    .await
    .unwrap();
    let listener = service.account("listener", "Records").await;
    let other = service.account("other-listener", "Records").await;
    let ids = seed_music_shelves(&db).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &listener).await;
    let other_api = Api::login(&service, &server, &other).await;
    let page = read(&api, json!({"view":"music"}), 200).await;
    let cards = visible(&page);
    assert!(!cards.contains(ids["private-release"].as_str()));
    assert!(!cards.contains(ids["unavailable-release"].as_str()));
    assert_eq!(
        read(&other_api, json!({"view":"music"}), 200).await["shelves"]["recently_played"],
        json!([ids["year-only"]]),
    );
    let sections = page["music"]["sections"].as_array().unwrap();
    for (shelf, expected) in [
        (
            "latest_releases",
            json!([
                ids["new-release"],
                ids["old-release"],
                ids["year-only"],
                ids["undated"]
            ]),
        ),
        (
            "recently_played",
            json!([ids["old-release"], ids["new-release"]]),
        ),
        // Albums added together end on the ID, highest first.
        ("releases", {
            let mut added =
                ["new-release", "old-release", "year-only", "undated"].map(|key| ids[key].clone());
            added.sort_by(|a, b| b.cmp(a));
            json!(added)
        }),
    ] {
        let expected = expected.as_array().unwrap();
        assert_eq!(page["shelves"][shelf].as_array().unwrap(), expected);
        assert!(
            expected
                .iter()
                .all(|id| cards.contains(id.as_str().unwrap()))
        );
        let section = sections.iter().find(|row| row["shelf"] == shelf).unwrap();
        let more = read(&api, section["more"].clone(), 200).await;
        assert_eq!(more["shelves"]["results"].as_array().unwrap(), expected);
        assert_eq!(section["total"], expected.len());

        let mut query = json!({"view":"music","section":shelf,"limit":1});
        let first = read(&api, query.clone(), 200).await;
        assert_eq!(first["shelves"]["results"], json!([expected[0]]));
        assert_eq!(first["next_offset"], 1);
        assert_eq!(first["revision"], page["revision"]);
        query["offset"] = first["next_offset"].clone();
        let next = read(&api, query, 200).await;
        assert_eq!(next["shelves"]["results"], json!([expected[1]]));
        assert_eq!(next["total"], section["total"]);
    }
    let artists = read(&api, json!({"view":"music","section":"artists"}), 200).await;
    assert_eq!(artists["shelves"]["results"], page["shelves"]["artists"]);
    assert_eq!(artists["revision"], page["revision"]);
    read(
        &api,
        json!({"view":"music","section":"sidebar_artists"}),
        400,
    )
    .await;
    server.stop().await;
}

/// The page of all collections by size, title, newest title and first year. A
/// title of a library without a grant changes nothing. The collections
/// that the test adds are gone afterwards.
async fn collections_in_order(api: &Api<'_>, db: &PgPool, one: &str) {
    sqlx::raw_sql(
        "UPDATE entities SET year=1990,added_at=now()-interval '3 days' WHERE entity_key='more';
         UPDATE entities SET year=1995,added_at=now()-interval '3 days' WHERE entity_key='film1';
         UPDATE entities SET year=1980,added_at=now()-interval '9 days' WHERE entity_key='film2';
         UPDATE entities SET year=2020,added_at=now()-interval '1 day' WHERE entity_key='film3';
         UPDATE entities SET year=1900,added_at=now() WHERE entity_key='private';
         INSERT INTO lists(origin,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,
              id,type,collection_key,name) VALUES
            ('saved',false,'off',false,now(),'{}',false,md5('set-2')::uuid,'collection','set-2','another set'),
            ('saved',false,'off',false,now(),'{}',false,md5('set-3')::uuid,'collection','set-3','Third set');
         INSERT INTO list_items(origin,id,queue_removed,queue_shuffle_added,queue_dj_added,
              list_id,entity_id,position) VALUES
            ('saved',uuidv7(),false,false,false,md5('set-2')::uuid,md5('film2')::uuid,0),
            ('saved',uuidv7(),false,false,false,md5('set-2')::uuid,md5('private')::uuid,1),
            ('saved',uuidv7(),false,false,false,md5('set-3')::uuid,md5('film3')::uuid,0);
         INSERT INTO lists(origin,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,
                id,type,collection_key,name)
            VALUES ('saved',false,'off',false,now(),'{}',false,md5('set-4')::uuid,'collection','set-4','Watched in order');
         INSERT INTO list_items(origin,id,queue_removed,queue_shuffle_added,queue_dj_added,
                list_id,entity_id,position)
            VALUES ('saved',uuidv7(),false,false,false,md5('set-4')::uuid,md5('film6')::uuid,0);
         INSERT INTO collection_orders(category,id,list_id,position,name)
            VALUES ('viewing',md5('order-4')::uuid,md5('set-4')::uuid,0,'In order');
         INSERT INTO collection_slots(category,view_order_id,position,record,kind,title)
            SELECT 'viewing',md5('order-4')::uuid,n,md5('entry'||n)::uuid,'movie','Entry '||n FROM generate_series(0,3) n;
         UPDATE entities SET year=2000,added_at=now()-interval '5 days' WHERE entity_key='film6';",
    )
    .execute(db)
    .await
    .unwrap();
    let page = json!({"view":"dashboard","group":"movies","section":"collections"});
    for (sort, order, wanted) in [
        (None, None, ["set-4", one, "set-2", "set-3"]),
        (Some("count"), Some("asc"), ["set-2", "set-3", one, "set-4"]),
        (Some("title"), None, ["set-2", one, "set-3", "set-4"]),
        (
            Some("title"),
            Some("desc"),
            ["set-4", "set-3", one, "set-2"],
        ),
        (Some("added"), None, ["set-3", one, "set-4", "set-2"]),
        (Some("year"), None, ["set-2", one, "set-4", "set-3"]),
        (Some("year"), Some("desc"), ["set-3", "set-4", one, "set-2"]),
    ] {
        let mut query = page.clone();
        if let Some(sort) = sort {
            query["sort"] = json!(sort);
        }
        if let Some(order) = order {
            query["order"] = json!(order);
        }
        let answer = read(api, query, 200).await;
        let shown: Vec<&str> = answer["collections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect();
        assert_eq!(shown, wanted, "{sort:?} {order:?}");
    }
    let mut unknown = page;
    unknown["sort"] = json!("colour");
    read(api, unknown, 400).await;
    sqlx::raw_sql(
        "DELETE FROM lists WHERE origin='saved' AND collection_key IN ('set-2','set-3','set-4');
         UPDATE entities SET year=NULL,added_at=now()
         WHERE entity_key IN ('more','film1','film2','film3','film6','private');",
    )
    .execute(db)
    .await
    .unwrap();
}

/// Two copies of one film are one title, in the dashboard, on Home and in the
/// list of libraries. The copies are gone afterwards.
async fn libraries_count_a_copy_once(api: &Api<'_>, db: &PgPool, library: &str) {
    let counts = async || {
        let of = |rows: &Value| {
            let mut rows = rows.as_array().unwrap().iter();
            rows.find(|row| row["id"] == library).unwrap()["roots"].clone()
        };
        let group = dashboard(api, "movies", None).await;
        let home = read(api, json!({"view":"home"}), 200).await;
        let list = api.get("/v1/libraries").await;
        [of(&group["libraries"]), of(&home["libraries"]), of(&list)]
    };
    assert_eq!(counts().await, [35, 35, 35]);
    sqlx::query(
        "INSERT INTO entity_copies(entity_id,group_id,kind,library_id,available,lossless,documented)
         SELECT id,md5('film4')::uuid,kind,library_id,true,false,false FROM entities
         WHERE entity_key IN ('film4','film5')",
    )
    .execute(db)
    .await
    .unwrap();
    assert_eq!(counts().await, [34, 34, 34]);
    sqlx::query("DELETE FROM entity_copies")
        .execute(db)
        .await
        .unwrap();
}
