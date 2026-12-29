use std::collections::BTreeSet;
use std::path::Path;

use reqwest::{Method, Url};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

#[path = "browse_video.rs"]
mod video;

fn rows(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}
fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

async fn assets(db: &PgPool, library: Uuid, count: i32) {
    sqlx::query("INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind,parent_id) VALUES
      (md5('artist')::uuid,$1,'artist','Dr. Peacock','dr peacock','Dr. Peacock','dr peacock','artist',NULL),
      (md5('album')::uuid,$1,'album','Un été à Paris','un ete a paris','Un été à Paris','un ete a paris','album',md5('artist')::uuid)")
        .bind(library).execute(db).await.unwrap();
    sqlx::raw_sql("INSERT INTO entity_specs(kind,id) VALUES('artist',md5('artist')::uuid);
      INSERT INTO entity_specs(kind,id,primary_artist_id) VALUES('album',md5('album')::uuid,md5('artist')::uuid)")
        .execute(db).await.unwrap();
    sqlx::query("INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind,parent_id)
      SELECT md5(n::text)::uuid,$1,n::text,title,lower(title),title,lower(title),'track',md5('album')::uuid
      FROM generate_series(1,$2) n CROSS JOIN LATERAL (SELECT 'Song '||lpad(n::text,7,'0') AS title) t")
        .bind(library).bind(count).execute(db).await.unwrap();
    sqlx::query("INSERT INTO entity_specs(kind,disc_number,id,track_number) SELECT 'track',1,md5(n::text)::uuid,n FROM generate_series(1,$1) n")
        .bind(count).execute(db).await.unwrap();
    sqlx::query("INSERT INTO library_files(id,library_path_id,path,class,size_bytes,modified_at,content_stamp,status,inspection_pending,last_error,library_id)
      SELECT e.id,p.id,e.entity_key||'.flac','primary',123,now(),e.entity_key,
        CASE WHEN e.entity_key='1' THEN 'encrypted' WHEN e.entity_key='2' THEN 'error' ELSE 'ok' END,
        e.entity_key NOT IN ('1','2'),CASE WHEN e.entity_key='2' THEN 'io' END,e.library_id
      FROM entities e JOIN library_paths p ON p.library_id=e.library_id WHERE e.library_id=$1 AND e.kind='track'")
        .bind(library).execute(db).await.unwrap();
    sqlx::query("INSERT INTO entity_files(entity_id,file_id,part_number,library_id) SELECT id,id,1,library_id FROM entities WHERE library_id=$1 AND kind='track'")
        .bind(library).execute(db).await.unwrap();
    sqlx::raw_sql(
        "ANALYZE entities; ANALYZE entity_files; ANALYZE library_files; ANALYZE entity_specs",
    )
    .execute(db)
    .await
    .unwrap();
}

/// Tempo bands follow the tags of each file of a song as they change.
async fn tempo_counts(api: &Api<'_>, db: &PgPool) {
    let bands = async || {
        let found = page(api, "?view=facets&group=songs&field=tempo").await;
        rows(&found["values"])
            .iter()
            .map(|value| {
                (
                    text(&value["id"]).to_owned(),
                    value["count"].as_i64().unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    let run = async |sql: &'static str| {
        sqlx::raw_sql(sql).execute(db).await.unwrap();
    };
    let band = |id: &str| (id.to_owned(), 1);
    run("INSERT INTO file_details(file_id,key,ordinal,value)
        VALUES(md5('3')::uuid,'probe_music_tag_bpm',0,'120.4')")
    .await;
    assert_eq!(bands().await, [band("120-139")]);
    run("UPDATE file_details SET value='0' WHERE key='probe_music_tag_bpm'").await;
    assert_eq!(bands().await, []);
    run("UPDATE file_details SET value='150' WHERE key='probe_music_tag_bpm'").await;
    assert_eq!(bands().await, [band("140-159")]);
    // A second file of the same song, with another tempo.
    run("INSERT INTO library_files(id,library_path_id,path,class,size_bytes,modified_at,content_stamp,status,inspection_pending,library_id)
          SELECT md5('3b')::uuid,library_path_id,'3b.flac',class,size_bytes,modified_at,'3b','ok',false,library_id
          FROM library_files WHERE id=md5('3')::uuid;
        INSERT INTO entity_files(entity_id,file_id,part_number,library_id)
          SELECT entity_id,md5('3b')::uuid,part_number,library_id FROM entity_files WHERE file_id=md5('3')::uuid;
        INSERT INTO file_details(file_id,key,ordinal,value)
          VALUES(md5('3b')::uuid,'probe_music_tag_bpm',0,'90')")
    .await;
    assert_eq!(bands().await, [band("30-99"), band("140-159")]);
    // Steady beats go before the tag. A song without them keeps that of the tag.
    run(
        "INSERT INTO file_mix(has_beats,file_id,tempo_bpm,end_beat_ms,end_bar_ms,end_to_ms,end_low,end_all)
          VALUES(true,md5('3b')::uuid,180,333.3,0,0,'\\x01','\\x01'),
              (true,md5('3')::uuid,75,NULL,NULL,NULL,NULL,NULL)",
    )
    .await;
    assert_eq!(bands().await, [band("140-159"), band("160-300")]);
    run("DELETE FROM file_mix WHERE has_beats AND length_ms IS NULL").await;
    // A broken file and a hidden song are not counted.
    run("UPDATE library_files SET status='error' WHERE id=md5('3b')::uuid").await;
    assert_eq!(bands().await, [band("140-159")]);
    run("UPDATE entities SET available=false WHERE id IN
            (SELECT entity_id FROM entity_files WHERE file_id=md5('3')::uuid)")
    .await;
    assert_eq!(bands().await, []);
    run("UPDATE entities SET available=true WHERE id IN
            (SELECT entity_id FROM entity_files WHERE file_id=md5('3')::uuid)")
    .await;
    run("DELETE FROM library_files WHERE id=md5('3b')::uuid").await;
    assert_eq!(bands().await, [band("140-159")]);
    run("DELETE FROM file_details WHERE key='probe_music_tag_bpm'").await;
    assert_eq!(bands().await, []);
}

/// Genres by their number of songs, and by name.
async fn genre_counts(api: &Api<'_>, db: &PgPool, count: i32) {
    // Every song is "Zouk", the first two are also "Ambient".
    sqlx::query(
        "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
        SELECT 'detail',md5(n::text)::uuid,'genre',g.ordinal,g.value FROM generate_series(1,$1) n
        CROSS JOIN (VALUES(0,'Zouk'),(1,'Ambient')) g(ordinal,value) WHERE g.ordinal=0 OR n<=2",
    )
    .bind(count)
    .execute(db)
    .await
    .unwrap();
    for (sort, expected) in [
        ("", ["Ambient", "Zouk"]),
        ("&sort=count", ["Zouk", "Ambient"]),
    ] {
        let found = page(api, &format!("?view=facets&group=songs&field=genre{sort}")).await;
        assert_eq!(found["total"], 2);
        assert_eq!(
            rows(&found["values"])
                .iter()
                .map(|value| text(&value["id"]))
                .collect::<Vec<_>>(),
            expected
        );
    }
    // Case and a hyphen do not make another genre, and an old spelling still finds
    // it. A task names a genre that is new, a moment after it arrives.
    let named = async |key: &str| {
        for _ in 0..100 {
            let found: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM genres WHERE key=$1)")
                .bind(key)
                .fetch_one(db)
                .await
                .unwrap();
            if found {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("the genre {key} got no name");
    };
    sqlx::query(
        "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
        VALUES('detail',md5('album')::uuid,'genre',0,'Nu-Disco')",
    )
    .execute(db)
    .await
    .unwrap();
    named("zouk").await;
    named("nu disco").await;
    // One value can hold several genres, or none.
    sqlx::query(
        "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
        VALUES('detail',md5('1')::uuid,'genre',2,'zouk'),('detail',md5('artist')::uuid,'genre',0,'nu disco; 52 |#zouk'),
              ('detail',md5('2')::uuid,'genre',3,'[00:22.92] oh')",
    )
    .execute(db)
    .await
    .unwrap();
    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT value FROM entity_fields WHERE field_type='detail' AND key='genre' AND entity_id IN
            (md5('1')::uuid,md5('2')::uuid,md5('album')::uuid,md5('artist')::uuid)
         ORDER BY value COLLATE \"C\"",
    )
    .fetch_all(db)
    .await
    .unwrap();
    assert_eq!(
        stored,
        [
            "Ambient", "Ambient", "Nu-Disco", "Nu-Disco", "Zouk", "Zouk", "Zouk"
        ]
    );
    let found = page(api, "?view=library&group=albums&genre=NU%20DISCO").await;
    assert_eq!(rows(&found["items"]).len(), 2);
    sqlx::query("DELETE FROM entity_fields WHERE field_type='detail' AND key='genre'")
        .execute(db)
        .await
        .unwrap();
}

async fn library(service: &Service, label: &str, kind: &str, root: &Path) -> Uuid {
    let path = root.join(label);
    std::fs::create_dir(&path).unwrap();
    serde_json::from_value(
        service
            .json(&["library", "add", label, kind, path.to_str().unwrap()])
            .await,
    )
    .unwrap()
}

async fn patch(api: &Api<'_>, section: &str, revision: &str, set: Value) -> Value {
    api.request(
        Method::PATCH,
        &format!("/v1/profile/{section}"),
        Some(&json!({"revision":revision,"set":set})),
        200,
    )
    .await
}

async fn page(api: &Api<'_>, query: &str) -> Value {
    api.get(&format!("/v1/browse{query}")).await
}

fn more(data: &Value) -> String {
    let args: Vec<_> = data
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| {
            (
                key,
                value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned),
            )
        })
        .collect();
    let url = Url::parse_with_params("http://127.0.0.1/v1/browse", args).unwrap();
    format!("?{}", url.query().unwrap())
}

async fn music(
    api: &Api<'_>,
    remote: &Api<'_>,
    db: &PgPool,
    count: i32,
) -> (String, String, String) {
    let home = page(api, "").await;
    assert_eq!(home["totals"]["track"], count);
    assert!(rows(&home["items"]).len() <= 5);
    let sections = rows(&home["home"]["sections"]);
    assert_eq!(
        sections
            .iter()
            .map(|row| text(&row["id"]))
            .collect::<Vec<_>>(),
        ["albums", "artists"]
    );
    assert_eq!(home["totals"]["artist"], 1);
    assert_eq!(sections[0]["total"], 1);
    assert!(home["home"]["empty"].is_null());
    assert_eq!(home["home"]["hero"], home["shelves"]["featured"]);
    assert_eq!(
        sections[0]["more"],
        json!({"group":"albums","sort":"added"})
    );
    let revision = patch(api, "preferences", "0", json!({"homeRows":[{"id":"albums","shown":true},{"id":"summary","shown":true},{"id":"retired","shown":true}]})).await;
    let updated = page(remote, "?view=home").await;
    assert_ne!(updated["revision"]["content"], home["revision"]["content"]);
    // A saved order from before a row existed gets the row next to its neighbor.
    assert_eq!(
        rows(&updated["home"]["sections"])
            .iter()
            .map(|row| text(&row["id"]))
            .collect::<Vec<_>>(),
        ["albums", "artists"]
    );
    let revision = patch(
        api,
        "preferences",
        text(&revision["revision"]),
        json!({"homeRows":[{"id":"albums","shown":false},{"id":"artists","shown":false}]}),
    )
    .await;
    assert_eq!(
        page(remote, "?view=home").await["home"]["empty"],
        "all_hidden"
    );
    let revision = patch(
        api,
        "preferences",
        text(&revision["revision"]),
        json!({"homeRows":[]}),
    )
    .await;
    let artist = text(&home["shelves"]["artist"][0]).to_owned();
    let album = text(&home["shelves"]["album"][0]).to_owned();
    assert_eq!(home["shelves"]["sidebar_artists"], json!([artist]));
    for query in ["dr%20peacock", "ete%20paris"] {
        assert_eq!(
            page(api, &format!("?view=search&q={query}")).await["shelves"]["results"],
            json!([artist])
        );
    }
    let found = page(api, &format!("?view=search&q=song%20{count:07}")).await;
    // A long word also finds its close spellings, after the song named.
    let track = text(&found["shelves"]["track"][0]).to_owned();
    let title = rows(&found["items"])
        .iter()
        .find(|item| item["id"] == track.as_str())
        .map(|item| text(&item["title"]).to_owned());
    assert_eq!(title, Some(format!("Song {count:07}")));
    let songs = page(api, "?view=search&q=song").await;
    assert_eq!(rows(&songs["search"]["sections"]).len(), 1);
    let section = &songs["search"]["sections"][0];
    assert_eq!(section["id"], "songs");
    // Every song starts with the word, so a first page stops counting at 500.
    assert_eq!(section["total"], 500);
    assert_eq!(section["total_capped"], true);
    assert_eq!(rows(&songs["shelves"][text(&section["shelf"])]).len(), 12);
    assert_eq!(rows(&songs["items"]).len(), 14);
    let batch = page(api, &more(&section["more"])).await;
    assert_eq!(batch["total"], 500);
    assert_eq!(batch["next_offset"], 60);
    assert_eq!(
        &rows(&batch["shelves"]["results"])[..12],
        rows(&songs["shelves"]["track"])
    );
    assert_eq!(rows(&batch["items"]).len(), 62);
    let revision = patch(
        api,
        "loved",
        text(&revision["revision"]),
        json!({track.clone():true}),
    )
    .await;
    let playlist = format!("playlist-{}", Uuid::new_v4());
    patch(
        api,
        "playlists",
        text(&revision["revision"]),
        json!({(&playlist):{"name":"Set one","tracks":[track]}}),
    )
    .await;
    for list in ["loved", &playlist] {
        assert_eq!(
            page(api, &format!("?view=playlist&sort=shuffle&list={list}")).await["shelves"]["results"],
            json!([track])
        );
    }
    let one = page(api, "?view=library&group=songs&sort=title&limit=100").await;
    let two = page(
        api,
        "?view=library&group=songs&sort=title&limit=100&offset=100",
    )
    .await;
    assert_eq!(one["next_offset"], 100);
    assert_eq!(rows(&one["items"]).len(), 102);
    let ids = |page: &Value| {
        rows(&page["shelves"]["results"])
            .iter()
            .map(|id| text(id).to_owned())
            .collect::<BTreeSet<_>>()
    };
    assert!(ids(&one).is_disjoint(&ids(&two)));
    let detail = page(api, &format!("?view=detail&id={album}")).await;
    assert!(detail.get("detail").is_none());
    let children = rows(&detail["shelves"]["children"]);
    assert_eq!(children.len(), 200);
    let playable = |result: &Value| {
        rows(&result["items"])
            .iter()
            .filter(|item| item["album_playback"].as_bool() == Some(true))
            .map(|item| text(&item["id"]).to_owned())
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(
        playable(&detail),
        children.iter().map(|id| text(id).to_owned()).collect()
    );
    assert!(playable(&one).is_empty());
    let bad: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM entity_specs WHERE kind='track' AND track_number IN (1,2)",
    )
    .fetch_all(db)
    .await
    .unwrap();
    let shuffled = ids(&page(api, "?view=shuffle&group=songs&limit=100").await);
    assert_eq!(shuffled.len(), 100);
    assert!(bad.iter().all(|id| !shuffled.contains(id)));
    if count <= 1000 {
        let album_order = page(
            api,
            &format!("?view=library&group=songs&id={album}&sort=sequence"),
        )
        .await;
        let artist_order = page(
            api,
            &format!("?view=library&group=songs&id={artist}&sort=sequence"),
        )
        .await;
        assert!(!playable(&album_order).is_empty());
        assert!(playable(&artist_order).is_empty());
        let first: String = sqlx::query_scalar(
            "SELECT id::text FROM entity_specs WHERE kind='track' AND track_number=3",
        )
        .fetch_one(db)
        .await
        .unwrap();
        assert_eq!(artist_order["shelves"]["results"][0], first);
    }
    api.request(Method::GET, "/v1/browse?view=library&sort=bogus", None, 400)
        .await;
    for (name, query) in [("Renamed", "Renamed"), ("My Artist", "My%20Artist")] {
        sqlx::query("UPDATE entities SET display_title=$1,search_terms=lower($1),sort_title=lower($1),changed_at=now() WHERE entity_key='artist'").bind(name).execute(db).await.unwrap();
        assert_eq!(
            page(api, &format!("?view=search&q={query}")).await["shelves"]["results"],
            json!([artist])
        );
    }
    (artist, album, track)
}

const WEEKEND: &str = "list-90fe452f-889f-41a6-a4b4-9dc0ee3a208a";

async fn credits_and_progress(
    service: &Service,
    api: &Api<'_>,
    db: &PgPool,
    root: &Path,
    artist: &str,
) -> (Uuid, Uuid) {
    let before = api.get("/v1/browse/revision").await;
    assert_eq!(before["age_limited"], false, "an account without a library");
    let library = library(service, "films", "movies", root).await;
    service.cli(&["user", "grant", "listener", "films"]).await;
    let film: Uuid = sqlx::query_scalar("INSERT INTO entities(library_id,entity_key,title,sort_title,display_title,search_terms,kind) VALUES($1,'film','Test film','test film','Test film','test film','movie') RETURNING id").bind(library).fetch_one(db).await.unwrap();
    let person: Uuid =
        sqlx::query_scalar("INSERT INTO people(name) VALUES('Zoë Smith') RETURNING id")
            .fetch_one(db)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO item_credits(credit_type,ordinal,entity_id,person_id,role,character) VALUES('person',0,$1,$2,'cast','Captain')",
    )
    .bind(film)
    .bind(person)
    .execute(db)
    .await
    .unwrap();
    assert_ne!(
        api.get("/v1/browse/revision").await["content"],
        before["content"]
    );
    let hit = page(api, "?view=search&q=zoe%20smith").await;
    assert_eq!(rows(&hit["people"]).len(), 1);
    assert_eq!(hit["people"][0]["id"], person.to_string());
    assert_eq!(hit["people"][0]["titles"], 1);
    let known: String = sqlx::query_scalar("SELECT title FROM entities WHERE id=$1")
        .bind(film)
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(hit["people"][0]["known"], known);
    assert_eq!(
        page(api, &format!("?view=person&person={person}")).await["items"][0]["details"]["cast"][0]
            ["character"],
        "Captain"
    );
    let item = format!("/v1/items/{film}");
    let progress = async |position| {
        api.request(
            Method::PUT,
            &format!("{item}/progress"),
            Some(&json!({"position":position,"unit":"ms"})),
            204,
        )
        .await
    };
    progress(250).await;
    assert!(rows(&page(api, "").await["shelves"]["continuing"]).is_empty());
    progress(31_500).await;
    let state = page(api, "").await;
    assert_eq!(state["shelves"]["continuing"], json!([film]));
    let section = &state["home"]["sections"][0];
    assert_eq!(section["shelf"], "continuing");
    assert_eq!(section["total"], 1);
    assert_eq!(section["title"], "Continue watching");
    let watching = page(api, "?view=home&section=watching").await;
    assert_eq!(watching["shelves"]["results"], json!([film]));
    assert_eq!(watching["total"], 1);
    assert!(watching["next_offset"].is_null() && watching.get("home").is_none());
    assert_eq!(watching["revision"], state["revision"]);
    let original = api.get(&item).await;
    let shelf = api.get("/v1/browse/revision").await;
    let continuation = format!("{item}/continue");
    let hide = async |hidden| {
        api.request(
            Method::PUT,
            &continuation,
            Some(&json!({"hidden":hidden})),
            204,
        )
        .await
    };
    hide(true).await;
    assert!(rows(&page(api, "").await["shelves"]["continuing"]).is_empty());
    assert_ne!(
        api.get("/v1/browse/revision").await["content"],
        shelf["content"]
    );
    let hidden = api.get(&item).await;
    assert_eq!(hidden["item"]["continue_hidden"], true);
    assert_eq!(hidden["item"]["position"], 31_500);
    assert_eq!(hidden["item"]["finished"], false);
    assert_eq!(
        hidden["item"]["progress_at"],
        original["item"]["progress_at"]
    );
    hide(false).await;
    assert_eq!(page(api, "").await["shelves"]["continuing"], json!([film]));
    hide(true).await;
    progress(32_000).await;
    assert_eq!(page(api, "").await["shelves"]["continuing"], json!([film]));
    patch(
        api,
        "lists",
        text(&api.get("/v1/profile/lists").await["revision"]),
        json!({WEEKEND:{"name":"Weekend","items":[film,artist]}}),
    )
    .await;
    // A card names its list as the profile does, so a client can match them.
    let cards = page(api, "?view=lists").await["lists"].take();
    let ids: Vec<_> = rows(&cards).iter().map(|card| card["id"].clone()).collect();
    assert_eq!(ids, [Value::Null, json!(WEEKEND)]);
    let ordered = page(api, &format!("?view=saved&list={WEEKEND}")).await;
    assert_eq!(
        rows(&ordered["shelves"]["results"])
            .iter()
            .map(text)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([film.to_string().as_str(), artist])
    );
    assert_eq!(
        page(api, &format!("?view=saved&list={WEEKEND}&group=movies")).await["shelves"]["results"],
        json!([film])
    );
    assert!(rows(&page(api, "?view=saved").await["shelves"]["results"]).is_empty());
    sqlx::query("DELETE FROM item_credits WHERE credit_type='person' AND entity_id=$1")
        .bind(film)
        .execute(db)
        .await
        .unwrap();
    assert!(rows(&page(api, "?view=search&q=zoe%20smith").await["people"]).is_empty());
    (film, person)
}

async fn explore(count: i32, pg: Postgres) {
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let id = library(&service, "songs", "music", root).await;
    assets(&db, id, count).await;
    let credentials = service.account("listener", "songs").await;
    let server = service.start("serve").await;
    let guest = Api::public(&service, &server);
    guest.request(Method::GET, "/v1/browse", None, 401).await;
    let api = Api::login(&service, &server, &credentials).await;
    let remote = Api::login(&service, &server, &credentials).await;
    let (artist, album, track) = music(&api, &remote, &db, count).await;
    // The worker names new genres.
    let worker = service.start("worker").await;
    genre_counts(&api, &db, count).await;
    tempo_counts(&api, &db).await;
    worker.stop().await;
    let (film, person) = credits_and_progress(&service, &api, &db, root, &artist).await;
    for lib in ["songs", "films"] {
        service.cli(&["user", "revoke", "listener", lib]).await;
    }
    api.request(
        Method::PUT,
        &format!("/v1/items/{film}/continue"),
        Some(&json!({"hidden":true})),
        404,
    )
    .await;
    for query in [
        &format!("?view=saved&list={WEEKEND}"),
        "?view=shuffle&group=songs",
        "?view=search&q=Renamed",
    ] {
        assert!(rows(&page(&api, query).await["items"]).is_empty());
    }
    for query in [
        format!("?view=person&person={person}"),
        format!("?view=detail&id={album}"),
    ] {
        api.request(Method::GET, &format!("/v1/browse{query}"), None, 404)
            .await;
    }
    assert!(rows(&page(&api, "?view=search&q=zoe%20smith").await["people"]).is_empty());
    let denied = api
        .request(
            Method::POST,
            "/v1/browse/resolve",
            Some(&json!({"ids":[track]})),
            200,
        )
        .await;
    assert!(rows(&denied["items"]).is_empty());
    let home = page(&api, "").await;
    assert!(rows(&home["items"]).is_empty());
    assert_eq!(home["home"]["empty"], "no_grants");
    assert_eq!(home["home"]["hero"], json!([]));
    assert_eq!(home["shelves"]["featured"], json!([]));
    assert!(rows(&home["home"]["sections"]).is_empty());
    library(&service, "empty-shelf", "books", root).await;
    service
        .cli(&["user", "grant", "listener", "empty-shelf"])
        .await;
    let empty = page(&api, "").await;
    assert_eq!(empty["home"]["empty"], "no_titles");
    assert!(rows(&empty["home"]["sections"]).is_empty());
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_picks_of_the_day_follow_the_taste_of_today() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let folder = data.path().join("Music");
    std::fs::create_dir(&folder).unwrap();
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    service
        .json(&["library", "add", "Music", "music", folder.to_str().unwrap()])
        .await;
    // Ten artists of each time, because a shelf takes one of the first ten.
    // Each has four albums with a song and one of the time's five genres.
    sqlx::raw_sql(
        "CREATE TEMP TABLE made AS
         SELECT t||' '||a AS artist,t||' genre '||a%5 AS genre
         FROM unnest(ARRAY['Old','New']) t,generate_series(1,10) a;
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
         SELECT md5(artist)::uuid,l.id,artist,artist,artist,artist,'artist'
         FROM made,libraries l;
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
         SELECT md5(k.name)::uuid,l.id,k.name,k.name,k.name,k.name,'album',md5(artist)::uuid
         FROM made,libraries l,generate_series(1,4) n,LATERAL (SELECT artist||' album '||n) k(name);
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
         SELECT md5(k.name||' song')::uuid,l.id,k.name||' song','Song','song','Song','track',
             md5(k.name)::uuid
         FROM made,libraries l,generate_series(1,4) n,LATERAL (SELECT artist||' album '||n) k(name);
         INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
         SELECT 'detail',md5(artist)::uuid,'genre',0,genre FROM made",
    )
    .execute(&mut *db.acquire().await.unwrap())
    .await
    .unwrap();
    let viewer = service.account("viewer", "Music").await;
    sqlx::query(
        "INSERT INTO account_items(position,continue_hidden,updated_at,shelf_changed_at,position_unknown,of_song,account_id,entity_id,position_unit,play_count,last_played_at,
             finished)
         SELECT 0,false,now(),now(),false,false,a.id,e.id,'ms',CASE WHEN e.entity_key LIKE 'Old%' THEN 50 ELSE 5 END,
             now()-CASE WHEN e.entity_key LIKE 'Old%' THEN interval '3 years'
                 ELSE interval '2 days' END,true
         FROM accounts a,entities e WHERE a.username='viewer' AND e.kind='track'",
    )
    .execute(&db)
    .await
    .unwrap();
    // The other account has played the old ones alone, and lately.
    let other = service.account("other", "Music").await;
    sqlx::query(
        "INSERT INTO account_items(position,continue_hidden,updated_at,shelf_changed_at,position_unknown,of_song,account_id,entity_id,position_unit,play_count,last_played_at,
             finished)
         SELECT 0,false,now(),now(),false,false,a.id,e.id,'ms',5,now()-interval '2 days',true
         FROM accounts a,entities e
         WHERE a.username='other' AND e.kind='track' AND e.entity_key LIKE 'Old%'",
    )
    .execute(&db)
    .await
    .unwrap();
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &viewer).await;
    let others = Api::login(&service, &server, &other).await;
    // One request reads the albums of its account, and the next one its own.
    for _ in 0..2 {
        for (api, time) in [(&api, "New "), (&others, "Old ")] {
            let music = page(api, "?view=music").await;
            let artists: Vec<Uuid> =
                serde_json::from_value(music["shelves"]["sidebar_artists"].clone()).unwrap();
            let names: Vec<String> =
                sqlx::query_scalar("SELECT title FROM entities WHERE id=ANY($1)")
                    .bind(&artists)
                    .fetch_all(&db)
                    .await
                    .unwrap();
            assert_eq!(names.len(), 4, "{names:?}");
            assert!(names.iter().all(|name| name.starts_with(time)), "{names:?}");
        }
    }
    let home = page(&api, "").await;
    let titles: Vec<&str> = rows(&home["home"]["sections"])
        .iter()
        .map(|section| text(&section["title"]))
        .filter(|title| title.starts_with("More "))
        .collect();
    assert!(titles.len() >= 2, "{titles:?}");
    assert!(
        titles.iter().all(|title| title.contains("New ")),
        "{titles:?}"
    );
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn titles_come_before_their_count() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    // 400 songs, two of each title. Of each tenth title, one song is a copy of
    // the other, and only one of the two can match a format.
    sqlx::raw_sql(
        "INSERT INTO libraries(name,kind) VALUES ('Records','music');
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
           SELECT md5('Ann')::uuid,id,'Ann','Ann','Ann','Ann','artist' FROM libraries;
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id,year)
           SELECT md5('a'||a)::uuid,id,'a'||a,'a'||a,'a'||a,'a'||a,'album',md5('Ann')::uuid,1990+a
             FROM libraries,generate_series(0,9) a;
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id,added_at)
           SELECT md5('s'||n)::uuid,id,'s'||n,t,t,t,'track',md5('a'||n%10)::uuid,
             now()-n%7*interval '1 day'
             FROM libraries,generate_series(0,399) n
             CROSS JOIN LATERAL (SELECT 'song '||lpad((n/2)::text,3,'0') AS t) title;
         INSERT INTO entity_facets(facet,entity_id,codec)
           SELECT 'codec',md5('s'||n)::uuid,CASE WHEN n%40 IN (0,21) THEN 'mp3' ELSE 'flac' END
             FROM generate_series(0,399) n;
         INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
           SELECT 'detail',md5('a'||a)::uuid,'genre',0,'Zouk' FROM generate_series(0,7) a;
         INSERT INTO entity_copies(entity_id,group_id,library_id,kind)
           SELECT md5('s'||n)::uuid,md5('g'||n/2)::uuid,id,'track'
             FROM libraries,generate_series(0,399) n WHERE n/2%10=0;
         -- One library without songs, and one with fewer than a page.
         INSERT INTO libraries(name,kind) VALUES ('Films','movies'),('Singles','music');
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
           SELECT md5('Bob')::uuid,id,'Bob','Bob','Bob','Bob','artist' FROM libraries WHERE name='Singles';
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
           SELECT md5('b')::uuid,id,'b','b','b','b','album',md5('Bob')::uuid FROM libraries WHERE name='Singles';
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
           SELECT md5('t'||n)::uuid,l.id,'t'||n,t,t,t,'track',md5('b')::uuid FROM libraries l,generate_series(0,9) n
             CROSS JOIN LATERAL (SELECT 'song '||lpad((n*3)::text,3,'0')||'b' AS t) title
             WHERE l.name='Singles';
         INSERT INTO entity_facets(facet,entity_id,codec)
           SELECT 'codec',md5('t'||n)::uuid,'flac' FROM generate_series(0,9) n;",
    )
    .execute(&db)
    .await
    .unwrap();
    let listener = service.account("listener", "Records").await;
    for library in ["Films", "Singles"] {
        service.cli(&["user", "grant", "listener", library]).await;
    }
    sqlx::query(
        "INSERT INTO account_items(position,finished,continue_hidden,updated_at,shelf_changed_at,position_unknown,of_song,account_id,entity_id,position_unit,play_count)
         SELECT 0,false,false,now(),now(),false,false,a.id,md5('s'||n)::uuid,'ms',2 FROM accounts a,generate_series(0,399,9) n
         WHERE a.username='listener'",
    )
    .execute(&db)
    .await
    .unwrap();
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &listener).await;
    let mut walked = 0;
    for filters in [
        json!({"audio_codec":["flac"]}),
        json!({"audio_codec":["mp3"]}),
        json!({"audio_codec":["flac"],"played":false}),
        json!({"genre":["Zouk"],"year_from":1991}),
        json!({"played":true}),
    ] {
        for order in ["sort=title", "sort=title&order=desc", "sort=added"] {
            let path = |rest: &str| {
                let mut url = Url::parse(&format!(
                    "http://x/v1/browse?view=library&group=songs&{order}{rest}"
                ))
                .unwrap();
                url.query_pairs_mut()
                    .append_pair("filters", &filters.to_string());
                format!("{}?{}", url.path(), url.query().unwrap())
            };
            // Without `later`, the statement for the whole list answers.
            let whole = api.get(&path("&limit=60")).await;
            let expected = rows(&whole["shelves"]["results"]);
            assert_eq!(whole["totals_pending"], Value::Null);
            let first = api.get(&path("&limit=30&later=true")).await;
            assert_eq!(
                rows(&first["shelves"]["results"]),
                &expected[..30.min(expected.len())],
                "{filters} {order}"
            );
            if first["totals_pending"] == true {
                walked += 1;
                assert_eq!(first["next_offset"], 30);
                assert_eq!(first["total"], Value::Null);
                let second = api.get(&path("&limit=30&offset=30")).await;
                assert_eq!(
                    rows(&second["shelves"]["results"]),
                    &expected[30..],
                    "{filters} {order}"
                );
                assert_eq!(second["totals_pending"], Value::Null);
                let totals = api.get(&path("&limit=30&part=totals")).await;
                assert!(rows(&totals["items"]).is_empty());
                for field in ["total", "letters", "options"] {
                    assert_eq!(totals[field], whole[field], "{filters} {order} {field}");
                }
            } else {
                assert_eq!(first["total"], whole["total"]);
            }
        }
    }
    assert_eq!(walked, 9);
    // A whole group waits for its count too, but not when the page is all of it.
    let songs = page(&api, "?view=library&group=songs&limit=30&later=true").await;
    assert_eq!(songs["totals_pending"], true);
    let albums = page(&api, "?view=library&group=albums&limit=30&later=true").await;
    assert_eq!(albums["totals_pending"], Value::Null);
    assert_eq!(albums["total"], 11);
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn music_takes_several_filters_at_once() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    // Two artists with an album each. "Dawn" has two songs, "Dusk" one.
    sqlx::raw_sql(
        "INSERT INTO libraries(name,kind) VALUES ('Records','music');
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id,year)
           SELECT md5(k)::uuid,l.id,k,k,k,k,s.kind,md5(parent)::uuid,year FROM libraries l
           CROSS JOIN (VALUES
             ('Ann','artist',NULL,NULL::int),('Bob','artist',NULL,NULL),
             ('Dawn','album','Ann',1994),('Dusk','album','Bob',2003),
             ('one','track','Dawn',NULL),('two','track','Dawn',NULL),('three','track','Dusk',NULL)
           ) AS s(k,kind,parent,year);
         INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value) VALUES
           ('detail',md5('Dawn')::uuid,'genre',0,'Zouk'),('detail',md5('three')::uuid,'genre',0,'Ambient');
         INSERT INTO entity_facets(facet,entity_id,codec) VALUES
           ('codec',md5('one')::uuid,'flac'),('codec',md5('two')::uuid,'mp3'),('codec',md5('three')::uuid,'mp3'),
           ('codec',md5('Dawn')::uuid,'flac'),('codec',md5('Dawn')::uuid,'mp3'),('codec',md5('Dusk')::uuid,'mp3'),
           ('codec',md5('Ann')::uuid,'flac'),('codec',md5('Ann')::uuid,'mp3'),('codec',md5('Bob')::uuid,'mp3');",
    )
    .execute(&db)
    .await
    .unwrap();
    let listener = service.account("listener", "Records").await;
    sqlx::query(
        "INSERT INTO account_items(position,finished,continue_hidden,updated_at,shelf_changed_at,position_unknown,of_song,account_id,entity_id,position_unit,play_count)
         SELECT 0,false,false,now(),now(),false,false,id,md5('one')::uuid,'ms',2 FROM accounts WHERE username='listener'",
    )
    .execute(&db)
    .await
    .unwrap();
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &listener).await;
    let path = |group: &str, filters: Value| {
        let mut url = Url::parse("http://x/v1/browse?view=library&sort=title").unwrap();
        url.query_pairs_mut()
            .append_pair("group", group)
            .append_pair("filters", &filters.to_string());
        format!("{}?{}", url.path(), url.query().unwrap())
    };
    let titles = async |group: &str, filters: Value| -> Vec<String> {
        let found = api.get(&path(group, filters)).await;
        let names: Vec<String> = rows(&found["shelves"]["results"])
            .iter()
            .map(|id| {
                let item = rows(&found["items"]).iter().find(|item| item["id"] == *id);
                text(&item.unwrap()["title"]).to_owned()
            })
            .collect();
        assert_eq!(found["total"], names.len());
        names
    };
    for (group, filters, expected) in [
        (
            "songs",
            json!({"genre":["Zouk","Ambient"]}),
            vec!["one", "three", "two"],
        ),
        ("songs", json!({"genre":["Zouk"]}), vec!["one", "two"]),
        ("albums", json!({"genre":["Zouk","Ambient"]}), vec!["Dawn"]),
        (
            "songs",
            json!({"year_from":1990,"year_to":1999}),
            vec!["one", "two"],
        ),
        ("albums", json!({"decade":["2000"]}), vec!["Dusk"]),
        (
            "songs",
            json!({"audio_codec":["mp3"]}),
            vec!["three", "two"],
        ),
        ("albums", json!({"audio_codec":["flac"]}), vec!["Dawn"]),
        (
            "music",
            json!({"audio_codec":["flac","mp3"]}),
            vec!["Ann", "Bob"],
        ),
        ("songs", json!({"played":true}), vec!["one"]),
        ("songs", json!({"played":false}), vec!["three", "two"]),
        ("albums", json!({"played":true}), vec!["Dawn"]),
        ("music", json!({"played":false}), vec!["Bob"]),
        (
            "songs",
            json!({"genre":["Zouk"],"year":["1994"],"audio_codec":["mp3"],"played":false}),
            vec!["two"],
        ),
    ] {
        assert_eq!(
            titles(group, filters.clone()).await,
            expected,
            "{group} {filters}"
        );
    }
    // What does not count for the group is refused, not ignored.
    for (group, filters) in [
        ("music", json!({"year":["1994"]})),
        ("songs", json!({"resolution":["2160p"]})),
        ("albums", json!({"watched":["watched"]})),
        ("movies", json!({"played":true})),
    ] {
        api.request(Method::GET, &path(group, filters), None, 400)
            .await;
    }
    let codecs = page(&api, "?view=facets&group=songs&field=audio_codec").await;
    assert_eq!(
        codecs["values"],
        json!([{"id":"flac","label":"FLAC","count":1},{"id":"mp3","label":"MP3","count":2}])
    );

    // A song that an age limit hides is in no list and in no count.
    sqlx::query("UPDATE entities SET min_age=17 WHERE id=md5('three')::uuid")
        .execute(&db)
        .await
        .unwrap();
    let account: Uuid = sqlx::query_scalar("SELECT id FROM accounts WHERE username='listener'")
        .fetch_one(&db)
        .await
        .unwrap();
    let owner = service.create_account("owner", true).await;
    Api::login(&service, &server, &owner)
        .await
        .request(
            Method::PATCH,
            &format!("/v1/admin/users/{account}"),
            Some(&json!({"age":{"max_age":12,"show_unrated":true}})),
            204,
        )
        .await;
    assert_eq!(
        titles("songs", json!({"audio_codec":["mp3"]})).await,
        ["two"]
    );
    let codecs = page(&api, "?view=facets&group=songs&field=audio_codec").await;
    assert_eq!(
        codecs["values"],
        json!([{"id":"flac","label":"FLAC","count":1},{"id":"mp3","label":"MP3","count":1}])
    );
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn bounded_music_browse_and_private_catalog() {
    explore(600, Postgres::start().await).await;
}

#[tokio::test]
#[ignore = "requires Docker and 3 GiB of disposable PostgreSQL storage"]
async fn large_music_browse() {
    explore(400_000, Postgres::with_storage("3g").await).await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn generated_mixes_cannot_own_saved_song_exclusions() {
    let postgres = Postgres::start().await;
    let (_, db) = postgres.database("backend").await;
    sqlx::query(
        "WITH listener AS (
            INSERT INTO accounts(username,password_hash) VALUES ('listener','x') RETURNING id
         )
         INSERT INTO lists(origin,account_id,mix_key,kind,title,mix_description,made_at,expires_at,
                           renew_at,revision,turn,libraries,place,personal)
         SELECT 'mix',id,'daily','daily','Daily','Daily',now(),now(),now(),1,1,'{}',1,false FROM listener",
    )
    .execute(&db)
    .await
    .unwrap();

    // Only a saved list may own list_items through its ID. Otherwise the mix
    // could hide their songs in unlearned_songs and delete them on expiry.
    let error = sqlx::query("UPDATE lists SET id=uuidv7(),type='unlearned' WHERE origin='mix'")
        .execute(&db)
        .await
        .unwrap_err();
    assert!(error.as_database_error().unwrap().is_check_violation());
}
