use std::{
    fs,
    io::{Cursor, Read},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use reqwest::Method;
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::process::Command;

use super::support::{Api, Postgres, Service};

const KEY: &str = "invented-key-0123456789";
const PASSWORD: &str = "invented-password-987";
const NAME: &str = "invented-name-456";

/// What the invented OpenSubtitles was asked, and what it does next.
#[derive(Default)]
struct Told {
    base: String,
    logins: Vec<Value>,
    searches: Vec<HashMap<String, String>>,
    downloads: Vec<i64>,
    /// The status of the next downloads, if not 200.
    refuse: Option<StatusCode>,
    /// Where the next link leads, if not to a subtitle.
    link: Option<String>,
}
type Shared = Arc<Mutex<Told>>;

fn has_key(headers: &HeaderMap) -> bool {
    headers.get("api-key").is_some_and(|key| key == KEY)
}

fn signed(headers: &HeaderMap) -> bool {
    has_key(headers)
        && headers
            .get("authorization")
            .is_some_and(|token| token == "Bearer invented-token")
}

async fn login(
    State(told): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let known = has_key(&headers) && body["password"] == PASSWORD && body["username"] == NAME;
    told.lock().unwrap().logins.push(body);
    if !known {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"token": "invented-token", "base_url": "api.opensubtitles.com"})).into_response()
}

async fn search(
    State(told): State<Shared>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !signed(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let language = query["languages"].clone();
    told.lock().unwrap().searches.push(query);
    let row = |file: i64| {
        json!({"attributes": {"language": language, "hearing_impaired": false,
            "foreign_parts_only": false, "release": format!("Film.{file}"),
            "moviehash_match": false, "from_trusted": true, "download_count": 100 - file,
            "files": [{"file_id": file}],
            "feature_details": {"feature_type": "Movie", "tmdb_id": 77}}})
    };
    Json(json!({"data": [row(1), row(2), row(3)]})).into_response()
}

async fn download(
    State(told): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !signed(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut told = told.lock().unwrap();
    let file = body["file_id"].as_i64().unwrap();
    told.downloads.push(file);
    if let Some(status) = told.refuse {
        return status.into_response();
    }
    let link = told
        .link
        .clone()
        .unwrap_or_else(|| format!("{}/files/{file}", told.base));
    Json(json!({"link": link, "remaining": 40, "reset_time": "6 hours and 12 minutes"}))
        .into_response()
}

async fn file(headers: HeaderMap) -> Response {
    // The link works by itself, so nothing of the account may come along.
    if headers.contains_key("api-key") || headers.contains_key("authorization") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    "1\n00:00:00,500 --> 00:00:01,500\nHello there\n".into_response()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn subtitles_from_opensubtitles() {
    let told = Shared::default();
    let app = Router::new()
        .route("/login", post(login))
        .route("/subtitles", get(search))
        .route("/download", post(download))
        .route("/files/{id}", get(file))
        .route(
            "/infos/user",
            get(async |headers: HeaderMap| match signed(&headers) {
                true => Json(json!({"data": {"remaining_downloads": 41}})).into_response(),
                false => StatusCode::UNAUTHORIZED.into_response(),
            }),
        )
        .with_state(told.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    told.lock().unwrap().base = base.clone();
    let services = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_TEST_OPENSUBTITLES_URL", base);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("Secret Film (2001)");
    fs::create_dir_all(&folder).unwrap();
    let done = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=10",
        ])
        .args(["-t", "3", "-c:v", "mpeg4"])
        .arg(folder.join("Secret Film (2001).mkv"))
        .status()
        .await
        .unwrap();
    assert!(done.success());
    let path = root.path().to_str().unwrap();
    service
        .cli(&["library", "add", "films", "movies", path])
        .await;
    service.cli(&["library", "scan", "films"]).await;
    let owner = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "films"]).await;
    let viewer = service.account("viewer", "films").await;
    let stranger = service.create_account("stranger", false).await;
    sqlx::query(
        "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
         SELECT 'detail',id,'tmdb',0,'77' FROM entities WHERE kind='movie'
         ON CONFLICT DO NOTHING",
    )
    .execute(&db)
    .await
    .unwrap();
    let running = service.start("serve").await;
    let owner = Api::login(&service, &running, &owner).await;
    let viewer = Api::login(&service, &running, &viewer).await;
    let stranger = Api::login(&service, &running, &stranger).await;
    let id: String = sqlx::query_scalar("SELECT id::text FROM entities WHERE kind='movie'")
        .fetch_one(&db)
        .await
        .unwrap();
    let lookup = format!("/v1/items/{id}/subtitles");
    let settings = "/v1/admin/subtitles";
    let status = json!({"action": "status"});
    let find = |language: &str| {
        json!({"action": "search", "language": language, "hearing_impaired": false,
            "forced": false})
    };
    let ask = async |api: &Api<'_>, body: &Value| {
        // Heya leaves a second between two questions to the service.
        tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
        api.request(Method::POST, &lookup, Some(body), 200).await
    };
    let get_it = |matches: &Value, at: usize| json!({"action": "acquire", "choice": matches["candidates"][at]["choice"]});
    let used = async || {
        sqlx::query_scalar::<_, i64>(
            "SELECT coalesce(sum(downloads),0)::bigint FROM usage_buckets WHERE unit='downloads'",
        )
        .fetch_one(&db)
        .await
        .unwrap()
    };
    let downloads = || told.lock().unwrap().downloads.len();

    // Without an account nobody is asked.
    let off = ask(&viewer, &status).await;
    assert_eq!(
        off,
        json!({"state": "disabled", "reason": "not_configured"})
    );
    let account = |password: &str| json!({"api_key": KEY, "username": NAME, "password": password});
    viewer
        .request(Method::PUT, settings, Some(&account(PASSWORD)), 403)
        .await;
    let no_password = account("");
    owner
        .request(Method::PUT, settings, Some(&no_password), 400)
        .await;

    // A wrong password stops the lookup, and only until there is another one.
    owner
        .request(Method::PUT, settings, Some(&account("wrong-one")), 200)
        .await;
    let refused = ask(&viewer, &find("eng")).await;
    assert_eq!(refused["reason"], "credentials_rejected");
    ask(&viewer, &find("eng")).await;
    assert_eq!(told.lock().unwrap().logins.len(), 1);
    // An administrator may still check it, once in a minute.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    for _ in 0..2 {
        let checked = owner.get("/v1/admin/subtitles/account").await;
        assert_eq!(checked["error"], "credentials_rejected", "{checked}");
        assert_eq!(told.lock().unwrap().logins.len(), 2);
    }
    let stored = owner
        .request(Method::PUT, settings, Some(&account(PASSWORD)), 200)
        .await;
    assert_eq!(
        stored,
        json!({"configured": true, "downloads_per_account_and_day": 5})
    );
    assert_eq!(ask(&viewer, &status).await["state"], "ready");
    let checked = owner.get("/v1/admin/subtitles/account").await;
    assert_eq!(
        (&checked["working"], &checked["downloads_left"]),
        (&json!(true), &json!(41))
    );

    // Who may not see the film learns nothing and costs nothing.
    let hidden = stranger
        .request(Method::POST, &lookup, Some(&find("eng")), 404)
        .await;
    assert_eq!(hidden["code"], "not_found");
    assert!(told.lock().unwrap().searches.is_empty());

    let matches = ask(&viewer, &find("eng")).await;
    assert_eq!(matches["candidates"].as_array().unwrap().len(), 3);
    {
        let told = told.lock().unwrap();
        let query = &told.searches[0];
        assert_eq!((&*query["tmdb_id"], &*query["languages"]), ("77", "en"));
        assert!(!format!("{query:?}").contains("Secret"));
    }
    let done = ask(&viewer, &get_it(&matches, 0)).await;
    assert_eq!(
        (&done["state"], &done["remaining"]),
        (&json!("acquired"), &json!(40))
    );
    assert_eq!((downloads(), used().await), (1, 1));
    let listed = viewer.get(&lookup).await;
    assert_eq!(listed["subtitles"][0]["downloaded"]["id"], done["subtitle"]);

    // The same one again is there already, for everybody.
    let matches = ask(&owner, &find("eng")).await;
    let again = ask(&owner, &get_it(&matches, 0)).await;
    assert_eq!(again["subtitle"], done["subtitle"]);
    assert_eq!((downloads(), used().await), (1, 1));

    // A refusal gives the download back. A lost answer does not.
    told.lock().unwrap().refuse = Some(StatusCode::BAD_REQUEST);
    let matches = ask(&viewer, &find("eng")).await;
    ask(&viewer, &get_it(&matches, 1)).await;
    assert_eq!((downloads(), used().await), (2, 1));
    told.lock().unwrap().refuse = Some(StatusCode::BAD_GATEWAY);
    let matches = ask(&viewer, &find("eng")).await;
    ask(&viewer, &get_it(&matches, 1)).await;
    assert_eq!((downloads(), used().await), (3, 2));
    // A link to elsewhere is not followed.
    {
        let mut told = told.lock().unwrap();
        told.refuse = None;
        told.link = Some("https://example.org/files/2".into());
    }
    let matches = ask(&viewer, &find("eng")).await;
    let wrong = ask(&viewer, &get_it(&matches, 1)).await;
    assert_eq!(wrong["reason"], "invalid_subtitle");
    told.lock().unwrap().link = None;
    assert_eq!(used().await, 3);

    // No share at all is not a matter of waiting.
    let nothing = json!({"downloads_per_account_and_day": 0});
    owner
        .request(Method::PATCH, settings, Some(&nothing), 200)
        .await;
    assert_eq!(ask(&viewer, &status).await["reason"], "not_allowed");

    // The share of an account. Others have their own.
    let share = json!({"downloads_per_account_and_day": 3});
    owner
        .request(Method::PATCH, settings, Some(&share), 200)
        .await;
    let matches = ask(&viewer, &find("eng")).await;
    let full = ask(&viewer, &get_it(&matches, 1)).await;
    assert_eq!(
        (&full["state"], &full["share"], &full["quota"]),
        (&json!("limited"), &json!(true), &json!(false))
    );
    assert!(full["retry_seconds"].as_u64().unwrap() <= 86_400);
    let before = downloads();
    let matches = ask(&owner, &find("eng")).await;
    let done = ask(&owner, &get_it(&matches, 1)).await;
    assert_eq!(done["state"], "acquired", "{done}");
    assert_eq!((downloads(), used().await), (before + 1, 4));

    // The right counts at once, also for who is signed in.
    let viewer_id: String =
        sqlx::query_scalar("SELECT id::text FROM accounts WHERE username='viewer'")
            .fetch_one(&db)
            .await
            .unwrap();
    let may = json!({"permissions": {"may_download": true, "may_edit_metadata": false,
        "may_see_activity": false, "may_translate": true, "may_fetch_subtitles": false}});
    let user = format!("/v1/admin/users/{viewer_id}");
    owner.request(Method::PATCH, &user, Some(&may), 204).await;
    let refused = ask(&viewer, &find("eng")).await;
    assert_eq!(
        refused,
        json!({"state": "disabled", "reason": "not_allowed"})
    );

    // None of the three values is told anywhere.
    let bundle = owner.media("/v1/admin/support-bundle").await;
    let mut bundle = zip::ZipArchive::new(Cursor::new(bundle)).unwrap();
    let mut told_there = String::new();
    for at in 0..bundle.len() {
        let mut bytes = Vec::new();
        bundle
            .by_index(at)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        told_there.push_str(&String::from_utf8_lossy(&bytes));
    }
    assert!(told_there.contains("subtitle_downloads_day"));
    let kept: Vec<String> = sqlx::query_scalar(
        "SELECT value FROM config WHERE key LIKE 'opensubtitles%'
         UNION ALL SELECT a::text FROM audit_log a",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    told_there.extend(kept);
    for secret in [KEY, NAME, PASSWORD, "wrong-one", "invented-token"] {
        assert!(!told_there.contains(secret), "{secret}");
    }
    owner.request(Method::DELETE, settings, None, 204).await;
    assert_eq!(owner.get(settings).await["configured"], false);
    assert_eq!(ask(&owner, &status).await["reason"], "not_configured");
    services.abort();
}
