//! An account with an age limit below 18 gets no explicit song, by any route.
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

/// One artist. `mixed` holds a clean song and an explicit one, `dirty` only
/// explicit ones.
async fn seed(db: &PgPool) {
    sqlx::raw_sql(
        r#"
        INSERT INTO entities(id,library_id,entity_key,kind,title,sort_title,display_title,search_terms,parent_id,duration_ms)
        SELECT md5(k)::uuid,l.id,k,x.kind,k,k,k,k,md5(above)::uuid,CASE WHEN x.kind='track' THEN 100000 END
        FROM (VALUES
            (1,'band','artist',NULL),(2,'mixed','album','band'),(3,'dirty','album','band'),
            (4,'cleansong','track','mixed'),(5,'filth one','track','mixed'),
            (6,'filth two','track','dirty'),(7,'filth three','track','dirty')
        ) x(n,k,kind,above) JOIN libraries l ON l.name='music' ORDER BY n;
        INSERT INTO entity_specs(kind,id) SELECT 'artist',id FROM entities WHERE kind='artist' ON CONFLICT DO NOTHING;
        INSERT INTO entity_specs(kind,id,primary_artist_id)
        SELECT 'album',id,parent_id FROM entities WHERE kind='album' ON CONFLICT DO NOTHING;
        INSERT INTO entity_specs(kind,id,disc_number,track_number)
        SELECT 'track',id,1,row_number() OVER () FROM entities WHERE kind='track' ON CONFLICT DO NOTHING;
        INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
        SELECT 'detail',id,'genre',0,'Jazz' FROM entities;
        INSERT INTO library_files(id,library_path_id,path,class,size_bytes,modified_at,content_stamp,duration_ms,probed_at,library_id)
        SELECT e.id,p.id,md5(e.entity_key)||'.flac','primary',123,now(),e.entity_key,100000,now(),e.library_id
        FROM entities e JOIN library_paths p ON p.library_id=e.library_id WHERE e.kind='track';
        INSERT INTO file_streams(file_id,kind,codec) SELECT id,'audio','flac' FROM entities WHERE kind='track';
        INSERT INTO entity_files(entity_id,file_id,part_number,library_id)
        SELECT id,id,1,library_id FROM entities WHERE kind='track';
        INSERT INTO config(key,value) VALUES ('subsonic_api','true'),('jellyfin_api','true');
        SELECT set_explicit(array_agg(id),array_agg(id) FILTER (WHERE title LIKE 'filth%'),'record')
        FROM entities WHERE kind='track';
        "#,
    )
    .execute(db)
    .await
    .unwrap();
}

async fn ages(db: &PgPool) -> Vec<(String, i16)> {
    sqlx::query_as("SELECT title,min_age FROM entities WHERE min_age>0 ORDER BY title")
        .fetch_all(db)
        .await
        .unwrap()
}

/// Every address of the API that needs no more than one ID.
async fn addresses(api: &Api<'_>, ids: &[Uuid]) -> Vec<String> {
    let (_, spec) = api.answer(Method::GET, "/openapi.json").await;
    let spec: Value = serde_json::from_slice(&spec).unwrap();
    let mut found = Vec::new();
    for (path, methods) in spec["paths"].as_object().unwrap() {
        let holes = path.matches('{').count();
        if methods["get"].is_null() || path.starts_with("/v1/admin/") || holes > 1 {
            continue;
        }
        match path.split_once('{') {
            None => found.push(path.clone()),
            Some((before, rest)) => {
                let after = rest.split_once('}').unwrap().1;
                found.extend(ids.iter().map(|id| format!("{before}{id}{after}")));
            }
        }
    }
    for view in [
        "home",
        "saved",
        "lists",
        "library&group=music",
        "dashboard&group=music",
        "library&group=albums",
        "library&group=songs",
        "library&group=songs&genre=Jazz",
        "shuffle&group=songs",
        "playlist&list=loved",
        "playlist&list=loved&sort=title",
        "playlist&list=loved&sort=artist",
        "playlist&list=loved&sort=year",
        "playlist&list=loved&sort=duration",
        "playlist&list=loved&sort=added",
        "search&q=filth",
        "search&q=dirty",
        "search&q=band",
    ] {
        found.push(format!("/v1/browse?view={view}"));
    }
    for id in ids {
        found.push(format!("/v1/browse?view=detail&id={id}"));
    }
    found
}

/// The addresses whose answer names an explicit song, and those that failed.
async fn sweep(api: &Api<'_>, paths: &[String], closed: &[Uuid]) -> (Vec<String>, Vec<String>) {
    let (mut named, mut failed) = (Vec::new(), Vec::new());
    for path in paths {
        let answer = tokio::time::timeout(Duration::from_secs(5), api.answer(Method::GET, path));
        // An event stream does not end.
        let Ok((status, body)) = answer.await else {
            continue;
        };
        let text = String::from_utf8_lossy(&body);
        if status >= 500 && !path.contains("lyrics") {
            failed.push(format!("{path} {status} {text}"));
        }
        // A search repeats what it was asked for.
        let by_name = !path.contains("q=") && (text.contains("filth") || text.contains("\"dirty"));
        if by_name || closed.iter().any(|id| text.contains(&id.to_string())) && status == 200 {
            named.push(path.clone());
        }
    }
    (named, failed)
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn no_route_names_an_explicit_song_to_a_child() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    // The sweep includes the public podcast chart and the lookup of its feeds.
    let directory = json!({
        "feed": {"entry": [{"id": {"attributes": {"im:id": "12"}}}]},
        "results": [{"collectionName": "dirty show", "collectionExplicitness": "explicit",
                     "feedUrl": "https://feeds.example.com/show"}]
    });
    service.setting("HEYA_TEST_PODCAST_DIRECTORY", directory.to_string());
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().to_str().unwrap();
    service
        .cli(&["library", "add", "music", "music", root])
        .await;
    let owner = service.create_account("owner", true).await;
    let grown = service.account("grown", "music").await;
    let child = service.account("child", "music").await;
    seed(&db).await;
    let explicit = |names: &[&str]| -> Vec<(String, i16)> {
        names.iter().map(|name| ((*name).to_owned(), 18)).collect()
    };
    let all = ["dirty", "filth one", "filth three", "filth two"];
    assert_eq!(ages(&db).await, explicit(&all));

    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner).await;
    let grown = Api::login(&service, &server, &grown).await;
    let young = Api::login(&service, &server, &child).await;
    let id = |name: &str| Uuid::from_bytes(md5(name));
    let closed: Vec<Uuid> = all.iter().map(|name| id(name)).collect();
    let open = [id("band"), id("mixed"), id("cleansong")];
    let chart = grown.get("/v1/podcasts/directory").await;
    assert_eq!(chart[0]["title"], "dirty show");
    // What the child did before it had a limit.
    let song = id("filth one");
    let account = young.get("/v1/sessions/current").await["id"].clone();
    let account = account.as_str().unwrap();
    for api in [&young, &grown] {
        let saved = api.get("/v1/profile/loved").await["revision"].clone();
        let body = json!({"revision":saved,"set":{song.to_string():true}});
        api.request(Method::PATCH, "/v1/profile/loved", Some(&body), 200)
            .await;
    }
    let made = json!({"name":"phone"});
    let made = young
        .request(Method::POST, "/v1/account/app-passwords", Some(&made), 201)
        .await;
    let key = made["password"].as_str().unwrap();

    let limit = json!({"age":{"max_age":16,"show_unrated":true}});
    let user = format!("/v1/admin/users/{account}");
    owner.request(Method::PATCH, &user, Some(&limit), 204).await;

    let paths = addresses(&young, &open).await;
    let (named, failed) = sweep(&grown, &paths, &closed).await;
    assert!(named.len() > 8, "the others get them: {named:?}");
    assert_eq!(failed, Vec::<String>::new());
    let (named, failed) = sweep(&young, &paths, &closed).await;
    assert_eq!(named, Vec::<String>::new());
    assert_eq!(failed, Vec::<String>::new());
    let mixed = young
        .get(&format!("/v1/browse?view=detail&id={}", id("mixed")))
        .await
        .to_string();
    assert!(mixed.contains("cleansong"));
    for id in &closed {
        let page = format!("/v1/browse?view=detail&id={id}");
        assert_eq!(young.send_status(Method::GET, &page, None).await, 404);
    }
    for file in &closed[1..] {
        let ticket = format!("/v1/files/{file}/ticket");
        assert_eq!(young.send_status(Method::POST, &ticket, None).await, 404);
        assert_ne!(grown.send_status(Method::POST, &ticket, None).await, 404);
    }

    // Music apps, with the key in the address and in the body, and with a name.
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let form = "application/x-www-form-urlencoded";
    for call in [
        format!("getAlbum?id={}", id("mixed")),
        format!("getArtist?id={}", id("band")),
        "getAlbumList2?type=newest".into(),
        "getRandomSongs?size=50".into(),
        "search3?query=filth".into(),
        "search3?query=".into(),
        "getSongsByGenre?genre=Jazz".into(),
        "getStarred2?x=1".into(),
    ] {
        let url = server.url(&format!("/rest/{call}&v=1.16.1&c=test&f=json"));
        let secret = format!("apiKey={key}");
        for request in [
            http.get(format!("{url}&{secret}")),
            http.get(format!("{url}&u=child&p={key}")),
            http.post(&url)
                .header("content-type", form)
                .body(secret.clone()),
        ] {
            let text = request.send().await.unwrap().text().await.unwrap();
            assert!(text.contains("\"ok\""), "{call} {text}");
            let bad = closed.iter().any(|id| text.contains(&id.to_string()));
            assert!(!bad && !text.contains("filth"), "{call} {text}");
        }
    }

    // Jellyfin's apps.
    let app = r#"MediaBrowser Client="Test", Device="Phone", DeviceId="p-1", Version="1""#;
    let entered = http
        .post(server.url("/Users/AuthenticateByName"))
        .header("authorization", app)
        .header("content-type", "application/json")
        .body(json!({"Username":"child","Pw":child["password"]}).to_string())
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let entered: Value = serde_json::from_str(&entered).unwrap();
    let token = entered["AccessToken"].as_str().unwrap();
    for query in [
        "Recursive=true&IncludeItemTypes=Audio".to_owned(),
        "Recursive=true&IncludeItemTypes=MusicAlbum".into(),
        "Recursive=true&SearchTerm=filth".into(),
        format!("ParentId={}", id("mixed")),
        format!("Ids={song}"),
    ] {
        let text = http
            .get(server.url(&format!("/Items?{query}")))
            .header("authorization", format!("{app}, Token=\"{token}\""))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(text.contains("\"Items\""), "{query} {text}");
        assert!(!text.contains("filth"), "{query} {text}");
    }

    // A clean song opens the album, and a song that moves keeps its mark.
    for (song, album) in [("cleansong", "dirty"), ("filth two", "mixed")] {
        sqlx::query("UPDATE entities SET parent_id=md5($2)::uuid WHERE id=md5($1)::uuid")
            .bind(song)
            .bind(album)
            .execute(&db)
            .await
            .unwrap();
    }
    let all = ["filth one", "filth three", "filth two", "mixed"];
    assert_eq!(ages(&db).await, explicit(&all));
    // Without the limit everything is there again.
    let none = json!({"age":{"max_age":null,"show_unrated":false}});
    owner.request(Method::PATCH, &user, Some(&none), 204).await;
    let saved = young
        .get("/v1/browse?view=library&group=songs")
        .await
        .to_string();
    assert!(saved.contains(&song.to_string()));
}

fn md5(text: &str) -> [u8; 16] {
    use md5::{Digest, Md5};
    Md5::digest(text.as_bytes()).into()
}

/// The round over all songs marks by the matched record and by the name, and
/// takes away a mark that neither of them has any more.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_round_marks_songs_by_record_and_by_name() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let explicit = Uuid::from_u128(1);
    // It calls the first record explicit when asked for it.
    let app = axum::Router::new().route(
        "/v1/catalog/explicit",
        axum::routing::post(async move |axum::Json(asked): axum::Json<Value>| {
            let known = asked["ids"].as_array().unwrap().contains(&json!(explicit));
            axum::Json(if known { vec![explicit] } else { Vec::new() })
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut service = Service::new(url);
    service.setting("HEYA_METADATA_URL", origin);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().to_str().unwrap();
    service
        .cli(&["library", "add", "music", "music", root])
        .await;
    seed(&db).await;
    // `filth two` has no record, and that of `filth three` is not certain.
    sqlx::raw_sql(
        "UPDATE entities SET title='clean [explicit]' WHERE title='cleansong';
         INSERT INTO entity_metadata(entity_id,kind,match_state,provider_entity_key,refreshed_at)
         SELECT md5(name)::uuid,'track',state,('00000000-0000-0000-0000-00000000000'||n)::uuid,now()
         FROM (VALUES ('filth one','ready',1),('cleansong','ready',2),('filth three','needs_review',1))
             v(name,state,n)
         ON CONFLICT(entity_id) DO UPDATE SET match_state=excluded.match_state,
             provider_entity_key=excluded.provider_entity_key,refreshed_at=now()",
    )
    .execute(&db)
    .await
    .unwrap();

    let worker = service.start("worker").await;
    super::support::eventually("the round is over", async || {
        let place: Option<String> =
            sqlx::query_scalar("SELECT value FROM config WHERE key='explicit_round'")
                .fetch_optional(&db)
                .await
                .unwrap();
        (place.as_deref() == Some("done")).then_some(())
    })
    .await;
    worker.stop().await;
    upstream.abort();
    let marked = ["clean [explicit]", "filth one", "mixed"].map(|name| (name.to_owned(), 18));
    assert_eq!(ages(&db).await, marked);
}
