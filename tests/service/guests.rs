use std::{path::Path, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Client, Method, Response, StatusCode, header};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

const HOST: &str = "/v1/account/guests";
const QUEUE: &str = "/v1/profile/queue/ops";

async fn seed(db: &PgPool, folder: &Path) -> Vec<Uuid> {
    let rows: Vec<(&str, &str, bool)> = vec![
        ("Lantern First", "Lanterns", true),
        ("Lantern Host", "Lanterns", true),
        ("Lantern Bright", "Lanterns", true),
        ("Lantern Blue", "Lanterns", true),
        ("Lantern Violet", "Lanterns", true),
        ("Lantern Explicit", "Lanterns", true),
        ("Lantern Missing", "Lanterns", false),
        ("Lantern Private", "Private shelf", true),
    ];
    sqlx::raw_sql(
        "INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title)
         SELECT id,'artist','artist','Finch and Co','Finch and Co','Finch and Co' FROM libraries;
         INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title,parent_id)
         SELECT library_id,'album','album','Soft Current','Soft Current','Soft Current',id
         FROM entities WHERE kind='artist';
         INSERT INTO entity_specs(kind,id) SELECT kind,id FROM entities WHERE kind='artist' ON CONFLICT DO NOTHING;
         INSERT INTO entity_specs(kind,id,primary_artist_id)
         SELECT kind,id,parent_id FROM entities WHERE kind='album' ON CONFLICT DO NOTHING;",
    ).execute(db).await.unwrap();
    let mut ids = Vec::new();
    for (number, (title, library, present)) in rows.into_iter().enumerate() {
        let title = if number == 2 {
            "Lantern <b>Bright</b>"
        } else {
            title
        };
        let id = Uuid::now_v7();
        let file = format!("song-{number}.flac");
        if present {
            std::fs::write(folder.join(&file), b"invented song fixture").unwrap();
        }
        sqlx::query("INSERT INTO entities(id,library_id,entity_key,kind,title,sort_title,display_title,search_terms,duration_ms,parent_id)
                     SELECT $1,l.id,$2,'track',$2,$2,$2,heya_search_fold($2||' Finch and Co Soft Current'),100000,e.id FROM libraries l
                     JOIN entities e ON e.library_id=l.id AND e.kind='album' WHERE l.name=$3")
            .bind(id).bind(title).bind(library).execute(db).await.unwrap();
        sqlx::query("INSERT INTO entity_specs(kind,id,disc_number,track_number) VALUES ('track',$1,1,1) ON CONFLICT DO NOTHING")
            .bind(id).execute(db).await.unwrap();
        sqlx::query("UPDATE entity_specs SET track_number=$2 WHERE kind='track' AND id=$1")
            .bind(id)
            .bind(number as i32 + 1)
            .execute(db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO library_files(id,library_path_id,path,class,size_bytes,modified_at,content_stamp,duration_ms,probed_at,library_id)
                     SELECT $1,p.id,$2,'primary',21,now(),$2,100000,now(),e.library_id
                     FROM entities e JOIN library_paths p ON p.library_id=e.library_id WHERE e.id=$1")
            .bind(id).bind(file).execute(db).await.unwrap();
        sqlx::query(
            "INSERT INTO entity_files(entity_id,file_id,part_number,library_id)
                     SELECT id,id,1,library_id FROM entities WHERE id=$1",
        )
        .bind(id)
        .execute(db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO file_streams(file_id,kind,codec) VALUES ($1,'audio','flac')")
            .bind(id)
            .execute(db)
            .await
            .unwrap();
        ids.push(id);
    }
    sqlx::query("SELECT set_explicit(ARRAY[$1],ARRAY[$1],'record')")
        .bind(ids[5])
        .execute(db)
        .await
        .unwrap();
    ids
}

async fn response_json(response: Response, want: u16) -> Value {
    let status = response.status().as_u16();
    assert!(
        response.headers()[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .contains("no-store")
    );
    let body = response.text().await.unwrap();
    assert_eq!(status, want, "{body}");
    serde_json::from_str(&body).unwrap()
}

async fn explore_catalog(
    db: &PgPool,
    server: &super::support::RunningService,
    http: &Client,
    public: &str,
    state: &Value,
    ids: &[Uuid],
) {
    let (main_artist, main_album): (Uuid, Uuid) = sqlx::query_as(
        "SELECT al.parent_id,al.id FROM entities t JOIN entities al ON al.id=t.parent_id WHERE t.id=$1",
    ).bind(ids[0]).fetch_one(db).await.unwrap();
    let (private_artist, private_album): (Uuid, Uuid) = sqlx::query_as(
        "SELECT al.parent_id,al.id FROM entities t JOIN entities al ON al.id=t.parent_id WHERE t.id=$1",
    ).bind(ids[7]).fetch_one(db).await.unwrap();
    assert_eq!(state["now"]["artist_id"], json!(main_artist));
    assert_eq!(state["now"]["album_id"], json!(main_album));
    assert_eq!(state["now"]["queued"], true);

    let many = sqlx::query_scalar::<_, Uuid>("INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title,min_age)
        SELECT library_id,'fixture-various','artist','Paper Orchestra','Paper Orchestra','Paper Orchestra',0
        FROM entities WHERE id=$1 RETURNING id").bind(main_artist).fetch_one(db).await.unwrap();
    let restricted_artist = sqlx::query_scalar::<_, Uuid>("INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title,min_age)
        SELECT library_id,'fixture-restricted','artist','Finch and Co Restricted','Finch and Co Restricted','Finch and Co Restricted',18
        FROM entities WHERE id=$1 RETURNING id").bind(main_artist).fetch_one(db).await.unwrap();
    sqlx::query("INSERT INTO entity_specs(kind,id) VALUES ('artist',$1) ON CONFLICT DO NOTHING")
        .bind(many)
        .execute(db)
        .await
        .unwrap();
    let mut albums = Vec::new();
    for (name, parent, year, age, release) in [
        ("Finch and Co Collection", many, 2025, 0, "compilation"),
        ("Finch and Co Bootleg", main_artist, 2024, 0, "album"),
        (
            "Finch and Co Restricted Album",
            main_artist,
            2026,
            18,
            "album",
        ),
    ] {
        let album = sqlx::query_scalar::<_, Uuid>("INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title,parent_id,year,min_age)
            SELECT library_id,$2,'album',$2,$2,$2,id,$3,$4 FROM entities WHERE id=$1 RETURNING id")
            .bind(parent).bind(name).bind(year).bind(age as i16).fetch_one(db).await.unwrap();
        sqlx::query(
            "INSERT INTO entity_specs(kind,id,release_type,primary_artist_id) VALUES ('album',$1,$2,$3)
            ON CONFLICT DO NOTHING",
        )
        .bind(album)
        .bind(release)
        .bind(parent)
        .execute(db)
        .await
        .unwrap();
        sqlx::query("UPDATE entity_specs SET release_type=$2 WHERE kind='album' AND id=$1")
            .bind(album)
            .bind(release)
            .execute(db)
            .await
            .unwrap();
        albums.push(album);
    }
    let appearance = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title,parent_id)
        SELECT library_id,'fixture-appearance','track','Paper Wings','Paper Wings','Paper Wings',id
        FROM entities WHERE id=$1 RETURNING id",
    )
    .bind(albums[0])
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO item_credits(entity_id,artist_id,credit_type,role) VALUES($1,$2,'artist','performer')")
        .bind(appearance).bind(main_artist).execute(db).await.unwrap();
    // Heya hides bootlegs that nobody has. This one is in the library, so guests see it.
    let bootleg = sqlx::query_scalar::<_, Uuid>("INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title,parent_id)
        SELECT library_id,'fixture-bootleg-track','track','Paper Wings live','Paper Wings live','Paper Wings live',id
        FROM entities WHERE id=$1 RETURNING id")
        .bind(albums[1]).fetch_one(db).await.unwrap();
    sqlx::query("INSERT INTO library_files(id,library_path_id,path,class,size_bytes,modified_at,content_stamp,library_id)
        SELECT $1,p.id,'fixture-bootleg.flac','primary',1,now(),'fixture-bootleg',t.library_id
        FROM entities t JOIN library_paths p ON p.library_id=t.library_id WHERE t.id=$1")
        .bind(bootleg).execute(db).await.unwrap();
    sqlx::query(
        "INSERT INTO entity_files(entity_id,file_id,part_number,library_id)
        SELECT id,id,1,library_id FROM entities WHERE id=$1",
    )
    .bind(bootleg)
    .execute(db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO file_details(file_id,key,value,ordinal) VALUES($1,'probe_music_tag_releasestatus','bootleg',0)")
        .bind(bootleg).execute(db).await.unwrap();
    sqlx::query("UPDATE entities SET search_terms=heya_search_fold(display_title) WHERE kind IN ('artist','album')")
        .execute(db).await.unwrap();
    let read = |tail: &str| http.get(server.url(&format!("{public}/{tail}")));
    let found = response_json(read("search?q=Finch%20and%20Co").send().await.unwrap(), 200).await;
    assert_eq!(found["artists"][0]["id"], json!(main_artist));
    assert!(!found.to_string().contains(&private_artist.to_string()));
    assert!(!found.to_string().contains(&restricted_artist.to_string()));
    assert!(found.to_string().contains(&albums[1].to_string()));
    assert!(!found.to_string().contains(&albums[2].to_string()));
    let start = response_json(read("start").send().await.unwrap(), 200).await;
    assert!(
        start["albums"]
            .as_array()
            .unwrap()
            .iter()
            .any(|album| album["id"] == json!(main_album))
    );
    assert!(!start.to_string().contains(&restricted_artist.to_string()));
    let artist = response_json(
        read(&format!("artists/{main_artist}"))
            .send()
            .await
            .unwrap(),
        200,
    )
    .await;
    let released = artist["albums"].as_array().unwrap();
    assert_eq!(released.len(), 3);
    assert_eq!(released[0]["id"], json!(albums[0]));
    assert_eq!(released[0]["release"], "appears_on");
    assert_eq!(released[0]["year"], 2025);
    assert_eq!(released[0]["songs"], 1);
    assert_eq!(released[1]["id"], json!(albums[1]));
    assert_eq!(released[2]["songs"], 6);
    let album = response_json(
        read(&format!("albums/{main_album}")).send().await.unwrap(),
        200,
    )
    .await;
    assert_eq!(album["album"]["artist_id"], json!(main_artist));
    assert_eq!(album["songs"][0]["id"], json!(ids[0]));
    assert_eq!(album["songs"][0]["duration_ms"], 100000);
    assert!(!album.to_string().contains(&ids[5].to_string()));
    for (kind, id) in [
        ("artists", private_artist),
        ("artists", restricted_artist),
        ("albums", private_album),
        ("albums", albums[2]),
        ("preview", ids[5]),
        ("preview", ids[7]),
    ] {
        assert_eq!(
            read(&format!("{kind}/{id}")).send().await.unwrap().status(),
            404
        );
        assert_eq!(
            read(&format!("artwork/{id}"))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
    }
}

async fn play_activity(db: &PgPool) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM play_events),
        (SELECT count(*) FROM account_items WHERE position IS NOT NULL)",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

async fn preview(
    db: &PgPool,
    folder: &Path,
    http: &Client,
    server: &super::support::RunningService,
    public: &str,
    item: Uuid,
) {
    use server::library::volume::{Purpose, for_path};
    let path = Path::new("song-2.flac");
    // Synthetic noise, written directly to a disposable library. No speakers are used.
    let generated = std::process::Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "anoisesrc=r=44100:d=300:a=0.1:seed=177",
            "-c:a",
            "flac",
        ])
        .arg(folder.join(path))
        .status()
        .unwrap();
    assert!(generated.success());
    let root: Uuid = sqlx::query_scalar("SELECT library_path_id FROM library_files WHERE id=$1")
        .bind(item)
        .fetch_one(db)
        .await
        .unwrap();
    let volume = for_path(db, root, Purpose::Scan).await.unwrap();
    let info = volume.stat(path).await.unwrap();
    let stamp = volume.stamp(path, &info);
    sqlx::query(
        "UPDATE library_files SET content_stamp=$2,size_bytes=$3,duration_ms=300000 WHERE id=$1",
    )
    .bind(item)
    .bind(stamp)
    .bind(info.size as i64)
    .execute(db)
    .await
    .unwrap();
    let url = server.url(&format!("{public}/preview/{item}"));
    let cold = std::time::Instant::now();
    let clip = http.get(&url).send().await.unwrap();
    assert_eq!(clip.status(), 200, "{}", clip.status());
    assert_eq!(clip.headers()[header::CONTENT_TYPE], "audio/mpeg");
    assert_eq!(clip.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(clip.headers()[header::CACHE_CONTROL], "private, no-store");
    let bytes = clip.bytes().await.unwrap();
    let cold = cold.elapsed();
    assert!(!bytes.is_empty() && bytes.len() < 500_000);
    let warm = std::time::Instant::now();
    let partial = http
        .get(&url)
        .header(header::RANGE, "bytes=0-63")
        .send()
        .await
        .unwrap();
    assert_eq!(partial.status(), 206);
    assert_eq!(
        partial.headers()[header::CONTENT_RANGE].to_str().unwrap(),
        format!("bytes 0-63/{}", bytes.len())
    );
    assert_eq!(partial.bytes().await.unwrap(), bytes.slice(..64));
    eprintln!(
        "Preview ready for a 5-minute FLAC: cold {cold:?}, warm range {:?}",
        warm.elapsed()
    );
    let suffix = http
        .get(&url)
        .header(header::RANGE, "bytes=-16")
        .send()
        .await
        .unwrap();
    assert_eq!(suffix.status(), 206);
    assert_eq!(
        suffix.bytes().await.unwrap(),
        bytes.slice(bytes.len() - 16..)
    );
    let invalid = http
        .get(&url)
        .header(header::RANGE, "bytes=1000000-")
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 416);
    assert_eq!(
        invalid.headers()[header::CONTENT_RANGE].to_str().unwrap(),
        format!("bytes */{}", bytes.len())
    );
    let clip_file = folder.join("preview.mp3");
    std::fs::write(&clip_file, &bytes).unwrap();
    let output = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(clip_file)
        .output()
        .unwrap();
    assert!(output.status.success());
    let seconds: f64 = std::str::from_utf8(&output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!((29.0..=30.0).contains(&seconds), "{seconds}");
}

async fn cookie(response: Response) -> (String, Value) {
    let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
    assert!(cookie.contains("; HttpOnly; SameSite=Strict"));
    assert!(cookie.contains("Path=/v1/guest/"));
    let cookie = cookie.split(';').next().unwrap().to_owned();
    (cookie, response_json(response, 200).await)
}

async fn event(socket: &mut reqwest::Upgraded, kind: &str) {
    use tokio::io::AsyncReadExt;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let head = socket.read_u16().await.unwrap();
            let size = match head & 0x7f {
                126 => socket.read_u16().await.unwrap() as usize,
                127 => socket.read_u64().await.unwrap() as usize,
                size => size as usize,
            };
            let mut frame = vec![0; size];
            socket.read_exact(&mut frame).await.unwrap();
            if head >> 8 == 0x81 {
                let event: Value = serde_json::from_slice(&frame).unwrap();
                if event["type"] == kind {
                    return;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {kind} event"));
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn guests_add_only_permitted_music_and_the_host_follows_the_queue() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let private = tempfile::tempdir().unwrap();
    for (name, dir) in [("Lanterns", root.path()), ("Private shelf", private.path())] {
        service
            .cli(&["library", "add", name, "music", dir.to_str().unwrap()])
            .await;
    }
    let host = service.account("lantern-host", "Lanterns").await;
    let editor = service.create_account("lantern-editor", true).await;
    let ids = seed(&db, root.path()).await;
    std::fs::rename(
        root.path().join("song-7.flac"),
        private.path().join("song-7.flac"),
    )
    .unwrap();
    sqlx::query("UPDATE accounts SET max_age=16,show_unrated=true WHERE username='lantern-host'")
        .execute(&db)
        .await
        .unwrap();

    let server = service.start("serve").await;
    let host = Api::login(&service, &server, &host).await;
    let editor = Api::login(&service, &server, &editor).await;
    let http = Client::builder().no_proxy().build().unwrap();
    let origin = server.url("/").trim_end_matches('/').to_owned();
    let page = |path: &str| http.get(server.url(path));

    assert_eq!(host.get(HOST).await, json!({"open":false}));
    assert_eq!(
        page(HOST).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let opened = host.request(Method::PUT, HOST, Some(&json!({})), 200).await;
    assert_eq!(opened["songs_each"], 5);
    assert_eq!(opened["open"], true);
    let path = opened["path"].as_str().unwrap();
    assert_eq!(path.strip_prefix("/guest/").unwrap().len(), 64);
    let public = format!("/v1{path}");
    let search = format!("{public}/search");
    let songs = format!("{public}/songs");
    let end = chrono::DateTime::parse_from_rfc3339(opened["ends_at"].as_str().unwrap()).unwrap();
    assert!((11..=12).contains(&end.signed_duration_since(chrono::Utc::now()).num_hours()));
    let name = "<img src=x onerror=alert(1)>";
    let settings = host
        .request(
            Method::PUT,
            HOST,
            Some(&json!({"songs_each":1,"name":name})),
            200,
        )
        .await;
    assert_eq!(settings["path"], path);
    assert_eq!(host.get(HOST).await["path"], path);
    host.request(Method::PUT, HOST, Some(&json!({"songs_each":21})), 400)
        .await;
    let missing = format!("/v1/guest/{}", "0".repeat(64));
    let wrong = response_json(page(&missing).send().await.unwrap(), 404).await;
    assert_eq!(
        response_json(page("/v1/guest/no").send().await.unwrap(), 404).await,
        wrong
    );

    host.request(
        Method::POST,
        QUEUE,
        Some(&json!({
            "op_id": Uuid::now_v7(), "op":"replace", "items":[ids[0],ids[1]], "index":0,
            "expected_revision":host.get("/v1/profile/queue").await["revision"],
        })),
        200,
    )
    .await;
    let upgraded = http
        .get(server.url("/v1/events/ws"))
        .bearer_auth(host.session_token())
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header("sec-websocket-version", "13")
        .header(
            "sec-websocket-key",
            STANDARD.encode(Uuid::new_v4().as_bytes()),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(upgraded.status(), 101);
    let mut live = upgraded.upgrade().await.unwrap();
    event(&mut live, "profile").await;
    let reply = page(path)
        .header(header::ACCEPT_LANGUAGE, "da,en;q=0.8")
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.headers()[header::CACHE_CONTROL], "no-store");
    let csp = reply.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    assert!(
        csp.contains("default-src 'none'")
            && csp.contains("media-src 'self'")
            && csp.contains("frame-ancestors 'none'")
            && !csp.contains("unsafe-inline")
    );
    let html = reply.text().await.unwrap();
    assert!(
        html.contains("lang=\"da\"") && html.contains("textContent") && !html.contains("innerHTML")
    );
    assert!(!html.contains(name));
    let (a, state) = cookie(page(&public).send().await.unwrap()).await;
    let (b, _) = cookie(page(&public).send().await.unwrap()).await;
    assert_ne!(a, b);
    assert_eq!(state["name"], name);
    assert_eq!(state["now"]["id"], json!(ids[0]));
    assert_eq!(state["songs_left"], 1);
    // A song without its file stays in the results only until the storage has answered for it.
    // The five others never leave them, however slow the storage is.
    let mut tries = 0;
    let found = loop {
        let found = response_json(
            page(&format!("{search}?q=Lantern")).send().await.unwrap(),
            200,
        )
        .await;
        let songs = found["songs"].as_array().unwrap().len();
        assert!((5..=6).contains(&songs), "{songs} songs");
        if songs == 5 {
            break found;
        }
        tries += 1;
        assert!(tries < 40, "the song without its file stays");
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let found = &found["songs"];
    assert!(
        found
            .as_array()
            .unwrap()
            .iter()
            .any(|song| song["title"] == "Lantern <b>Bright</b>")
    );
    assert!(!found.to_string().contains(".flac"));
    let combined = page(&format!("{search}?q=Bright%20F%C3%ADnch"))
        .send()
        .await
        .unwrap();
    let combined = response_json(combined, 200).await;
    assert_eq!(combined["songs"].as_array().unwrap().len(), 1);
    assert_eq!(combined["songs"][0]["id"], json!(ids[2]));
    assert_eq!(page(&songs).send().await.unwrap().status(), 405);
    explore_catalog(&db, &server, &http, &public, &state, &ids).await;
    let before = host.get("/v1/profile/queue").await;
    let old_activity = play_activity(&db).await;
    preview(&db, root.path(), &http, &server, &public, ids[2]).await;
    assert_eq!(host.get("/v1/profile/queue").await, before);
    assert_eq!(play_activity(&db).await, old_activity);

    let mut cover = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
        350,
        350,
        image::Rgb([80, 90, 100]),
    ))
    .write_to(&mut cover, image::ImageFormat::Png)
    .unwrap();
    let upload = http
        .post(server.url(&format!(
            "/v1/admin/metadata/{}/artwork/poster/upload",
            ids[2]
        )))
        .bearer_auth(editor.session_token())
        .body(cover.into_inner())
        .send()
        .await
        .unwrap();
    assert_eq!(upload.status(), 204);
    let art = page(&format!("{public}/artwork/{}", ids[2]))
        .send()
        .await
        .unwrap();
    assert_eq!(art.status(), 200);
    assert_eq!(
        art.headers()[header::CACHE_CONTROL],
        "private, max-age=86400"
    );
    assert!(
        art.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("image/")
    );
    assert!(!art.bytes().await.unwrap().is_empty());

    let mut limited = false;
    for _ in 0..75 {
        let answer = page(&search).send().await.unwrap();
        if answer.status() == StatusCode::TOO_MANY_REQUESTS {
            assert_eq!(answer.headers()[header::RETRY_AFTER], "1");
            assert_eq!(
                response_json(answer, 429).await["code"],
                "too_many_requests"
            );
            limited = true;
            break;
        }
        assert_eq!(answer.status(), StatusCode::OK);
    }
    assert!(limited, "search has its own limit");
    assert_eq!(
        response_json(page(&public).send().await.unwrap(), 200).await["name"],
        name
    );
    assert_eq!(
        page(&format!("{public}/artwork/{}", ids[2]))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    for hidden in &ids[5..] {
        assert!(
            !found
                .as_array()
                .unwrap()
                .iter()
                .any(|song| song["id"] == json!(hidden))
        );
        assert_eq!(
            page(&format!("{public}/artwork/{hidden}"))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
    }
    let add = |cookie: &str, from: &str, item: Uuid, by: &str| {
        http.post(server.url(&songs))
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, from)
            .json(&json!({"item_id":item,"by":by}))
    };
    assert_eq!(
        add(&a, "https://elsewhere.test", ids[2], "Gus")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        add("", &origin, ids[2], "Gus")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        http.post(server.url(&songs))
            .header(header::COOKIE, &a)
            .header(header::ORIGIN, &origin)
            .form(&[("item_id", ids[2].to_string())])
            .send()
            .await
            .unwrap()
            .status(),
        415
    );
    for hidden in &ids[5..] {
        assert_eq!(
            add(&a, &origin, *hidden, "Gus")
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
    }
    assert_eq!(
        add(&a, &origin, ids[2], "  <b>Kit</b>\n ")
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    event(&mut live, "queue").await;
    let state = response_json(
        page(&public)
            .header(header::COOKIE, &a)
            .send()
            .await
            .unwrap(),
        200,
    )
    .await;
    assert_eq!(state["songs_left"], 0);
    assert_eq!(state["next"][0]["by"], "<b>Kit</b>");
    assert_eq!(state["next"][1]["id"], json!(ids[1]));
    assert_eq!(
        add(&b, &origin, ids[2], "Nell")
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        add(&a, &origin, ids[3], "Kit")
            .send()
            .await
            .unwrap()
            .status(),
        429
    );
    assert_eq!(
        add(&b, &origin, ids[3], "").send().await.unwrap().status(),
        204
    );
    let state = response_json(
        page(&public)
            .header(header::COOKIE, &b)
            .send()
            .await
            .unwrap(),
        200,
    )
    .await;
    assert_eq!(
        state["next"]
            .as_array()
            .unwrap()
            .iter()
            .map(|song| song["id"].clone())
            .collect::<Vec<_>>(),
        vec![json!(ids[2]), json!(ids[3]), json!(ids[1])]
    );
    assert_eq!(state["next"][1].get("by"), Some(&Value::Null));
    assert!(state["next"][2].get("by").is_none());
    assert_eq!(host.get(HOST).await["added"][0]["item_id"], json!(ids[3]));
    host.request(
        Method::POST,
        QUEUE,
        Some(&json!({"op_id":Uuid::now_v7(),"op":"select","item":ids[2]})),
        200,
    )
    .await;
    let state = response_json(
        page(&public)
            .header(header::COOKIE, &a)
            .send()
            .await
            .unwrap(),
        200,
    )
    .await;
    assert_eq!(state["songs_left"], 1);
    assert_eq!(
        add(&a, &origin, ids[4], "Kit")
            .send()
            .await
            .unwrap()
            .status(),
        204
    );

    host.request(Method::DELETE, HOST, None, 204).await;
    assert_eq!(host.get(HOST).await, json!({"open":false}));
    let clip = format!("{public}/preview/{}", ids[2]);
    assert_eq!(
        page(&clip)
            .header(header::RANGE, "bytes=0-1")
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    let mut limited_preview = false;
    for _ in 0..110 {
        let answer = page(&clip).send().await.unwrap();
        if answer.status() == StatusCode::TOO_MANY_REQUESTS {
            assert_eq!(answer.headers()[header::RETRY_AFTER], "1");
            limited_preview = true;
            break;
        }
        assert_eq!(answer.status(), StatusCode::NOT_FOUND);
    }
    assert!(limited_preview);
    assert_eq!(
        response_json(page(&public).send().await.unwrap(), 404).await,
        wrong
    );
    assert_eq!(
        add(&a, &origin, ids[4], "Kit")
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(page(path).send().await.unwrap().status(), 404);
    let reopened = host.request(Method::PUT, HOST, Some(&json!({})), 200).await;
    assert_ne!(reopened["path"], path);
    let expired = format!("/v1{}", reopened["path"].as_str().unwrap());
    sqlx::query("UPDATE config SET value=jsonb_set(value::jsonb,'{ends_at}',to_jsonb(now()-interval '1 second'))::text WHERE key='guest_party'")
        .execute(&db).await.unwrap();
    assert_eq!(
        response_json(page(&expired).send().await.unwrap(), 404).await,
        wrong
    );
    assert_eq!(host.get(HOST).await, json!({"open":false}));

    let mut limited_page = None;
    for _ in 0..200 {
        let answer = page("/guest/wrong").send().await.unwrap();
        if answer.status() == StatusCode::TOO_MANY_REQUESTS {
            limited_page = Some(answer);
            break;
        }
        assert_eq!(answer.status(), StatusCode::NOT_FOUND);
    }
    let answer = limited_page.expect("guest page requests have a limit");
    assert_eq!(answer.headers()[header::RETRY_AFTER], "1");
    assert_eq!(answer.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(answer.text().await.unwrap(), "Wait a moment and try again.");
}
