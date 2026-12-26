use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::process::Command;
use uuid::Uuid;

use super::support::{Api, Postgres, Service, command_output, eventually, stdout};

const PREFIX: &str = "/v1/admin/";

struct MetadataFixture {
    origin: String,
    receipt: Uuid,
    candidate: Uuid,
    task: tokio::task::JoinHandle<()>,
}

impl MetadataFixture {
    async fn start() -> Self {
        use axum::{
            Json, Router, extract::Path, http::StatusCode, response::IntoResponse, routing::get,
        };

        let receipt = Uuid::new_v4();
        let candidate = Uuid::new_v4();
        let app =
            Router::new().route(
                "/v1/lookups/{id}",
                get(move |Path(id): Path<Uuid>| async move {
                    if id != receipt {
                        return (StatusCode::NOT_FOUND, Json(json!({"code":"not_found"})))
                            .into_response();
                    }
                    Json(json!({"request_id":receipt,"state":"needs_selection","candidates":[{
                "id":null,"kind":"movie","title":"Film","date":null,"candidate":candidate
            }]})).into_response()
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            origin,
            receipt,
            candidate,
            task,
        }
    }
}

impl Drop for MetadataFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}
fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}
fn array(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

struct Admin<'a>(Api<'a>);
impl Admin<'_> {
    async fn get(&self, path: &str) -> Value {
        self.send(path, Method::GET, None, 200).await
    }
    async fn send(&self, path: &str, method: Method, body: Option<Value>, code: u16) -> Value {
        self.0
            .request(method, &format!("{PREFIX}{path}"), body.as_ref(), code)
            .await
    }
    async fn state(&self, job: &Value) -> Value {
        self.get(&format!("jobs/{job}")).await["state"].take()
    }
    async fn status(&self, job: &Value, state: &str) {
        eventually(state, async || {
            (self.state(job).await == state).then_some(())
        })
        .await;
    }
    async fn scan(&self, library: &str) -> Value {
        self.send(
            &format!("{library}/scans"),
            Method::POST,
            Some(json!({})),
            202,
        )
        .await["job_id"]
            .take()
    }
    async fn queue(&self, name: &str, paused: bool, code: u16) {
        self.send(
            &format!("queues/{name}"),
            Method::PUT,
            Some(json!({"paused":paused})),
            code,
        )
        .await;
    }
    async fn job(&self, id: &Value, action: &str, code: u16) {
        self.send(
            &format!("jobs/{id}"),
            Method::POST,
            Some(json!({"action":action})),
            code,
        )
        .await;
    }
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn administrator_contract() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let workers = Service::new(url.clone());
    let mut service = Service::new(url.clone());
    let fixture = MetadataFixture::start().await;
    service.setting("HEYA_METADATA_URL", &fixture.origin);
    service.setting("HEYA_METADATA_TOKEN", "fixture-review");
    let temp = tempfile::tempdir().unwrap();
    let temp = temp.path().canonicalize().unwrap();
    let root = temp.join("approved");
    fs::create_dir(&root).unwrap();
    service.setting("HEYA_LIBRARY_ROOTS", root.to_str().unwrap());
    service.cli(&["migrate"]).await;
    let credentials = service.create_account("owner", true).await;
    service
        .cli_result(&["user", "disable", "owner"], false)
        .await;
    let server = service.start("serve").await;
    let guest = Api::public(&service, &server);
    for username in ["owner", "nobody"] {
        assert_eq!(
            guest
                .request(
                    Method::POST,
                    "/v1/sessions",
                    Some(&json!({"username":username,"password":"wrong"})),
                    401
                )
                .await["code"],
            "invalid_credentials"
        );
    }
    // Ten failures make the next attempt wait. Names without an account count alike.
    for n in 0..10 {
        let expected = if n < 9 { 401 } else { 429 };
        let body = json!({"username":"nobody","password":"wrong"});
        let answer = guest
            .request(Method::POST, "/v1/sessions", Some(&body), expected)
            .await;
        if expected == 429 {
            assert_eq!(answer["code"], "too_many_attempts");
        }
    }
    let mut named = credentials.clone();
    named["client_name"] = json!("bad\nname");
    guest
        .request(Method::POST, "/v1/sessions", Some(&named), 400)
        .await;
    named["client_name"] = json!("Bedroom TV");
    let admin = Admin(Api::login(&service, &server, &named).await);
    let traffic = admin.0.get("/v1/admin/traffic").await;
    let sign_ins = &traffic["sign_ins"];
    assert_eq!(sign_ins["accepted"], 1);
    assert_eq!(sign_ins["failed"], 11);
    assert_eq!(sign_ins["limited"], 1);
    let recent = sign_ins["recent"].as_array().unwrap();
    assert_eq!(recent.len(), 12);
    // The typed name of an account that does not exist is not kept.
    assert_eq!(recent[0]["username"], Value::Null);
    assert_eq!(recent[0]["address"], "127.0.0.1");
    assert!(recent.iter().any(|row| row["username"] == "owner"));
    assert!(!traffic.to_string().contains("nobody"));
    let routes = traffic["requests"]["routes"].as_array().unwrap();
    let route = routes
        .iter()
        .find(|row| row["route"] == "/v1/sessions" && row["method"] == "POST")
        .unwrap();
    assert_eq!(route["requests"], 14);
    let activity = admin.0.get("/v1/admin/overview").await;
    assert!(activity.to_string().contains("account.sign_in_failed"));
    let profile = admin.0.get("/v1/sessions/current").await;
    assert_eq!(profile["admin"], true);
    assert_eq!(profile["username"], "owner");
    let owner = format!("users/{}", text(&profile["id"]));
    admin
        .send(&owner, Method::PATCH, Some(json!({"admin":false})), 409)
        .await;
    let viewer_login = json!({"username":"viewer","password":Uuid::new_v4().simple().to_string()});
    let viewer = admin
        .send("users", Method::POST, Some(viewer_login.clone()), 201)
        .await["id"]
        .take();
    admin
        .send("users", Method::POST, Some(viewer_login.clone()), 409)
        .await;
    let viewer_path = format!("users/{}", text(&viewer));
    let viewer_api = Api::login(&service, &server, &viewer_login).await;
    assert_eq!(viewer_api.get("/v1/sessions/current").await["admin"], false);
    check_contract(&service, &admin, &guest, &viewer_api, &owner).await;

    let folder = root.join("Films");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("Feature (2024).mp4"), "fixture\n").unwrap();
    let outside = temp.join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, root.join("escape")).unwrap();
    for bad in [&outside, &root.join("escape"), &root.join("../outside")] {
        admin
            .send(
                "libraries",
                Method::POST,
                Some(json!({"name":"films","kind":"movies","paths":[{"storage":"local","path":bad}]})),
                403,
            )
            .await;
    }
    let create =
        json!({"name":"films","kind":"movies","paths":[{"storage":"local","path":folder}]});
    let lib = admin
        .send("libraries", Method::POST, Some(create.clone()), 201)
        .await["id"]
        .take();
    admin
        .send("libraries", Method::POST, Some(create), 409)
        .await;
    let library = format!("libraries/{}", text(&lib));
    let registered = admin.get(&format!("{library}/paths")).await;
    assert_eq!(registered[0]["path"], json!(folder));
    assert_eq!(registered[0]["storage"], "local");
    let library_path = format!("{library}/paths/{}", text(&registered[0]["id"]));
    admin
        .send(
            &library,
            Method::PATCH,
            Some(json!({"enrich":true,"scheduled":true})),
            204,
        )
        .await;
    assert_eq!(admin.get("libraries").await[0]["scheduled"], true);
    admin
        .send(
            &viewer_path,
            Method::PATCH,
            Some(json!({"library_ids":[lib]})),
            204,
        )
        .await;
    assert_eq!(viewer_api.get("/v1/libraries").await[0]["id"], lib);
    assert_eq!(admin.0.get("/v1/libraries").await, json!([]));
    admin
        .send(
            &viewer_path,
            Method::PATCH,
            Some(json!({"library_ids":[Uuid::new_v4()]})),
            400,
        )
        .await;
    assert_eq!(viewer_api.get("/v1/libraries").await[0]["id"], lib);
    scans(&workers, &admin, &library, &lib, &folder).await;
    inventory_lock(&workers, &db, &admin, &library, &library_path, &root).await;
    let (file, item) =
        processing(&workers, &url, &db, &admin, &viewer_api, &library, &folder).await;
    metadata(&db, &admin, &library, &lib, &fixture).await;
    let (viewer_api, new_password) = sessions(
        &service,
        &server,
        &admin,
        &viewer_api,
        &viewer_login,
        &viewer_path,
        &viewer,
    )
    .await;
    let private = Private {
        lib: &lib,
        user: &viewer,
        owner: &credentials,
        viewer: &viewer_login,
        password: &new_password,
        folder: &folder,
        candidate: fixture.candidate,
    };
    reporting(&workers, &admin, &private).await;
    paging(&admin, &library).await;

    admin
        .send(
            &viewer_path,
            Method::PATCH,
            Some(json!({"library_ids":[lib]})),
            204,
        )
        .await;
    let ticket = viewer_api
        .request(Method::POST, &format!("/v1/files/{file}/ticket"), None, 200)
        .await["url"]
        .take();
    viewer_api
        .request(
            Method::PUT,
            &format!("/v1/items/{item}/progress"),
            Some(&json!({"position":500,"unit":"ms"})),
            204,
        )
        .await;
    for rejected in [&outside, &root.join("escape")] {
        admin
            .send(
                &library_path,
                Method::PATCH,
                Some(json!({"storage":"local","path":rejected})),
                403,
            )
            .await;
    }
    let empty = root.join("empty");
    fs::create_dir(&empty).unwrap();
    assert_eq!(
        admin
            .send(
                &library_path,
                Method::PATCH,
                Some(json!({"storage":"local","path":empty})),
                409
            )
            .await["code"],
        "library_path_in_use"
    );
    let item_route = format!("/v1/items/{item}");
    assert_eq!(viewer_api.get(&item_route).await["item"]["position"], 500);
    let file = folder.join("Second (2025).mp4");
    assert!(file.is_file());
    admin.send(&library, Method::DELETE, None, 204).await;
    assert_eq!(admin.get("libraries").await, json!([]));
    assert_eq!(viewer_api.get("/v1/libraries").await, json!([]));
    guest.request(Method::GET, text(&ticket), None, 404).await;
    viewer_api
        .request(Method::GET, &item_route, None, 404)
        .await;
    let id = Uuid::parse_str(text(&lib)).unwrap();
    let hidden: bool =
        sqlx::query_scalar("SELECT removed_at IS NOT NULL FROM libraries WHERE id=$1")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(hidden);
    let worker = workers.start("worker").await;
    eventually("library purge", async || {
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM libraries WHERE id=$1)")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
        (!exists).then_some(())
    })
    .await;
    worker.stop().await;
    assert!(file.is_file());
    for statement in [
        "SELECT count(*) FROM entity_metadata",
        "SELECT count(*) FROM entity_progress",
    ] {
        assert_eq!(
            sqlx::query_scalar::<_, i64>(statement)
                .fetch_one(&db)
                .await
                .unwrap(),
            0
        );
    }
    admin.send(&viewer_path, Method::DELETE, None, 204).await;
    viewer_api
        .request(Method::GET, "/v1/sessions/current", None, 401)
        .await;
    guest
        .request(
            Method::POST,
            "/v1/sessions",
            Some(&json!({"username":"viewer","password":new_password})),
            401,
        )
        .await;
    let events = admin.get("activity").await;
    for (action, id) in [("library.deleted", &lib), ("user.deleted", &viewer)] {
        let event = array(&events)
            .iter()
            .find(|row| row["action"] == action)
            .unwrap();
        assert_eq!(&event["subject"], id);
    }
    admin.send(&viewer_path, Method::DELETE, None, 404).await;
    admin.send(&library, Method::DELETE, None, 404).await;
    server.stop().await;
}

async fn check_contract(
    service: &Service,
    admin: &Admin<'_>,
    guest: &Api<'_>,
    viewer: &Api<'_>,
    owner: &str,
) {
    let spec = service.json(&["openapi"]).await;
    let schemas = spec["components"]["schemas"].as_object().unwrap();
    assert!(
        !schemas
            .keys()
            .any(|name| name.ends_with(|c: char| c.is_ascii_digit()))
    );
    let paths = spec["paths"].as_object().unwrap();
    for (path, methods) in paths.iter().filter(|(path, _)| path.starts_with(PREFIX)) {
        let id = if path.starts_with("/v1/admin/jobs/") {
            "1".to_owned()
        } else {
            Uuid::new_v4().to_string()
        };
        let target = path
            .replace("{id}", &id)
            .replace("{path_id}", &Uuid::new_v4().to_string())
            .replace("{name}", "library");
        for (verb, op) in methods.as_object().unwrap() {
            assert_eq!(op["security"], json!([{"session":[]}]), "{path} {verb}");
            assert!(op["responses"].get("401").is_some() && op["responses"].get("403").is_some());
            let method = Method::from_bytes(verb.to_ascii_uppercase().as_bytes()).unwrap();
            guest.request(method.clone(), &target, None, 401).await;
            viewer.request(method, &target, None, 403).await;
        }
    }
    assert_eq!(admin.0.get("/v1/libraries").await, json!([]));
    let overview = admin.get("overview").await;
    assert_eq!(overview["counts"]["sessions"], 2);
    assert!(overview["database"]["size_bytes"].as_u64().unwrap() > 0);
    assert!(
        array(&overview["processes"])
            .iter()
            .all(|row| row["worker"] == false)
    );
    let queues = admin.get("queues").await;
    assert_eq!(
        array(&queues)
            .iter()
            .map(|row| text(&row["name"]))
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "default",
            "maintenance",
            "library",
            "library_processing",
            "sonic",
            "sonic_levels",
            "sonic_now",
            "markers",
            "artwork",
            "audio_preparation",
            "video_preparation",
        ])
    );
    assert_eq!(array(&admin.get("roots").await).len(), 1);
    let sessions = admin.get("sessions").await;
    assert_eq!(
        array(&sessions)
            .iter()
            .find(|row| row["current"] == true)
            .unwrap()["client_name"],
        "Bedroom TV"
    );
    assert!(
        array(&sessions)
            .iter()
            .all(|row| row.get("digest").is_none() && row.get("token").is_none())
    );
    assert_eq!(
        admin.send(owner, Method::DELETE, None, 409).await["code"],
        "cannot_remove_own_admin_access"
    );
    let time = text(&overview["observed_at"]);
    assert!(time.ends_with('Z') && chrono::DateTime::parse_from_rfc3339(time).is_ok());
    for op in [
        &paths["/v1/admin/users"]["post"],
        &paths["/v1/admin/users/{id}"]["patch"],
    ] {
        assert_eq!(op["responses"]["429"]["x-error-codes"], json!(["busy"]));
    }
    assert!(array(&schemas["Job"]["properties"]["state"]["enum"]).contains(&json!("running")));
    assert!(array(&schemas["Attempt"]["properties"]["outcome"]["enum"]).contains(&json!("failed")));
    assert!(
        ["LibraryPath", "ReviewPage", "SupportReport"]
            .iter()
            .all(|key| schemas.contains_key(*key))
    );
    assert_eq!(
        schemas["SignIn"]["properties"]["created_at"]["format"],
        "date-time"
    );
    assert!(
        schemas["AdminLibrary"]["properties"]
            .get("last_scan")
            .is_some()
    );
}

async fn scans(
    service: &Service,
    admin: &Admin<'_>,
    library: &str,
    library_id: &Value,
    folder: &Path,
) {
    let history = format!("scans?library_id={}", text(library_id));
    assert_eq!(
        admin
            .send(
                &format!("{library}/sonic"),
                Method::POST,
                Some(json!({})),
                400
            )
            .await["code"],
        "music_library_required"
    );
    admin
        .send(
            &format!("libraries/{}/sonic", Uuid::new_v4()),
            Method::POST,
            Some(json!({})),
            404,
        )
        .await;
    admin.send("jobs/999999999", Method::GET, None, 404).await;
    let job = admin.scan(library).await;
    assert_eq!(admin.scan(library).await, job);
    assert_eq!(admin.state(&job).await, "available");
    admin.job(&job, "cancel", 200).await;
    assert_eq!(admin.state(&job).await, "cancelled");
    admin.job(&job, "retry", 200).await;
    assert_eq!(admin.state(&job).await, "available");
    let worker = service.start("worker").await;
    admin.status(&job, "completed").await;
    assert!(
        array(&admin.get("overview").await["processes"])
            .iter()
            .any(|row| row["worker"] == true && row["online"] == true)
    );
    admin.job(&job, "retry", 409).await;
    let report = admin.get(&history).await;
    assert_eq!(report[0]["added_count"], 1);
    assert_eq!(report[0]["outcome"], "completed");
    assert_eq!(report[0]["library_id"], *library_id);
    let inspected = eventually("invalid file issue", async || {
        let issues = admin
            .get(&format!("{library}/issues?scope=inspection"))
            .await;
        array(&issues).first().cloned()
    })
    .await;
    assert_eq!(inspected["issue"], "invalid_media");
    assert_eq!(inspected["status"], "error");
    assert_eq!(inspected["path"], "Feature (2024).mp4");
    let registered = admin.get("libraries").await;
    assert_eq!(registered[0]["last_scan"]["id"], report[0]["id"]);
    assert!(!registered[0]["scanned_at"].is_null());
    admin.queue("library", true, 204).await;
    assert!(
        array(&admin.get("queues").await)
            .iter()
            .any(|row| row["name"] == "library" && row["paused"] == true)
    );
    admin.queue("*", true, 404).await;
    worker.stop().await;

    let moved = folder.with_file_name("offline");
    fs::rename(folder, &moved).unwrap();
    let failed = admin.scan(library).await;
    let worker = service.start("worker").await;
    eventually("worker heartbeat", async || {
        array(&admin.get("overview").await["processes"])
            .iter()
            .any(|p| p["worker"] == true)
            .then_some(())
    })
    .await;
    assert_eq!(admin.state(&failed).await, "available");
    admin.queue("library", false, 204).await;
    admin.status(&failed, "discarded").await;
    let attempt = admin.get(&history).await[0].take();
    assert_eq!(attempt["outcome"], "failed");
    assert_eq!(attempt["summary"], "root_offline");
    let summary = admin.get("libraries").await[0].take();
    assert_eq!(summary["last_scan"], attempt);
    assert_eq!(summary["scanned_at"], report[0]["finished_at"]);
    assert_eq!(admin.get("overview").await["counts"]["failed_scans_24h"], 1);
    fs::rename(moved, folder).unwrap();
    admin.job(&failed, "retry", 200).await;
    admin.status(&failed, "completed").await;
    let attempts = admin.get(&history).await;
    let attempts = array(&attempts);
    assert_eq!(attempts.len(), array(&report).len() + 2);
    let recovered = &attempts[0];
    assert_eq!(recovered["outcome"], "completed");
    assert_eq!(recovered["library_id"], *library_id);
    assert_ne!(recovered["id"], attempt["id"]);
    assert_eq!(attempts[1], attempt);
    assert_eq!(&attempts[2..], array(&report));
    worker.stop().await;
    assert_eq!(admin.get("scans?active=true").await, json!([]));
    let schedule = "schedules/library_scan";
    for (body, code) in [
        (json!({"enabled":true,"expression":"65 * * * *"}), 400),
        (json!({"enabled":true,"expression":"0 1 * * *"}), 204),
    ] {
        admin.send(schedule, Method::PUT, Some(body), code).await;
    }
    let rows = admin.get("schedules").await;
    let row = array(&rows)
        .iter()
        .find(|row| row["name"] == "library_scan")
        .unwrap();
    assert!(text(&row["next_run"]).ends_with("T01:00:00Z"));
    for (body, code) in [
        (json!({"enabled":false}), 204),
        (json!({}), 400),
        (json!({"expression":"15 2 * * *"}), 204),
    ] {
        admin.send(schedule, Method::PUT, Some(body), code).await;
    }
    let rows = admin.get("schedules").await;
    let row = array(&rows)
        .iter()
        .find(|row| row["name"] == "library_scan")
        .unwrap();
    assert_eq!(row["expression"], "15 2 * * *");
    assert_eq!(row["enabled"], false);
    assert!(row["next_run"].is_null());
    let route = format!("{schedule}/runs");
    let run = admin.send(&route, Method::POST, None, 202).await;
    let job = &run["job_id"];
    assert_eq!(run["state"], "available");
    assert_eq!(admin.state(job).await, "available");
    admin.send(&route, Method::POST, None, 409).await;
    assert_eq!(admin.get("runs").await[0]["job_id"], *job);
    let prior = admin.get(&history).await[0]["id"].clone();
    let worker = service.start("worker").await;
    admin.status(job, "completed").await;
    assert_eq!(admin.get("runs").await[0]["affected"], 1);
    // The scheduled maintenance job enqueues its library scan asynchronously.
    eventually("scheduled scan in history", async || {
        let scan = admin.get(&history).await[0].take();
        (scan["id"] != prior && scan["outcome"] == "completed").then_some(())
    })
    .await;
    worker.stop().await;
}

async fn inventory_lock(
    service: &Service,
    db: &PgPool,
    admin: &Admin<'_>,
    library: &str,
    library_path: &str,
    root: &Path,
) {
    let job = admin.scan(library).await;
    let blocker = async {
        let mut tx = db.begin().await.unwrap();
        sqlx::query("LOCK TABLE task_runs IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("SELECT pg_sleep(8)")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
    };
    let checks = async {
        eventually("scan attempt table locked",async || {
            let count:i64=sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND relation='task_runs'::regclass AND mode='AccessExclusiveLock' AND granted").fetch_one(db).await.unwrap();
            (count==1).then_some(())
        }).await;
        let worker = service.start("worker").await;
        eventually("worker waiting on attempt table", async || {
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks WHERE database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND relation='task_runs'::regclass AND NOT granted",
            )
            .fetch_one(db)
            .await
            .unwrap();
            (count > 0).then_some(())
        })
        .await;
        assert_eq!(
            admin
                .send(
                    library_path,
                    Method::PATCH,
                    Some(json!({"storage":"local","path":root})),
                    409
                )
                .await["code"],
            "scan_active"
        );
        worker
    };
    let ((), worker) = tokio::join!(blocker, checks);
    admin.status(&job, "completed").await;
    worker.stop().await;
}

async fn processing(
    service: &Service,
    url: &str,
    db: &PgPool,
    admin: &Admin<'_>,
    viewer: &Api<'_>,
    library: &str,
    folder: &Path,
) -> (String, String) {
    let tools = tempfile::tempdir().unwrap();
    let marker = tools.path().join("started");
    let tool = tools.path().join("ffprobe");
    fs::write(&tool, "#!/bin/sh\ntouch \"$MARKER\"\nexec sleep 12\n").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    let system = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(
        std::iter::once(tools.path().to_owned()).chain(std::env::split_paths(&system)),
    )
    .unwrap();
    let mut slow = Service::new(url.to_owned());
    slow.setting("PATH", path.into_string().unwrap());
    slow.setting("MARKER", marker.to_str().unwrap());
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=24",
            "-t",
            "2",
            "-c:v",
            "libx264",
        ])
        .arg(folder.join("Second (2025).mp4"));
    stdout(
        command_output(ffmpeg, Duration::from_secs(30)).await,
        "generate second film",
        true,
    );
    let pending = admin.scan(library).await;
    let worker = slow.start("worker").await;
    eventually("processing probe started", async || {
        marker.is_file().then_some(())
    })
    .await;
    admin.status(&pending, "completed").await;
    let attempt = admin.get("scans").await[0].take();
    assert_eq!(attempt["outcome"], "completed");
    assert_eq!(attempt["added_count"], 1);
    assert_eq!(admin.get("overview").await["counts"]["running_scans"], 0);
    let uninspected = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT inspection_pending FROM library_files WHERE path='Second (2025).mp4'",
        )
        .fetch_one(db)
    };
    assert!(uninspected().await.unwrap());
    // The titles of the scan can be identified at the same time.
    let running = admin
        .get("jobs?queue=library_processing&state=running")
        .await;
    let running = running
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["kind"] == "library_process")
        .unwrap_or_else(|| panic!("{running}"));
    assert_eq!(running["library_id"], attempt["library_id"]);
    admin.queue("library_processing", true, 204).await;
    admin.job(&running["id"], "cancel", 200).await;
    admin.status(&running["id"], "cancelled").await;
    worker.stop().await;
    let status = admin.get("libraries").await[0].take();
    assert_eq!(status["last_scan"], attempt);
    assert!(uninspected().await.unwrap());
    admin.job(&running["id"], "retry", 200).await;
    admin.queue("library_processing", false, 204).await;
    let worker = service.start("worker").await;
    let hits = eventually("processed title visible", async || {
        let hits = viewer.get("/v1/items?q=Second").await;
        (!array(&hits).is_empty()).then_some(hits)
    })
    .await;
    admin.status(&running["id"], "completed").await;
    worker.stop().await;
    assert!(!uninspected().await.unwrap());
    let item = text(&hits[0]["id"]).to_owned();
    let detail = viewer.get(&format!("/v1/items/{item}")).await;
    let file = text(&detail["sources"][0]["id"]).to_owned();
    let route = format!("/v1/files/{file}/content");
    viewer.transfer(Method::HEAD, &route, None, 200).await;
    assert_eq!(viewer.range(&route, "bytes=0-63").await.len(), 64);
    let metrics = admin.get("overview").await["traffic"].take();
    assert_eq!(metrics["transfers"], 1);
    assert_eq!(metrics["media_bytes_read"], 64);
    assert!(metrics["client_errors"].as_u64().unwrap() > 0);
    assert_eq!(metrics["server_errors"], 0);
    (file, item)
}

async fn metadata(
    db: &PgPool,
    admin: &Admin<'_>,
    library: &str,
    library_id: &Value,
    fixture: &MetadataFixture,
) {
    let lookup = admin.get("metadata?state=queued").await[0].take();
    let item = Uuid::parse_str(text(&lookup["id"])).unwrap();
    let target = format!("metadata/{item}");
    let retry = format!("{target}/retry");
    admin.send(&retry, Method::POST, None, 409).await;
    sqlx::query(
        "UPDATE entity_metadata SET match_state='failed',last_error='request_expired' WHERE entity_id=$1",
    )
    .bind(item)
    .execute(db)
    .await
    .unwrap();
    admin.send(&retry, Method::POST, None, 202).await;
    let candidate = fixture.candidate;
    sqlx::query("UPDATE entity_metadata SET match_state='needs_review',lookup_request_key=$1 WHERE entity_id=$2")
        .bind(fixture.receipt)
        .bind(item)
        .execute(db)
        .await
        .unwrap();
    // The list does not wait for candidates. They follow in a later answer.
    let waiting = eventually("the candidates", async || {
        let row = admin.get("metadata?state=needs_selection").await[0].take();
        (row["candidates_pending"] == false).then_some(row)
    })
    .await;
    assert_eq!(waiting["candidates"][0]["candidate"], json!(candidate));
    let select = format!("{target}/select");
    admin
        .send(
            &select,
            Method::POST,
            Some(json!({"choice":Uuid::new_v4()})),
            409,
        )
        .await;
    admin
        .send(
            &select,
            Method::POST,
            Some(json!({"choice":candidate})),
            202,
        )
        .await;
    let stored: String =
        sqlx::query_scalar("SELECT review_choice_key FROM entity_metadata WHERE entity_id=$1")
            .bind(item)
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(stored, format!("select:{candidate}"));
    assert!(
        admin.get("overview").await["metadata"]["lookup_counts"]["queued"]
            .as_u64()
            .unwrap()
            >= 1
    );
    assert_eq!(admin.get(&target).await["id"], json!(item));
    let review = format!("{library}/review?scope=all");
    let decision = format!("{target}/review");
    let row = || async {
        let collection = admin.get(&review).await;
        array(&collection["rows"])
            .iter()
            .find(|row| row["id"] == json!(item))
            .unwrap()
            .clone()
    };
    let initial = row().await;
    let edit = json!({"library_id":library_id,"version":initial["version"],"action":"edit_title","title":"Fixture override"});
    admin
        .send(&decision, Method::POST, Some(edit.clone()), 204)
        .await;
    assert_eq!(
        admin.send(&decision, Method::POST, Some(edit), 409).await["code"],
        "review_changed"
    );
    let edited = row().await;
    assert_eq!(edited["local_title"], "Fixture override");
    admin
        .send(
            &decision,
            Method::POST,
            Some(
                json!({"library_id":library_id,"version":edited["version"],"action":"reset_title"}),
            ),
            204,
        )
        .await;
    assert!(row().await["local_title"].is_null());
    let refresh = format!("{target}/refresh");
    let all = format!("{library}/metadata/refresh");
    assert_eq!(
        admin.send(&refresh, Method::POST, None, 409).await["code"],
        "match_required"
    );
    let entity = Uuid::new_v4();
    sqlx::query(
        "UPDATE entity_metadata SET match_state='ready',provider_entity_key=$1,language='en-US',next_retry_at=NULL WHERE entity_id=$2",
    )
    .bind(entity)
    .bind(item)
    .execute(db)
    .await
    .unwrap();
    assert_eq!(
        admin.send(&refresh, Method::POST, None, 202).await,
        json!({"queued":1})
    );
    assert_eq!(
        admin.send(&all, Method::POST, None, 202).await,
        json!({"queued":0})
    );
    assert_eq!(admin.get(&target).await["refresh_pending"], true);
    sqlx::query("UPDATE entity_metadata SET next_retry_at=NULL WHERE entity_id=$1")
        .bind(item)
        .execute(db)
        .await
        .unwrap();
    assert_eq!(
        admin.send(&all, Method::POST, None, 202).await,
        json!({"queued":1})
    );
    admin
        .send(library, Method::PATCH, Some(json!({"enrich":false})), 204)
        .await;
    for path in [&refresh, &all] {
        assert_eq!(
            admin.send(path, Method::POST, None, 409).await["code"],
            "enrichment_disabled"
        );
    }
    admin
        .send(library, Method::PATCH, Some(json!({"enrich":true})), 204)
        .await;
    assert_eq!(admin.get("libraries").await[0]["enrich"], true);
}

async fn sessions<'a>(
    service: &'a Service,
    server: &'a super::support::RunningService,
    admin: &Admin<'_>,
    viewer: &Api<'_>,
    credentials: &Value,
    path: &str,
    user: &Value,
) -> (Api<'a>, String) {
    let sessions = admin.get("sessions").await;
    let session = array(&sessions)
        .iter()
        .find(|row| row["user_id"] == *user)
        .unwrap();
    admin
        .send(
            &format!("sessions/{}", text(&session["id"])),
            Method::DELETE,
            None,
            204,
        )
        .await;
    viewer
        .request(Method::GET, "/v1/libraries", None, 401)
        .await;
    let viewer = Api::login(service, server, credentials).await;
    admin
        .send(path, Method::PATCH, Some(json!({"admin":true})), 204)
        .await;
    viewer
        .request(Method::GET, "/v1/sessions/current", None, 401)
        .await;
    let viewer = Api::login(service, server, credentials).await;
    viewer.get("/v1/admin/overview").await;
    admin
        .send(
            path,
            Method::PATCH,
            Some(json!({"admin":false,"enabled":false})),
            204,
        )
        .await;
    viewer
        .request(Method::GET, "/v1/admin/overview", None, 401)
        .await;
    let password = Uuid::new_v4().simple().to_string();
    admin
        .send(
            path,
            Method::PATCH,
            Some(json!({"password":password,"enabled":true,"library_ids":[]})),
            204,
        )
        .await;
    viewer
        .request(Method::POST, "/v1/sessions", Some(credentials), 401)
        .await;
    let viewer = Api::login(
        service,
        server,
        &json!({"username":"viewer","password":password}),
    )
    .await;
    assert_eq!(viewer.get("/v1/libraries").await, json!([]));
    (viewer, password)
}

struct Private<'a> {
    lib: &'a Value,
    user: &'a Value,
    owner: &'a Value,
    viewer: &'a Value,
    password: &'a str,
    folder: &'a Path,
    candidate: Uuid,
}

async fn reporting(service: &Service, admin: &Admin<'_>, private: &Private<'_>) {
    let actions = admin.get("activity").await;
    let seen = array(&actions)
        .iter()
        .map(|row| text(&row["action"]))
        .collect::<BTreeSet<_>>();
    for event in [
        "metadata.selected",
        "user.created",
        "scan.requested",
        "queue.resumed",
        "task.requested",
    ] {
        assert!(seen.contains(event), "missing event {event}");
    }
    assert_eq!(
        admin
            .get(&format!(
                "activity?limit=1&before={}",
                text(&actions[0]["id"])
            ))
            .await,
        json!([actions[1]])
    );
    for path in ["users", "sessions", "overview", "activity", "jobs", "scans"] {
        let response = admin.get(path).await.to_string();
        for value in [
            text(&private.owner["password"]),
            text(&private.viewer["password"]),
            private.password,
            "argon2",
            "password_hash",
            "digest",
            private.folder.to_str().unwrap(),
            admin.0.session_token(),
        ] {
            assert!(!response.contains(value), "private value in {path}");
        }
    }
    let stats = eventually("process resource sample", async || {
        let stats = admin.get("resources").await;
        (!array(&stats).is_empty()).then_some(stats)
    })
    .await;
    let row = &stats[0];
    assert!(row["resident_bytes"].as_u64().unwrap() > 0);
    let total = row["total_bytes"].as_u64().unwrap();
    assert!(total > 0 && row["available_bytes"].as_u64().unwrap() <= total);
    for report in [
        admin.get("diagnostics").await,
        service.json(&["doctor"]).await,
    ] {
        assert_eq!(report["services"]["http_processes"], 1);
        assert!(report["services"]["scan_errors_24h"].as_u64().unwrap() > 0);
        assert_eq!(report["ffmpeg"], true);
        assert_eq!(report["ffprobe"], true);
        assert!(array(&report["video_candidates"]).contains(&json!("software")));
        let safe = report.to_string();
        for value in [
            text(private.user),
            text(private.lib),
            "viewer",
            "owner",
            private.folder.parent().unwrap().to_str().unwrap(),
            "Feature",
            &private.candidate.to_string(),
            text(&private.owner["password"]),
            admin.0.session_token(),
        ] {
            assert!(!safe.contains(value), "private value in diagnostics");
        }
    }
}

async fn paging(admin: &Admin<'_>, library: &str) {
    for path in [
        "activity",
        "scans",
        "jobs?queue=library",
        "runs",
        "metadata",
        &format!("{library}/issues"),
    ] {
        let separator = if path.contains('?') { '&' } else { '?' };
        let expected = admin.get(&format!("{path}{separator}limit=200")).await;
        let expected = array(&expected);
        for offset in [0, 1, 1000] {
            let route =
                format!("{PREFIX}{path}{separator}limit=1&include_total=true&offset={offset}");
            let (body, headers) = admin.0.with_headers(Method::GET, &route, None, 200).await;
            assert_eq!(
                headers["x-total-count"]
                    .to_str()
                    .unwrap()
                    .parse::<usize>()
                    .unwrap(),
                expected.len(),
                "{path}"
            );
            assert_eq!(
                array(&body),
                expected.get(offset..offset + 1).unwrap_or_default(),
                "{path}"
            );
        }
    }
    admin
        .send("jobs?before=3&offset=1", Method::GET, None, 400)
        .await;
    admin.send("scans?limit=abc", Method::GET, None, 400).await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn library_upkeep_jobs_database_and_own_password() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let workers = Service::new(url.clone());
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let credentials = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &credentials).await;

    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().canonicalize().unwrap().join("Films");
    fs::create_dir(&folder).unwrap();
    for name in ["Alpha (2001).mkv", "Beta (2002).mkv", "Gamma (2003).mkv"] {
        fs::write(folder.join(name), name).unwrap();
    }
    let library = api
        .request(
            Method::POST,
            "/v1/admin/libraries",
            Some(&json!({"name":"films","kind":"movies",
                "paths":[{"storage":"local","path":folder}]})),
            201,
        )
        .await["id"]
        .take();
    let library = text(&library).to_owned();
    let base = format!("/v1/admin/libraries/{library}");

    // A library with only SMB paths cannot be watched.
    let network: Uuid = sqlx::query_scalar(
        "INSERT INTO libraries(name,kind) VALUES('network','movies') RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "WITH path AS (INSERT INTO library_paths(library_id,path) VALUES($1,'') RETURNING id)
         INSERT INTO libraries_config(library_id,library_path_id,key,value)
         SELECT $1,path.id,c.key,c.value FROM path,
             (VALUES('share_type','smb'),('smb_host','nas.invalid'),('smb_share','media')) c(key,value)",
    )
    .bind(network)
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(watch_state(&api, "network").await["state"], "unsupported");
    let refused = api
        .request(
            Method::PATCH,
            &format!("/v1/admin/libraries/{network}"),
            Some(&json!({"watch":true})),
            409,
        )
        .await;
    assert_eq!(refused["code"], "network_watch_unsupported");
    // With a local folder it can, but only while that one is proven.
    sqlx::query("UPDATE library_paths SET local_path=$2 WHERE library_id=$1")
        .bind(network)
        .bind(folder.to_str().unwrap())
        .execute(&db)
        .await
        .unwrap();
    api.request(
        Method::PATCH,
        &format!("/v1/admin/libraries/{network}"),
        Some(&json!({"watch":true})),
        204,
    )
    .await;

    // The watcher runs in another process and its state reaches the server.
    let worker = workers.start("worker").await;
    assert_eq!(watch_state(&api, "films").await["state"], "off");
    api.request(Method::PATCH, &base, Some(&json!({"watch":true})), 204)
        .await;
    let wait_for = async |state: &str| {
        eventually(&format!("watch state {state}"), async || {
            let current = watch_state(&api, "films").await;
            (current["state"] == state).then_some(current)
        })
        .await
    };
    wait_for("watching").await;
    eventually("an unproven local folder", async || {
        let current = watch_state(&api, "network").await;
        (current["reason"] == "local_not_used").then_some(())
    })
    .await;
    api.request(
        Method::PATCH,
        &format!("/v1/admin/libraries/{network}"),
        Some(&json!({"watch":false})),
        204,
    )
    .await;
    eventually("watch scan", async || {
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM river_job WHERE kind='library_scan'")
                .fetch_one(&db)
                .await
                .unwrap();
        (count > 0).then_some(())
    })
    .await;
    let away = folder.with_extension("away");
    fs::rename(&folder, &away).unwrap();
    assert_eq!(wait_for("failed").await["reason"], "folder_unavailable");
    fs::rename(&away, &folder).unwrap();
    wait_for("watching").await;
    api.request(Method::PATCH, &base, Some(&json!({"watch":false})), 204)
        .await;
    wait_for("off").await;

    let scan = async || {
        let job = api
            .request(
                Method::POST,
                &format!("{base}/scans"),
                Some(&json!({})),
                202,
            )
            .await["job_id"]
            .as_i64()
            .unwrap();
        eventually("scan completion", async || {
            let state: String = sqlx::query_scalar("SELECT state::text FROM river_job WHERE id=$1")
                .bind(job)
                .fetch_one(&db)
                .await
                .unwrap();
            (state == "completed").then_some(())
        })
        .await;
    };
    scan().await;
    eventually("indexed titles", async || {
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM entities")
            .fetch_one(&db)
            .await
            .unwrap();
        (count == 3).then_some(())
    })
    .await;
    let watched: Uuid = sqlx::query_scalar(
        "INSERT INTO entity_progress(account_id,entity_id,position,position_unit)
         SELECT a.id,e.id,500,'ms' FROM accounts a,entities e
         WHERE a.username='owner' AND e.title='Alpha' RETURNING entity_id",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    fs::remove_file(folder.join("Alpha (2001).mkv")).unwrap();
    fs::remove_file(folder.join("Beta (2002).mkv")).unwrap();
    scan().await;
    let missing = format!("{base}/missing");
    // A scan marks nothing on its own: an administrator confirms what it holds.
    let held = format!("{missing}/held");
    let seen = eventually("held files", async || {
        let seen = api.get(&held).await;
        if seen["total"] != 2 {
            scan().await;
            return None;
        }
        Some(seen)
    })
    .await;
    assert_eq!(api.get(&missing).await["files"], 0);
    // Silent storage confirms nothing, and says why.
    fs::rename(&folder, &away).unwrap();
    let body = json!({"as_of":seen["as_of"],"total":seen["total"]});
    let refused = api.request(Method::POST, &held, Some(&body), 503).await;
    assert_eq!(refused["code"], "library_folder_unavailable");
    fs::rename(&away, &folder).unwrap();
    api.request(
        Method::POST,
        &held,
        Some(&json!({"as_of":seen["as_of"],"total":seen["total"]})),
        200,
    )
    .await;
    let found = api.get(&missing).await;
    assert_eq!(found["files"], 2);
    assert_eq!(found["titles"], 2);
    assert_eq!(found["kept_titles"], 1);
    assert!(found["since"].is_string());

    // An unplugged disk leaves no folder, or an empty mount point.
    fs::rename(&folder, &away).unwrap();
    let refused = api.request(Method::DELETE, &missing, None, 409).await;
    assert_eq!(refused["code"], "library_folder_unavailable");
    fs::create_dir(&folder).unwrap();
    let refused = api.request(Method::DELETE, &missing, None, 409).await;
    assert_eq!(refused["code"], "library_folder_unavailable");
    fs::remove_dir(&folder).unwrap();
    fs::rename(&away, &folder).unwrap();
    assert_eq!(api.get(&missing).await["files"], 2);

    let removed = api.request(Method::DELETE, &missing, None, 200).await;
    assert_eq!(removed["removed_files"], 2);
    assert_eq!(removed["kept_files"], 0);
    assert_eq!(removed["removed_titles"], 1);
    assert_eq!(removed["kept_titles"], 1);
    assert_eq!(api.get(&missing).await["files"], 0);
    let progress: i64 =
        sqlx::query_scalar("SELECT position FROM entity_progress WHERE entity_id=$1")
            .bind(watched)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(progress, 500);
    worker.stop().await;

    let queued = api
        .request(Method::POST, "/v1/admin/scans", None, 202)
        .await;
    assert_eq!(queued["job_ids"].as_array().unwrap().len(), 2);
    let cancelled = api
        .request(Method::DELETE, "/v1/admin/scans", None, 200)
        .await;
    assert_eq!(cancelled["cancelled"], 2);
    assert_eq!(cancelled["stopping"], 0);

    sqlx::query("UPDATE river_job SET state='discarded' WHERE id=$1")
        .bind(queued["job_ids"][0].as_i64().unwrap())
        .execute(&db)
        .await
        .unwrap();
    let retries = "/v1/admin/jobs/retries";
    let other = api
        .request(Method::POST, retries, Some(&json!({"queue":"sonic"})), 200)
        .await;
    assert_eq!(other["retried"], 0);
    let retried = api
        .request(Method::POST, retries, Some(&json!({})), 200)
        .await;
    assert_eq!(retried["retried"], 1);
    api.request(Method::DELETE, "/v1/admin/jobs?queue=unknown", None, 400)
        .await;
    let removed = api
        .request(Method::DELETE, "/v1/admin/jobs?queue=library", None, 200)
        .await;
    assert!(removed["removed"].as_u64().unwrap() >= 1);
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM river_job WHERE queue='library'
           AND state IN ('completed','cancelled','discarded')",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(kept, 0);

    let report = api.get("/v1/admin/database").await;
    assert!(!report["tables"].as_array().unwrap().is_empty());
    assert!(report["vacuum"].is_null());
    let vacuum = "/v1/admin/database/vacuum";
    api.request(Method::POST, vacuum, None, 202).await;
    let refused = api.request(Method::POST, vacuum, None, 409).await;
    assert_eq!(refused["code"], "vacuum_running");
    let worker = workers.start("worker").await;
    eventually("vacuum completion", async || {
        (api.get("/v1/admin/database").await["vacuum"]["state"] == "completed").then_some(())
    })
    .await;
    worker.stop().await;

    let second = Api::login(&service, &server, &credentials).await;
    let password = "/v1/account/password";
    let replacement = Uuid::new_v4().simple().to_string();
    let refused = api
        .request(
            Method::PUT,
            password,
            Some(&json!({"current_password":"wrong","password":replacement})),
            403,
        )
        .await;
    assert_eq!(refused["code"], "wrong_password");
    api.request(
        Method::PUT,
        password,
        Some(&json!({"current_password":credentials["password"],"password":replacement})),
        204,
    )
    .await;
    api.get("/v1/sessions/current").await;
    second
        .request(Method::GET, "/v1/sessions/current", None, 401)
        .await;
    let login = json!({"username":"owner","password":replacement});
    let third = Api::login(&service, &server, &login).await;
    let signed_out = api
        .request(Method::DELETE, "/v1/sessions/others", None, 200)
        .await;
    assert_eq!(signed_out["revoked"], 1);
    third
        .request(Method::GET, "/v1/sessions/current", None, 401)
        .await;
    api.get("/v1/sessions/current").await;
    server.stop().await;
}

async fn watch_state(api: &Api<'_>, name: &str) -> Value {
    let libraries = api.get("/v1/admin/libraries").await;
    let library = libraries
        .as_array()
        .unwrap()
        .iter()
        .find(|library| library["name"] == name);
    library.unwrap()["watch_status"].clone()
}
