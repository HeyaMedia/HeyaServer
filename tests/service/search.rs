use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use reqwest::{Method, Url};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

async fn seed(service: &Service, db: &PgPool, folder: &Path) -> (Value, BTreeMap<String, Uuid>) {
    for (name, kind) in [
        ("movies", "movies"),
        ("tv", "tv"),
        ("anime", "anime"),
        ("music", "music"),
        ("books", "books"),
        ("audiobooks", "audiobooks"),
        ("private", "movies"),
    ] {
        let path = folder.join(name);
        std::fs::create_dir(&path).unwrap();
        service
            .cli(&["library", "add", name, kind, path.to_str().unwrap()])
            .await;
    }
    let viewer = service.account("viewer", "movies").await;
    for name in ["tv", "anime", "music", "books", "audiobooks"] {
        service.cli(&["user", "grant", "viewer", name]).await;
    }
    sqlx::raw_sql(r#"
        WITH seeds AS (
          SELECT l.id AS library_id,l.name||n AS entity_key,
                 CASE WHEN l.name='music' THEN 'Dr. Peacock' ELSE 'Avalanche '||l.name||' '||n END AS title,
                 t.kind,CASE WHEN l.name='movies' THEN 2025 ELSE 1980 END AS year
          FROM (VALUES ('movies','movie',75),('private','movie',1),('tv','series',1),
                       ('anime','series',1),('music','artist',1),('books','book',1),
                       ('audiobooks','audiobook',1)) t(name,kind,total)
          JOIN libraries l USING(name) CROSS JOIN LATERAL generate_series(1,t.total) n
        ) INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind,year)
          SELECT md5(entity_key)::uuid,library_id,entity_key,title,lower(title),title,lower(title),kind,year FROM seeds;
        INSERT INTO entity_specs(kind,id,anime) VALUES ('series',md5('tv1')::uuid,false),('series',md5('anime1')::uuid,true);
        INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind,parent_id)
          SELECT md5('season')::uuid,library_id,'season','Season 1','season 1','Season 1','season 1','season',id
            FROM entities WHERE entity_key='tv1';
        INSERT INTO entity_specs(kind,id,season_number) VALUES ('season',md5('season')::uuid,1);
        INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind,parent_id)
          SELECT md5('episode'||n)::uuid,library_id,'episode'||n,'Avalanche Episode '||n,'avalanche episode '||n,
                 'Avalanche Episode '||n,'avalanche episode '||n,'episode',id
            FROM entities CROSS JOIN generate_series(1,63) n WHERE entity_key='season';
        INSERT INTO entity_specs(kind,id,episode_number) SELECT 'episode',md5('episode'||n)::uuid,n FROM generate_series(1,63) n;
        INSERT INTO entity_specs(kind,id) VALUES ('artist',md5('music1')::uuid);
        INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind,parent_id)
          SELECT md5('album'||n)::uuid,library_id,'album'||n,'Avalanche Été '||n,'avalanche ete '||n,
                 'Avalanche Été '||n,'avalanche ete '||n,'album',id
            FROM entities CROSS JOIN generate_series(1,13) n WHERE entity_key='music1';
        INSERT INTO entity_specs(kind,id,primary_artist_id) SELECT 'album',md5('album'||n)::uuid,md5('music1')::uuid FROM generate_series(1,13) n;
        INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind,parent_id)
          SELECT md5('song'||n)::uuid,library_id,'song'||n,'Avalanche Song '||n,'avalanche song '||n,
                 'Avalanche Song '||n,'avalanche song '||n,'track',id
            FROM entities CROSS JOIN generate_series(1,61) n WHERE entity_key='album1';
        INSERT INTO entity_specs(kind,disc_number,id,track_number) SELECT 'track',1,md5('song'||n)::uuid,n FROM generate_series(1,61) n;
        INSERT INTO people(id,name) SELECT md5('actor'||n)::uuid,'Avalanche Performer '||n FROM generate_series(1,65) n;
        INSERT INTO item_credits(credit_type,entity_id,person_id,role,ordinal)
          SELECT 'person',id,md5('actor'||n)::uuid,'cast',n-1
          FROM entities CROSS JOIN LATERAL generate_series(1,CASE WHEN entity_key='private1' THEN 65 ELSE 64 END) n
          WHERE entity_key IN ('private1','movies1','movies2');
        INSERT INTO entity_fields(field_type,ordinal,entity_id,key,value) VALUES ('detail',0,md5('movies1')::uuid,'genre','Drama');
    "#).execute(db).await.unwrap();
    let libraries = sqlx::query_as::<_, (String, Uuid)>("SELECT name,id FROM libraries")
        .fetch_all(db)
        .await
        .unwrap();
    (viewer, libraries.into_iter().collect())
}

async fn read(api: &Api<'_>, query: Value, status: u16) -> Value {
    let mut defaults = json!({"view":"search","q":"avalanche"});
    defaults
        .as_object_mut()
        .unwrap()
        .extend(query.as_object().unwrap().clone());
    let mut url = Url::parse("http://localhost/v1/browse").unwrap();
    for (key, value) in defaults.as_object().unwrap() {
        let value = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned);
        url.query_pairs_mut().append_pair(key, &value);
    }
    api.request(
        Method::GET,
        &format!("/v1/browse?{}", url.query().unwrap()),
        None,
        status,
    )
    .await
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

fn string(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn ids(value: &Value) -> Vec<&str> {
    rows(value).iter().map(|row| string(&row["id"])).collect()
}

fn hits<'a>(page: &'a Value, section: &Value) -> Vec<&'a str> {
    if section["id"] == "people" {
        ids(&page["people"])
    } else {
        rows(&page["shelves"][string(&section["shelf"])])
            .iter()
            .map(string)
            .collect()
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn search_groups_pagination_and_account_visibility() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let (viewer, libraries) = seed(&service, &db, folder.path()).await;
    let server = service.start("serve").await;
    read(&Api::public(&service, &server), json!({}), 401).await;
    let api = Api::login(&service, &server, &viewer).await;
    for query in [
        json!({"group":"invalid"}),
        json!({"group":"people","sort":"not-a-sort"}),
        json!({"q":"x ".repeat(25)}),
        json!({"offset":60}),
    ] {
        read(&api, query, 400).await;
    }
    read(&api, json!({"library_id":libraries["private"]}), 404).await;
    for term in ["", "  ", "%_*"] {
        let empty = read(&api, json!({"q":term}), 200).await;
        assert!(rows(&empty["items"]).is_empty());
        assert!(rows(&empty["search"]["sections"]).is_empty());
        assert_eq!(empty["search"]["total"], 0);
    }
    pages(&api, libraries["private"]).await;
    narrowing(&api, &service, libraries["music"]).await;
    server.stop().await;
}

async fn pages(api: &Api<'_>, private: Uuid) {
    let expected = [
        ("movies", 75),
        ("series", 1),
        ("anime", 1),
        ("episodes", 63),
        ("music", 1),
        ("albums", 13),
        ("songs", 61),
        ("books", 1),
        ("audiobooks", 1),
        ("people", 64),
    ];
    let page = read(api, json!({"sort":"title"}), 200).await;
    let search = &page["search"];
    assert_eq!(search["group"], "all");
    assert!(page["next_offset"].is_null());
    let total: usize = expected.iter().map(|(_, total)| total).sum();
    assert_eq!(page["total"], total);
    assert_eq!(search["total"], total);
    let groups = expected.map(|(group, _)| group);
    let filters = std::iter::once("all")
        .chain(groups)
        .chain(["collections"])
        .collect::<Vec<_>>();
    assert_eq!(ids(&search["filters"]), filters);
    assert_eq!(ids(&search["sections"]), groups);
    assert!(rows(&page["people"]).iter().all(|row| row["titles"] == 2));
    assert!(
        rows(&page["people"])
            .iter()
            .all(|row| row["known"].is_string())
    );
    assert!(!page.to_string().contains(&private.to_string()));
    for (section, (group, total)) in rows(&search["sections"]).iter().zip(expected) {
        assert_eq!(section["total"], total);
        assert_eq!(hits(&page, section).len(), total.min(12));
        if total <= 12 {
            assert!(section["more"].is_null());
            continue;
        }
        let more = &section["more"];
        assert_eq!(
            more,
            &json!({"view":"search","q":"avalanche","group":group,"sort":"title","limit":60})
        );
        let mut found = Vec::new();
        let mut offset = Some(0);
        while let Some(start) = offset {
            let mut query = more.clone();
            query["offset"] = json!(start);
            let next = read(api, query, 200).await;
            let sections = rows(&next["search"]["sections"]);
            assert_eq!(sections.len(), 1);
            let current = &sections[0];
            assert_eq!(current["id"], group);
            assert!(current["more"].is_null());
            for count in [&next["total"], &next["search"]["total"], &current["total"]] {
                assert_eq!(*count, total);
            }
            assert_eq!(next["search"]["group"], group);
            found.extend(hits(&next, current).into_iter().map(str::to_owned));
            offset = next["next_offset"].as_u64();
            assert_eq!(offset, (found.len() < total).then_some(found.len() as u64));
        }
        assert_eq!(found[..12], hits(&page, section));
        assert_eq!(found.len(), total);
        assert_eq!(found.iter().collect::<BTreeSet<_>>().len(), total);
        let mut query = more.clone();
        query["offset"] = json!(total);
        let end = read(api, query, 200).await;
        assert_eq!(end["total"], total);
        assert!(end["next_offset"].is_null());
        assert!(rows(&end["search"]["sections"]).is_empty());
    }
}

async fn narrowing(api: &Api<'_>, service: &Service, music: Uuid) {
    assert_eq!(read(api, json!({"group":"tv"}), 200).await["total"], 2);
    let artist_page = read(api, json!({"q":"DR peacock"}), 200).await;
    let artists = rows(&artist_page["items"]);
    assert_eq!(artists.len(), 1);
    let artist = &artists[0];
    assert_eq!(artist["title"], "Dr. Peacock");
    assert_eq!(
        read(api, json!({"q":"Dr. Peacock"}), 200).await["items"],
        json!(artists)
    );
    for (group, total) in [("music", 1), ("albums", 13)] {
        assert_eq!(
            read(api, json!({"q":"ete","group":group}), 200).await["total"],
            total
        );
    }
    let albums = read(
        api,
        json!({"q":"ete","group":"albums","id":artist["id"]}),
        200,
    )
    .await;
    assert_eq!(albums["total"], 13);
    let album = |title| {
        &rows(&albums["items"])
            .iter()
            .find(|row| row["kind"] == "album" && row["title"] == title)
            .unwrap()["id"]
    };
    for (id, total) in [
        (&artist["id"], 61),
        (album("Avalanche Été 1"), 61),
        (album("Avalanche Été 2"), 0),
    ] {
        assert_eq!(
            read(api, json!({"group":"songs","id":id}), 200).await["total"],
            total
        );
    }
    assert_eq!(
        read(api, json!({"group":"people","genre":"Missing"}), 200).await["total"],
        0
    );
    let drama = read(api, json!({"genre":"Drama"}), 200).await;
    let people = rows(&drama["search"]["sections"])
        .iter()
        .find(|section| section["id"] == "people")
        .unwrap();
    assert_eq!(people["more"]["genre"], "Drama");
    assert_eq!(people["total"], 64);
    let cast = read(api, people["more"].clone(), 200).await;
    assert!(rows(&cast["people"]).iter().all(|row| row["titles"] == 1));
    assert_eq!(
        read(api, json!({"group":"movies","limit":2}), 200).await["next_offset"],
        2
    );
    let scoped = read(api, json!({"library_id":music,"sort":"rating"}), 200).await;
    assert_eq!(
        ids(&scoped["search"]["sections"]),
        ["music", "albums", "songs"]
    );
    let destination = &scoped["search"]["sections"][2]["more"];
    assert_eq!(destination["library_id"], json!(music));
    assert_eq!(read(api, destination.clone(), 200).await["total"], 61);
    service.cli(&["user", "revoke", "viewer", "music"]).await;
    read(api, destination.clone(), 404).await;
    assert!(rows(&read(api, json!({"group":"songs","offset":60}), 200).await["items"]).is_empty());
    assert!(
        ids(&read(api, json!({}), 200).await["search"]["filters"])
            .iter()
            .all(|group| !["music", "albums", "songs"].contains(group))
    );
    service.cli(&["user", "revoke", "viewer", "movies"]).await;
    assert_eq!(read(api, json!({"group":"people"}), 200).await["total"], 0);
    assert!(rows(&read(api, json!({}), 200).await["people"]).is_empty());
    for name in ["tv", "anime", "books", "audiobooks"] {
        service.cli(&["user", "revoke", "viewer", name]).await;
    }
    let empty = read(api, json!({}), 200).await;
    assert_eq!(
        empty["search"],
        json!({"group":"all","total":0,"sections":[],"filters":[{"id":"all","title":"All"}]})
    );
    assert!(rows(&empty["items"]).is_empty() && rows(&empty["people"]).is_empty());
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_full_page_of_starting_titles_counts_up_to_a_cap() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let (viewer, _) = seed(&service, &db, folder.path()).await;
    let other = service.account("movies_only", "movies").await;
    sqlx::raw_sql(
        r#"INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind,parent_id)
          SELECT md5(t.name||n)::uuid,a.library_id,t.name||n,t.name||' '||n,lower(t.name)||' '||n,
                 t.name||' '||n,lower(t.name)||' '||n,'track',a.id
            FROM entities a CROSS JOIN (VALUES ('The Gamma Ray',600),('Cold Gamma',30),('Zebra',5),
                ('Night Zebra',20)) t(name,total) CROSS JOIN LATERAL generate_series(1,t.total) n
            WHERE a.entity_key='album1';
        INSERT INTO entity_specs(kind,disc_number,id,track_number) SELECT 'track',1,id,row_number() OVER ()+100 FROM entities e
            WHERE kind='track' AND NOT EXISTS (SELECT FROM entity_specs m WHERE m.kind='track' AND m.id=e.id);"#,
    )
    .execute(&db)
    .await
    .unwrap();
    // The starting titles are found by the index, not by reading every title.
    let mut tx = db.begin().await.unwrap();
    sqlx::raw_sql("ANALYZE entities; SET LOCAL enable_seqscan=off;")
        .execute(&mut *tx)
        .await
        .unwrap();
    for (key, index) in [
        ("e.search_title", "entities_search_start "),
        (
            "replace(lower(e.display_title),'.','')",
            "entities_search_start_short ",
        ),
    ] {
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (COSTS OFF) SELECT e.id FROM entities e WHERE e.available
             AND e.kind=ANY($1) AND heya_search_squashed({key}) LIKE $2"
        )))
        .bind(vec!["track"])
        .bind("gamma%")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        println!("{}", plan.join("\n"));
        assert!(plan.join(" ").contains(index.trim()), "{plan:?}");
    }
    tx.rollback().await.unwrap();
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &viewer).await;
    let songs = async |query: Value| {
        let page = read(&api, query, 200).await;
        let section = page["search"]["sections"][0].clone();
        let titles: Vec<String> = hits(&page, &section)
            .iter()
            .map(|id| {
                rows(&page["items"])
                    .iter()
                    .find(|item| item["id"] == *id)
                    .map(|item| string(&item["title"]).to_owned())
                    .unwrap()
            })
            .collect();
        (page, section, titles)
    };
    // The starting titles fill the page: "gamma" is a later word of others.
    let (page, section, titles) = songs(json!({"group":"songs","q":"gamma"})).await;
    assert_eq!(section["total"], 500);
    assert_eq!(section["total_capped"], true);
    assert_eq!(page["search"]["total_capped"], true);
    assert!(
        titles.iter().all(|t| t.starts_with("The Gamma Ray")),
        "{titles:?}"
    );
    // Later pages count every hit.
    let (_, section, _) = songs(json!({"group":"songs","q":"gamma","offset":12})).await;
    assert_eq!(section["total"], 630);
    assert_ne!(section["total_capped"], true);
    // A count below the cap is exact.
    let (_, section, _) = songs(json!({"group":"songs","q":"avalanche"})).await;
    assert_eq!(section["total"], 61);
    assert_ne!(section["total_capped"], true);
    // One letter finds artists by their own name, and not by an album's: the
    // artist of the "Avalanche" albums is no hit, the one called A is first.
    sqlx::raw_sql(
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind)
          SELECT md5(n.name)::uuid,e.library_id,n.name,n.name,lower(n.name),n.name,lower(n.name),'artist'
            FROM entities e CROSS JOIN (VALUES ('Zed A'),('A')) n(name) WHERE e.entity_key='music1';",
    )
    .execute(&db)
    .await
    .unwrap();
    let (_, section, titles) = songs(json!({"group":"music","q":"a"})).await;
    assert_eq!(titles, ["A", "Zed A"]);
    assert_eq!(section["total"], 2);
    let (_, _, titles) = songs(json!({"group":"music","q":"av"})).await;
    assert_eq!(titles, ["Dr. Peacock"]);
    // Too few starting titles: the page is filled the full way.
    let (_, section, titles) = songs(json!({"group":"songs","q":"zebra"})).await;
    assert_eq!(section["total"], 25);
    assert_ne!(section["total_capped"], true);
    assert!(
        titles[..5].iter().all(|t| t.starts_with("Zebra")),
        "{titles:?}"
    );
    assert!(titles[5].starts_with("Night Zebra"), "{titles:?}");
    // The short way shows nothing of a library the account has not been given.
    let api = Api::login(&service, &server, &other).await;
    let page = read(&api, json!({"q":"gamma"}), 200).await;
    assert_eq!(page["search"]["total"], 0);
    server.stop().await;
}
