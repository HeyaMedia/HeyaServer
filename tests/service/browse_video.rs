use std::collections::{BTreeMap, BTreeSet};

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{Api, Postgres, Service, library, more, page, patch, rows, text};

async fn fixtures(db: &PgPool, films: Uuid, private: Uuid, shows: Uuid, count: i32) {
    sqlx::query("INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind,year)
        SELECT md5(key)::uuid,CASE WHEN key='hidden-film' THEN $2 ELSE $1 END,key,title,sort,title,lower(title),'movie',year
        FROM (VALUES ('matrix','The Matrix','matrix',1999),('eclair','An Éclair','eclair',2001),('zoo','A Zoo','zoo',2012),
              ('speed','2 Fast','2 fast',2003),('odd','[Odd]','[odd]',2005),('beacon','Original Title','beacon',2007),
              ('hidden-film','Hidden Film','hidden film',1600)) f(key,title,sort,year)")
        .bind(films).bind(private).execute(db).await.unwrap();
    sqlx::query("INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind,year)
        SELECT md5('film'||n)::uuid,$1,'film'||n,title,lower(title),title,lower(title),'movie',1980+n%40
        FROM generate_series(7,$2) n CROSS JOIN LATERAL (SELECT 'Movie '||lpad(n::text,5,'0') AS title) t")
        .bind(films).bind(count).execute(db).await.unwrap();
    sqlx::query("INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
        SELECT md5(key)::uuid,$1,key,title,lower(title),title,kind,md5(parent)::uuid FROM (VALUES
        ('show','The Show','series',NULL),('season','Season 1','season','show'),
        ('episode1','Episode 1','episode','season'),('episode2','Episode 2','episode','season')) show(key,title,kind,parent)")
        .bind(shows).execute(db).await.unwrap();
    sqlx::raw_sql("INSERT INTO entity_specs(kind,anime,id) VALUES('series',false,md5('show')::uuid);
        INSERT INTO entity_specs(kind,id,season_number) VALUES('season',md5('season')::uuid,1);
        INSERT INTO entity_specs(kind,id,episode_number) VALUES('episode',md5('episode1')::uuid,1),('episode',md5('episode2')::uuid,2);
        INSERT INTO entity_metadata(entity_id,match_state) VALUES (md5('zoo')::uuid,'no_match');
        UPDATE entities SET release_date='1999-03-31',rating=87,critic_rating=73,duration_ms=8160125,uhd=true,hdr=true,dolby_vision=true,hdr10_plus=true,atmos=true,several_files=true WHERE entity_key='matrix';
        UPDATE entities SET release_date='2001-02-04' WHERE entity_key='eclair';
        INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value) SELECT 'detail',md5(film)::uuid,key,n,value FROM (VALUES
           ('matrix','genre',0,'Action'),('matrix','genre',1,'Science Fiction'),('matrix','country',0,'US'),('matrix','country',1,'AU'),
           ('matrix','content_rating',0,'R'),('matrix','studio',0,'Warner Bros.'),('eclair','genre',0,'Comédie'),('eclair','country',0,'FR')) d(film,key,n,value);
        INSERT INTO people(id,name) VALUES (md5('zoe')::uuid,'Zoë Smith'),(md5('amy')::uuid,'Amy A'),
           (md5('lana')::uuid,'Lana'),(md5('lilly')::uuid,'Lilly');
        INSERT INTO item_credits(credit_type,entity_id,person_id,role,character,job,ordinal) SELECT 'person',md5(film)::uuid,md5(person)::uuid,role,character,job,n FROM (VALUES
           ('matrix','zoe','cast','Trinity',NULL,0),('matrix','zoe','cast','Other',NULL,1),('matrix','amy','cast','Oracle',NULL,2),
           ('matrix','lana','crew',NULL,'Director',0),('matrix','lana','crew',NULL,'Screenplay',1),
           ('matrix','lilly','crew',NULL,'Executive Producer',2),('eclair','zoe','cast',NULL,NULL,0)) c(film,person,role,character,job,n);
        INSERT INTO lists(origin,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,id,type,name,collection_key) VALUES('saved',false,'off',false,now(),ARRAY[]::text[],false,md5('matrix-collection')::uuid,'collection','The Matrix Collection','tmdb:collection:2344');
        INSERT INTO list_items(origin,id,queue_removed,queue_shuffle_added,queue_dj_added,list_id,entity_id,position) VALUES('saved',uuidv7(),false,false,false,md5('matrix-collection')::uuid,md5('matrix')::uuid,1);
        INSERT INTO library_files(id,library_id,library_path_id,path,class,size_bytes,modified_at,content_stamp,duration_ms,probed_at,inspection_pending)
        SELECT md5(file)::uuid,e.library_id,p.id,file||'.mkv','primary',123,now(),file,duration,CASE WHEN playable THEN now() END,NOT playable
        FROM (VALUES ('matrix','matrixmain',8160125,true),('matrix','matrixother',NULL,false),('episode1','episode1',60000,true),('episode2','episode2',60000,true)) f(entity,file,duration,playable)
        JOIN entities e ON e.id=md5(f.entity)::uuid JOIN library_paths p ON p.library_id=e.library_id;
        INSERT INTO file_streams(file_id,kind,codec,stream_index,width,height,hdr,color_transfer) VALUES
           (md5('matrixmain')::uuid,'video','hevc',0,3840,2160,true,'smpte2084'),
           (md5('matrixmain')::uuid,'audio','truehd',1,NULL,NULL,false,NULL),
           (md5('episode1')::uuid,'video','h264',0,1280,720,false,NULL),
           (md5('episode2')::uuid,'video','h264',0,1280,720,false,NULL);
        INSERT INTO file_details(file_id,key,ordinal,value) VALUES
           (md5('matrixmain')::uuid,'probe_format_bit_rate',0,'45000000');
        INSERT INTO file_stream_facts(file_id,ordinal,dv_profile,hdr10plus,profile) VALUES
           (md5('matrixmain')::uuid,0,'8','true',NULL),
           (md5('matrixmain')::uuid,1,NULL,NULL,'Dolby TrueHD + Dolby Atmos');
        INSERT INTO entity_files(entity_id,file_id,part_number,library_id)
        SELECT e.id,md5(file)::uuid,1,e.library_id FROM (VALUES ('matrix','matrixmain'),('matrix','matrixother'),
           ('episode1','episode1'),('episode2','episode2')) f(entity,file) JOIN entities e ON e.id=md5(entity)::uuid;
        ANALYZE entities; ANALYZE entity_files; ANALYZE item_credits;")
        .execute(db).await.unwrap();
}

struct Films<'a> {
    api: &'a Api<'a>,
    id: Uuid,
}

impl Films<'_> {
    async fn library(&self, options: Value) -> Value {
        let mut query = json!({"view":"library","group":"movies","library_id":self.id});
        query
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        page(self.api, &more(&query)).await
    }

    async fn facet(&self, field: &str, options: Value) -> Value {
        let mut query =
            json!({"view":"facets","group":"movies","library_id":self.id,"field":field});
        query
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        page(self.api, &more(&query)).await
    }

    async fn detail(&self, item: &str) -> Value {
        page(self.api, &more(&json!({"view":"detail","id":item}))).await
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn bounded_video_browse() {
    run(Postgres::start().await, 6).await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL; creates 50,000 synthetic films"]
async fn large_video_browse() {
    run(Postgres::with_storage("1g").await, 50_000).await;
}

async fn run(pg: Postgres, count: i32) {
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let films = library(&service, "films", "movies", folder.path()).await;
    let private = library(&service, "private", "movies", folder.path()).await;
    let shows = library(&service, "shows", "tv", folder.path()).await;
    fixtures(&db, films, private, shows, count).await;
    let ids: BTreeMap<String, String> = sqlx::query_as("SELECT entity_key,id::text FROM entities WHERE entity_key IN ('matrix','eclair','zoo','beacon','show','episode1','hidden-film')")
        .fetch_all(&db).await.unwrap().into_iter().collect();
    let credentials = service.account("viewer", "films").await;
    service.cli(&["user", "grant", "viewer", "shows"]).await;
    let other = service.account("other", "films").await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &credentials).await;
    let browse = Films {
        api: &api,
        id: films,
    };
    arrivals(&db, &api).await;
    let first = browse.library(json!({"limit":6})).await;
    assert_eq!(first["total"], count);
    assert_eq!(rows(&first["items"]).len(), 6);
    assert_eq!(first["next_offset"], json!((count > 6).then_some(6)));
    assert_eq!(
        rows(&first["shelves"]["results"])[2..5],
        [
            json!(ids["beacon"]),
            json!(ids["eclair"]),
            json!(ids["matrix"])
        ]
    );
    assert_eq!(
        first["letters"],
        json!([{"letter":"#","offset":0},{"letter":"B","offset":2},{"letter":"E","offset":3},{"letter":"M","offset":4},{"letter":"Z","offset":count-1}])
    );
    let descending = browse
        .library(json!({"sort":"title","order":"desc","limit":1}))
        .await;
    assert_eq!(descending["shelves"]["results"], json!([ids["zoo"]]));
    let end = browse.library(json!({"offset":count-1,"limit":1})).await;
    assert_eq!(end["shelves"]["results"], json!([ids["zoo"]]));
    assert!(end["next_offset"].is_null());
    assert!(
        ["total", "letters", "options"]
            .iter()
            .all(|key| end.get(key).is_none())
    );
    let options = &first["options"];
    for (flag, expected) in [
        ("unwatched", count),
        ("uhd", 1),
        ("hdr", 1),
        ("dolby_vision", 1),
        ("hdr10_plus", 1),
        ("atmos", 1),
        ("duplicates", 1),
        ("unmatched", 1),
    ] {
        let flag = rows(&options["filters"])
            .iter()
            .find(|row| row["id"] == flag)
            .unwrap();
        assert_eq!(flag["count"], expected);
    }
    let matrix = &ids["matrix"];
    let film = rows(&first["items"])
        .iter()
        .find(|row| row["id"] == *matrix)
        .unwrap();
    assert_eq!(film["title"], "The Matrix");
    assert_eq!(film["resolution"], "2160p");
    assert_eq!(film["duration_ms"], 8160125);
    assert_eq!(film["rating"].as_f64().unwrap() as f32, 8.7);
    assert_eq!(film["content_rating"], "R");
    assert!(
        ["hdr", "dolby_vision", "hdr10_plus", "atmos"]
            .iter()
            .all(|key| film[key] == true)
    );
    let flat = api.get("/v1/items?kind=movie&flat=true&limit=6").await;
    let entry = rows(&flat).iter().find(|row| row["id"] == *matrix).unwrap();
    assert_eq!(entry["resolution"], "2160p");
    for flag in ["dolby_vision", "hdr10_plus", "atmos"] {
        assert_eq!(entry[flag], true, "{flag}");
    }
    let embedded = rows(&entry["files"])
        .iter()
        .find_map(|file| {
            file["probe"]["streams"]
                .as_array()
                .filter(|s| !s.is_empty())
        })
        .unwrap();
    assert_eq!(embedded[0]["codec_type"], "video");
    assert_eq!(embedded[1]["codec_type"], "audio");
    assert_eq!(
        browse.detail(matrix).await["detail"]["primary"]["action"],
        "play"
    );
    assert!(browse.detail(&ids["zoo"]).await["detail"]["primary"].is_null());
    let series = browse.detail(&ids["show"]).await;
    assert_eq!(series["detail"]["sections"][0]["layout"], "episodes");
    assert_eq!(rows(&series["shelves"]["previews"]).len(), 2);
    pages(&api, count, private).await;

    let years = browse.facet("year", json!({"limit":3})).await;
    assert_eq!(years["next_offset"], 3);
    assert!(
        rows(&years["values"])
            .iter()
            .map(|row| text(&row["id"]).parse::<i32>().unwrap())
            .collect::<Vec<_>>()
            .windows(2)
            .all(|pair| pair[0] > pair[1])
    );
    let years = page(&api, "?view=facets&group=movies&field=year").await;
    assert!(rows(&years["values"]).iter().all(|row| row["id"] != "1600"));
    let filtered = browse
        .library(json!({"decade":1990,"sort":"year","order":"desc","limit":10}))
        .await;
    let expected: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM entities WHERE library_id=$1 AND year BETWEEN 1990 AND 1999",
    )
    .bind(films)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(filtered["total"], expected);
    assert!(filtered.get("letters").is_none());
    assert_eq!(&filtered["options"], options);
    for (alias, direction) in [("newest", "desc"), ("oldest", "asc")] {
        assert_eq!(
            browse.library(json!({"sort":alias,"limit":3})).await["shelves"],
            browse
                .library(json!({"sort":"year","order":direction,"limit":3}))
                .await["shelves"]
        );
    }
    let order = browse
        .library(json!({"sort":"random","seed":7,"limit":8}))
        .await;
    let order = rows(&order["shelves"]["results"]);
    for offset in [0, 4] {
        let chunk = browse
            .library(json!({"sort":"random","seed":7,"offset":offset,"limit":4}))
            .await;
        assert_eq!(
            &order[offset..(offset + 4).min(order.len())],
            rows(&chunk["shelves"]["results"])
        );
    }
    if count == 6 {
        let second = Api::login(&service, &server, &other).await;
        details(&db, &browse, &second, &ids, private).await;
        sections(&service, &db, &browse, &ids).await;
        // The worker keeps the streams of the titles.
        let worker = service.start("worker").await;
        streams(&db, &api).await;
        worker.stop().await;
    }
    server.stop().await;
}

/// The filters that ask what the files of a title have. The answers are kept,
/// and those of a title whose files just changed come from the files.
async fn streams(db: &PgPool, api: &Api<'_>) {
    let titles = async |group: &str, filters: Value| -> Vec<String> {
        let query = json!({"view":"library","group":group,"filters":filters.to_string()});
        let found = page(api, &more(&query)).await;
        let names: Vec<String> = rows(&found["items"])
            .iter()
            .map(|item| text(&item["title"]).to_owned())
            .collect();
        assert_eq!(found["total"], names.len(), "{filters}");
        names
    };
    let idle = async || {
        crate::support::eventually("the kept streams follow", async || {
            sqlx::query_scalar::<_, bool>(
                "SELECT NOT EXISTS(SELECT FROM work WHERE queue='streams')",
            )
            .fetch_one(db)
            .await
            .unwrap()
            .then_some(())
        })
        .await;
    };
    let check = async || {
        for (group, filters, expected) in [
            ("movies", json!({"resolution":["2160p"]}), "The Matrix"),
            ("movies", json!({"resolution":["720p"]}), ""),
            ("movies", json!({"hdr":["dolby_vision"]}), "The Matrix"),
            ("movies", json!({"hdr":["sdr"]}), ""),
            (
                "movies",
                json!({"audio_codec":["atmos","mp3"],"video_codec":["hevc"]}),
                "The Matrix",
            ),
            (
                "movies",
                json!({"audio_codec":["truehd"],"video_codec":["h264"]}),
                "",
            ),
            ("tv", json!({"resolution":["720p"]}), "The Show"),
            ("tv", json!({"audio_language":["Danish"]}), "The Show"),
            ("tv", json!({"audio_language":["eng"]}), ""),
        ] {
            assert_eq!(
                titles(group, filters.clone()).await.join(","),
                expected,
                "{group} {filters}"
            );
        }
        let languages = page(api, "?view=facets&group=tv&field=audio_language").await;
        assert_eq!(
            languages["values"],
            json!([{"id":"dan","label":"Danish","count":1}])
        );
    };
    idle().await;
    // As long as this holds the lock, the kept rows stay as they are.
    let mut hold = db.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('title_streams'))")
        .execute(&mut *hold)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO file_streams(file_id,kind,codec,stream_index,language)
         VALUES (md5('episode2')::uuid,'audio','aac',1,'da')",
    )
    .execute(db)
    .await
    .unwrap();
    check().await;
    hold.rollback().await.unwrap();
    idle().await;
    check().await;
}

/// What Home says is new in a show: all of it, a season, or an episode.
async fn arrivals(db: &PgPool, api: &Api<'_>) {
    let before: Vec<(Uuid, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as("SELECT id,added_at FROM entities WHERE kind='episode'")
            .fetch_all(db)
            .await
            .unwrap();
    let arrived = async |first: &str, second: &str| {
        for (key, day) in [("episode1", first), ("episode2", second)] {
            sqlx::query("UPDATE entities SET added_at=$2::timestamptz WHERE entity_key=$1")
                .bind(key)
                .bind(day)
                .execute(db)
                .await
                .unwrap();
        }
        let home = page(api, "?view=home&part=series").await;
        let mut new = rows(&home["items"])[0]["recently_added"].clone();
        new.as_object_mut().unwrap().remove("added_at");
        new
    };
    let id = async |key: &str| {
        sqlx::query_scalar::<_, String>("SELECT md5($1)::uuid::text")
            .bind(key)
            .fetch_one(db)
            .await
            .unwrap()
    };
    let (old, new) = ("2026-01-01T10:00:00Z", "2026-02-01T10:00:00Z");
    assert_eq!(
        arrived(old, "2026-01-01T12:00:00Z").await,
        json!({"kind":"series","episodes":2})
    );
    assert_eq!(
        arrived(old, new).await,
        json!({"kind":"episode","episodes":1,"season_id":id("season").await,
               "season_number":1,"episode_id":id("episode2").await,
               "episode_number":2,"episode_title":"Episode 2"})
    );
    // The second episode as a season of its own.
    sqlx::raw_sql("INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
        SELECT md5('season2')::uuid,library_id,'season2','Season 2','season 2','Season 2','season',id FROM entities WHERE entity_key='show';
        INSERT INTO entity_specs(kind,id,season_number) VALUES('season',md5('season2')::uuid,2);
        UPDATE entities SET parent_id=md5('season2')::uuid WHERE entity_key='episode2'")
        .execute(db).await.unwrap();
    assert_eq!(
        arrived(old, new).await,
        json!({"kind":"season","episodes":1,"season_id":id("season2").await,"season_number":2})
    );
    sqlx::raw_sql(
        "UPDATE entities SET parent_id=md5('season')::uuid WHERE entity_key='episode2';
        DELETE FROM entities WHERE entity_key='season2'",
    )
    .execute(db)
    .await
    .unwrap();
    // The newest file decides, whichever episode was found first.
    sqlx::raw_sql(
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
         SELECT md5(k.key)::uuid,e.library_id,k.key,k.key,k.key,k.key,k.kind,md5(k.parent)::uuid
         FROM entities e CROSS JOIN (VALUES ('other','series',NULL),('other season','season','other'),
             ('other episode','episode','other season')) k(key,kind,parent)
         WHERE e.entity_key='show';
         INSERT INTO entity_specs(kind,anime,id) VALUES('series',false,md5('other')::uuid);
         INSERT INTO entity_specs(kind,id,season_number) VALUES('season',md5('other season')::uuid,1);
         INSERT INTO entity_specs(kind,id,episode_number) VALUES('episode',md5('other episode')::uuid,1);
         UPDATE entities SET added_at='2026-01-15' WHERE entity_key='other episode'",
    )
    .execute(db)
    .await
    .unwrap();
    for (first, second) in [(old, new), (new, old)] {
        arrived(first, second).await;
        let home = page(api, "?view=home&part=series").await;
        let wanted = json!([id("show").await, id("other").await]);
        assert_eq!(home["shelves"]["tv"], wanted, "{first} {second}");
        let list = page(api, "?view=library&group=series&sort=added&order=desc").await;
        assert_eq!(list["shelves"]["results"], wanted, "{first} {second}");
    }
    sqlx::raw_sql(
        "DELETE FROM entities WHERE entity_key='other episode';
         DELETE FROM entities WHERE entity_key='other season';
         DELETE FROM entities WHERE entity_key='other'",
    )
    .execute(db)
    .await
    .unwrap();
    for (id, at) in before {
        sqlx::query("UPDATE entities SET added_at=$2 WHERE id=$1")
            .bind(id)
            .bind(at)
            .execute(db)
            .await
            .unwrap();
    }
}

async fn sections(
    service: &Service,
    db: &PgPool,
    films: &Films<'_>,
    ids: &BTreeMap<String, String>,
) {
    sqlx::raw_sql("INSERT INTO list_items(origin,id,queue_removed,queue_shuffle_added,queue_dj_added,list_id,entity_id,position) VALUES
         ('saved',uuidv7(),false,false,false,md5('matrix-collection')::uuid,md5('eclair')::uuid,2),('saved',uuidv7(),false,false,false,md5('matrix-collection')::uuid,md5('hidden-film')::uuid,3);
         INSERT INTO item_credits(credit_type,ordinal,entity_id,person_id,role,job) VALUES
         ('person',0,md5('eclair')::uuid,md5('lana')::uuid,'crew','Director'),('person',0,md5('hidden-film')::uuid,md5('lana')::uuid,'crew','Director');
         INSERT INTO entity_fields(field_type,ordinal,entity_id,key,value) VALUES
         ('detail',0,md5('beacon')::uuid,'genre','Action'),('detail',0,md5('hidden-film')::uuid,'genre','Action')")
        .execute(db).await.unwrap();
    let matrix = &ids["matrix"];
    let check = |data: Value, scoped: Option<Uuid>| async move {
        let sections = rows(&data["detail"]["sections"]);
        assert_eq!(
            sections
                .iter()
                .map(|row| text(&row["id"]))
                .collect::<Vec<_>>(),
            ["cast", "collection", "director", "related"]
        );
        assert_eq!(
            data["shelves"]["collection"],
            json!([matrix, ids["eclair"]])
        );
        assert_eq!(data["shelves"]["director"], json!([ids["eclair"]]));
        assert_eq!(data["shelves"]["related"], json!([ids["beacon"]]));
        assert_eq!(sections[2]["title"], "More from Lana");
        // What the titles say, for a client in another language.
        assert_eq!(sections[0]["title_say"], Value::Null);
        assert_eq!(
            sections[1]["title_say"],
            json!({"code": "name", "values": {"name": sections[1]["title"]}})
        );
        assert_eq!(
            sections[2]["title_say"],
            json!({"code": "more_from_person", "values": {"name": "Lana"}})
        );
        for (section, total) in [(&sections[1], 2), (&sections[2], 1)] {
            assert_eq!(section["total"], total);
            let mut query = section["more"].clone();
            assert_eq!(query["library_id"], json!(scoped));
            query
                .as_object_mut()
                .unwrap()
                .retain(|_, value| !value.is_null());
            let page = page(films.api, &more(&query)).await;
            assert_eq!(
                rows(&page["shelves"]["results"])
                    .iter()
                    .map(text)
                    .collect::<BTreeSet<_>>(),
                BTreeSet::from([matrix.as_str(), ids["eclair"].as_str()])
            );
        }
        assert!(!data.to_string().contains(&ids["hidden-film"]));
    };
    check(films.detail(matrix).await, None).await;
    service.cli(&["user", "grant", "viewer", "private"]).await;
    let accessible = films.detail(matrix).await;
    assert_eq!(
        accessible["shelves"]["collection"],
        json!([ids["hidden-film"], matrix, ids["eclair"]])
    );
    assert!(rows(&accessible["shelves"]["director"]).contains(&json!(ids["hidden-film"])));
    assert!(rows(&accessible["shelves"]["related"]).contains(&json!(ids["hidden-film"])));
    let scoped = page(
        films.api,
        &more(&json!({"view":"detail","id":matrix,"library_id":films.id})),
    )
    .await;
    check(scoped, Some(films.id)).await;
    service.cli(&["user", "revoke", "viewer", "private"]).await;
    check(films.detail(matrix).await, None).await;
}

async fn pages(api: &Api<'_>, count: i32, private: Uuid) {
    let home = page(api, "?view=home").await;
    let mut ids = Vec::new();
    for offset in [0, 2, 4] {
        let section = page(
            api,
            &format!("?view=home&section=movies&offset={offset}&limit=2"),
        )
        .await;
        ids.extend_from_slice(rows(&section["shelves"]["results"]));
        assert_eq!(section["total"], count);
        assert!(section.get("home").is_none());
    }
    assert_eq!(ids, rows(&home["shelves"]["movie"])[..6]);
    let last = page(
        api,
        &format!("?view=home&section=movies&offset={}", count - 1),
    )
    .await;
    assert_eq!(rows(&last["shelves"]["results"]).len(), 1);
    assert!(last["next_offset"].is_null());
    let dashboard = page(api, "?view=dashboard&group=movies").await;
    let recent = rows(&dashboard["shelves"]["recent"]);
    let first = page(
        api,
        &format!(
            "?view=dashboard&group=movies&section=recent&limit={}",
            recent.len()
        ),
    )
    .await;
    assert_eq!(rows(&first["shelves"]["results"]), recent);
    assert_eq!(first["total"], count);
    assert!(first.get("dashboard").is_none());
    let next = page(
        api,
        &format!(
            "?view=dashboard&group=movies&section=recent&offset={}",
            recent.len()
        ),
    )
    .await;
    assert!(
        rows(&next["shelves"]["results"])
            .iter()
            .all(|id| !recent.contains(id))
    );
    for rejected in [
        "view=home&section=bogus".to_owned(),
        "view=dashboard&group=movies&section=bogus".to_owned(),
        format!("view=dashboard&group=movies&section=library-{private}"),
    ] {
        api.request(Method::GET, &format!("/v1/browse?{rejected}"), None, 400)
            .await;
    }
}

async fn details(
    db: &PgPool,
    films: &Films<'_>,
    other: &Api<'_>,
    ids: &BTreeMap<String, String>,
    private: Uuid,
) {
    let matrix = &ids["matrix"];
    let api = films.api;
    assert_eq!(
        films.facet("genre", json!({"q":"COMEDIE"})).await["values"],
        json!([{"id":"Comédie","label":"Comédie","count":1}])
    );
    let cast = films.facet("actor", json!({})).await;
    assert_eq!(
        rows(&cast["values"])
            .iter()
            .map(|row| (text(&row["label"]), row["count"].as_u64().unwrap()))
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([("Zoë Smith", 2), ("Amy A", 1)])
    );
    let lady = films.facet("actor", json!({"q":"ZOE","limit":1})).await;
    assert_eq!(lady["values"][0]["label"], "Zoë Smith");
    let director = films.facet("director", json!({})).await;
    for (field, label) in [
        ("writer", "Lana"),
        ("producer", "Lilly"),
        ("collection", "The Matrix Collection"),
        ("content_rating", "R"),
        ("country", "AU"),
        ("studio", "Warner Bros."),
        ("decade", "1990s"),
    ] {
        let response = films.facet(field, json!({})).await;
        assert!(
            rows(&response["values"])
                .iter()
                .any(|row| row["label"] == label || (field == "decade" && row["id"] == "1990")),
            "{response}"
        );
    }
    let mut conditions = json!({"genre":"Action","person":director["values"][0]["id"],"role":"director","filter":"hdr10_plus","year":1999,"decade":1990,"country":"AU","studio":"Warner Bros.","content_rating":"R","collection":"tmdb:collection:2344","type":"movies"});
    assert_eq!(
        films.library(conditions.clone()).await["shelves"]["results"],
        json!([matrix])
    );
    conditions["country"] = json!("FR");
    assert_eq!(films.library(conditions).await["total"], 0);
    assert_eq!(
        films.library(json!({"filter":"unmatched"})).await["shelves"]["results"],
        json!([ids["zoo"]])
    );
    assert_eq!(
        films.library(json!({"filter":"duplicates"})).await["shelves"]["results"],
        json!([matrix])
    );
    sqlx::query("UPDATE entity_files SET part_number=2 WHERE file_id=md5('matrixother')::uuid")
        .execute(db)
        .await
        .unwrap();
    // The scanner keeps this column: two files that are two parts are no copies.
    sqlx::query("UPDATE entities SET several_files=false WHERE id=md5('matrix')::uuid")
        .execute(db)
        .await
        .unwrap();
    assert_eq!(
        films.library(json!({"filter":"duplicates"})).await["total"],
        0
    );
    // The scanner keeps this one as well.
    for (marked, total) in [(false, 0), (true, 1)] {
        sqlx::query("UPDATE entities SET hdr10_plus=$1 WHERE id=md5('matrix')::uuid")
            .bind(marked)
            .execute(db)
            .await
            .unwrap();
        assert_eq!(
            films.library(json!({"filter":"hdr10_plus"})).await["total"],
            total
        );
    }
    assert_eq!(
        films.library(json!({"sort":"critic_rating"})).await["shelves"]["results"][0],
        *matrix
    );
    api.request(
        Method::PUT,
        &format!("/v1/items/{matrix}/progress"),
        Some(&json!({"position":120000,"unit":"ms"})),
        204,
    )
    .await;
    let detail = films.detail(matrix).await;
    assert_eq!(detail["detail"]["primary"]["action"], "resume");
    assert_eq!(detail["detail"]["primary"]["position_ms"], 120000);
    assert_eq!(
        films
            .library(json!({"filter":"in_progress","sort":"progress"}))
            .await["shelves"]["results"],
        json!([matrix])
    );
    // A part of Home has the same titles as the whole page.
    let home = page(api, "?view=home").await;
    assert_eq!(home["shelves"]["continuing"], json!([matrix]));
    for (part, shelf) in [
        ("watching", "continuing"),
        ("banner", "continuing"),
        ("top-rated", "top"),
        ("movies", "movie"),
        ("series", "tv"),
        ("anime", "anime"),
    ] {
        let alone = page(api, &format!("?view=home&part={part}")).await;
        // What a part counts is what the whole page counts.
        for (kind, total) in alone["totals"].as_object().unwrap() {
            assert_eq!(Some(total), home["totals"].get(kind), "{part} {kind}");
        }
        assert_eq!(alone["shelves"][shelf], home["shelves"][shelf], "{part}");
        for item in rows(&alone["items"]) {
            let whole = rows(&home["items"])
                .iter()
                .find(|whole| whole["id"] == item["id"]);
            assert_eq!(
                Some(&item["children"]),
                whole.map(|whole| &whole["children"])
            );
        }
    }
    for item in [matrix, &ids["episode1"], &ids["show"]] {
        api.request(
            Method::PUT,
            &format!("/v1/items/{item}/watched"),
            Some(&json!({"finished":true})),
            204,
        )
        .await;
        if item == &ids["episode1"] {
            assert_eq!(
                page(api, "?view=library&group=tv&filter=in_progress").await["shelves"]["results"],
                json!([ids["show"]])
            );
        }
    }
    assert_eq!(
        films.detail(matrix).await["detail"]["primary"]["action"],
        "replay"
    );
    assert_eq!(
        page(api, "?view=library&group=tv&filter=watched").await["shelves"]["results"],
        json!([ids["show"]])
    );
    patch(
        api,
        "saved",
        "0",
        json!({(matrix):true,(&ids["eclair"]):true}),
    )
    .await;
    assert_eq!(
        page(api, "?view=saved&genre=Action&filter=watched").await["total"],
        1
    );
    let second = Films {
        api: other,
        id: films.id,
    };
    assert_eq!(
        second.detail(matrix).await["detail"]["primary"]["action"],
        "play"
    );
    assert_eq!(
        second.library(json!({"filter":"watched"})).await["total"],
        0
    );
    assert_eq!(
        second.library(json!({"filter":"unwatched"})).await["total"],
        6
    );
    other
        .request(
            Method::GET,
            &format!("/v1/browse?view=facets&field=year&library_id={private}"),
            None,
            404,
        )
        .await;
    other
        .request(Method::GET, "/v1/browse?view=library&role=actor", None, 400)
        .await;
}
