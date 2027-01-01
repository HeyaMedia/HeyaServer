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
                     SELECT $1,l.id,$2,'track',$2,$2,$2,$2,100000,e.id FROM libraries l
                     JOIN entities e ON e.library_id=l.id AND e.kind='album' WHERE l.name=$3")
            .bind(id).bind(title).bind(library).execute(db).await.unwrap();
        sqlx::query("INSERT INTO entity_specs(kind,id,disc_number,track_number) VALUES ('track',$1,1,1) ON CONFLICT DO NOTHING")
            .bind(id).execute(db).await.unwrap();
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
    let body = response.text().await.unwrap();
    assert_eq!(status, want, "{body}");
    serde_json::from_str(&body).unwrap()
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
    let (public, search) = (format!("/v1{path}"), format!("/v1{path}/songs"));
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
    let csp = reply.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    assert!(
        csp.contains("default-src 'none'")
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
    let found = response_json(
        page(&format!("{search}?q=Lantern")).send().await.unwrap(),
        200,
    )
    .await;
    assert_eq!(found.as_array().unwrap().len(), 5);
    assert!(
        found
            .as_array()
            .unwrap()
            .iter()
            .any(|song| song["title"] == "Lantern <b>Bright</b>")
    );
    assert!(!found.to_string().contains(".flac"));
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
        http.post(server.url(&search))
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
        http.post(server.url(&search))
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
}
