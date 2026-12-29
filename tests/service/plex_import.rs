use std::{
    collections::HashMap,
    fs,
    path::Path as FilePath,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::play_tracks::ffmpeg;
use super::support::{Api, Postgres, Service, eventually};

/// The stand-in answers in small pages, so that every list has several.
const PAGE: usize = 2;
const ACCOUNT_TOKEN: &str = "account-token-of-the-test";
const SERVER_TOKEN: &str = "server-token-of-the-test";
const MACHINE: &str = "machine-of-the-test";

#[derive(Clone, Copy, PartialEq, Default)]
enum Fault {
    #[default]
    None,
    /// The list changes between two pages.
    Changes,
    /// The second page fails.
    Fails,
    /// The pages end before the announced total.
    Short,
    /// The token no longer counts.
    Refused,
    Redirects,
}

#[derive(Default)]
struct Plex {
    allowed: bool,
    fault: Fault,
    /// ID, title, entries.
    lists: Vec<(u32, String, Vec<Value>)>,
    updated: i64,
    /// Tokens that reached an address that must never hear one.
    leaked: bool,
    /// The titles of the server's libraries.
    catalog: Vec<Value>,
    /// Every change that was asked for.
    writes: Vec<String>,
    /// The number of the last entry that was added.
    last_entry: u32,
    /// The lists answer as made by rules, or as closed to the account.
    smart: bool,
    read_only: bool,
    /// How often the playlists were listed, as a follow run does first.
    listed: usize,
    /// Each change takes a while.
    slow: bool,
    /// The history of the owner, as title and time, newest first.
    history: Vec<(String, i64)>,
    /// The filters for watched titles are not honoured.
    unfiltered: bool,
    /// The change of this number is made and never answered.
    hang_at: Option<usize>,
    /// Where it listens, and the machine ID it gives when it is another.
    port: u16,
    machine: Option<&'static str>,
    /// The entries of this list are not answered while it is set.
    hold: Option<u32>,
    /// What plex.tv lists, when not just this server.
    offers: Option<Value>,
}

type Shared = Arc<Mutex<Plex>>;

async fn pin() -> (StatusCode, Json<Value>) {
    (
        StatusCode::CREATED,
        Json(json!({"id": 7, "code": "abcdef"})),
    )
}

async fn pin_state(State(shared): State<Shared>) -> Json<Value> {
    let allowed = shared.lock().unwrap().allowed;
    Json(json!({"authToken": allowed.then_some(ACCOUNT_TOKEN)}))
}

fn token(headers: &HeaderMap) -> &str {
    headers
        .get("X-Plex-Token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

async fn user(headers: HeaderMap) -> Response {
    if token(&headers) != ACCOUNT_TOKEN {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"id": 42, "username": "plexer"})).into_response()
}

async fn resources(State(shared): State<Shared>, headers: HeaderMap) -> Response {
    if token(&headers) != ACCOUNT_TOKEN {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let plex = shared.lock().unwrap();
    if let Some(offers) = &plex.offers {
        return Json(offers.clone()).into_response();
    }
    Json(json!([
        {"clientIdentifier": "a-player", "provides": "player", "accessToken": "not-this-one"},
        offered(MACHINE, "Home", &[plex.port]),
    ]))
    .into_response()
}

/// A server as plex.tv lists it, with these ports on this computer.
fn offered(machine: &str, name: &str, ports: &[u16]) -> Value {
    let ways: Vec<Value> = ports
        .iter()
        .map(|port| {
            json!({"uri": format!("https://127.0.0.1:{port}"), "address": "127.0.0.1",
                   "port": port, "local": true, "relay": false})
        })
        .collect();
    json!({"clientIdentifier": machine, "name": name, "provides": "server",
           "accessToken": SERVER_TOKEN, "owned": true, "connections": ways})
}

/// Allow Heya, then connect to `machine`.
async fn choose(api: &Api<'_>, path: &str, machine: &str) {
    eventually("to choose", async || {
        (api.get(path).await["state"] == "choose").then_some(())
    })
    .await;
    api.request(
        Method::POST,
        &format!("{path}/server"),
        Some(&json!({"machine_id": machine})),
        200,
    )
    .await;
}

async fn identity(State(shared): State<Shared>, headers: HeaderMap) -> Json<Value> {
    if headers.contains_key("X-Plex-Token") {
        shared.lock().unwrap().leaked = true;
    }
    let machine = shared.lock().unwrap().machine.unwrap_or(MACHINE);
    Json(json!({"MediaContainer": {"machineIdentifier": machine}}))
}

fn refusal(plex: &Plex, headers: &HeaderMap) -> Option<Response> {
    if plex.fault == Fault::Redirects {
        return Some((StatusCode::FOUND, [(header::LOCATION, "/elsewhere")]).into_response());
    }
    (plex.fault == Fault::Refused || token(headers) != SERVER_TOKEN)
        .then(|| StatusCode::UNAUTHORIZED.into_response())
}

async fn elsewhere(State(shared): State<Shared>) -> StatusCode {
    shared.lock().unwrap().leaked = true;
    StatusCode::OK
}

fn page(rows: &[Value], query: &HashMap<String, String>) -> Value {
    let start: usize = query
        .get("X-Plex-Container-Start")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let found: Vec<&Value> = rows.iter().skip(start).take(PAGE).collect();
    json!({"MediaContainer": {
        "offset": start, "size": found.len(), "totalSize": rows.len(), "Metadata": found,
    }})
}

fn described(plex: &Plex, list: &(u32, String, Vec<Value>)) -> Value {
    json!({"ratingKey": list.0.to_string(), "title": list.1, "playlistType": "audio",
        "smart": plex.smart, "readOnly": plex.read_only, "leafCount": list.2.len(),
        "updatedAt": plex.updated})
}

async fn playlists(
    State(shared): State<Shared>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let mut plex = shared.lock().unwrap();
    if let Some(refused) = refusal(&plex, &headers) {
        return refused;
    }
    plex.listed += 1;
    let rows: Vec<Value> = plex
        .lists
        .iter()
        .map(|list| described(&plex, list))
        .collect();
    Json(page(&rows, &query)).into_response()
}

async fn playlist(
    State(shared): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<u32>,
) -> Response {
    let plex = shared.lock().unwrap();
    if let Some(refused) = refusal(&plex, &headers) {
        return refused;
    }
    match plex.lists.iter().find(|list| list.0 == id) {
        Some(list) => {
            Json(json!({"MediaContainer": {"Metadata": [described(&plex, list)]}})).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn items(
    State(shared): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<u32>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    while shared.lock().unwrap().hold == Some(id) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut plex = shared.lock().unwrap();
    if let Some(refused) = refusal(&plex, &headers) {
        return refused;
    }
    let second = query
        .get("X-Plex-Container-Start")
        .is_some_and(|at| at != "0");
    if second && plex.fault == Fault::Fails {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if second && plex.fault == Fault::Changes {
        plex.updated += 1;
    }
    let Some(list) = plex.lists.iter().find(|list| list.0 == id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut answer = page(&list.2, &query);
    if plex.fault == Fault::Short {
        answer["MediaContainer"]["totalSize"] = json!(list.2.len() + 3);
    }
    Json(answer).into_response()
}

/// A change of list `id`, or why it is refused.
fn written<'a>(
    plex: &'a mut Plex,
    headers: &HeaderMap,
    id: u32,
    what: String,
) -> Result<&'a mut Vec<Value>, Response> {
    if let Some(refused) = refusal(plex, headers) {
        return Err(refused);
    }
    plex.writes.push(what);
    plex.updated += 1;
    plex.lists
        .iter_mut()
        .find(|list| list.0 == id)
        .map(|list| &mut list.2)
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())
}

async fn add_items(
    State(shared): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<u32>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let mut plex = shared.lock().unwrap();
    let prefix = format!("server://{MACHINE}/com.plexapp.plugins.library/library/metadata/");
    let Some(keys) = query.get("uri").and_then(|uri| uri.strip_prefix(&prefix)) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let mut added = Vec::new();
    for key in keys.split(',') {
        let Some(title) = plex.catalog.iter().find(|row| row["ratingKey"] == key) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        added.push(title.clone());
    }
    for title in &mut added {
        plex.last_entry += 1;
        title["playlistItemID"] = json!(plex.last_entry);
    }
    match written(&mut plex, &headers, id, format!("add {keys}")) {
        Ok(rows) => rows.extend(added),
        Err(refused) => return refused,
    }
    StatusCode::OK.into_response()
}

fn place(rows: &[Value], entry: u32) -> Option<usize> {
    rows.iter().position(|row| row["playlistItemID"] == entry)
}

async fn remove_item(
    State(shared): State<Shared>,
    headers: HeaderMap,
    Path((id, entry)): Path<(u32, u32)>,
) -> Response {
    let mut plex = shared.lock().unwrap();
    let rows = match written(&mut plex, &headers, id, format!("remove {entry}")) {
        Ok(rows) => rows,
        Err(refused) => return refused,
    };
    match place(rows, entry) {
        Some(at) => {
            rows.remove(at);
            StatusCode::NO_CONTENT.into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn move_item(
    State(shared): State<Shared>,
    headers: HeaderMap,
    Path((id, entry)): Path<(u32, u32)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let mut plex = shared.lock().unwrap();
    let rows = match written(&mut plex, &headers, id, format!("move {entry}")) {
        Ok(rows) => rows,
        Err(refused) => return refused,
    };
    let Some(at) = place(rows, entry) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let row = rows.remove(at);
    let to = match query.get("after") {
        Some(after) => match after.parse().ok().and_then(|after| place(rows, after)) {
            Some(after) => after + 1,
            None => return StatusCode::NOT_FOUND.into_response(),
        },
        None => 0,
    };
    rows.insert(to, row);
    StatusCode::OK.into_response()
}

async fn sections(headers: HeaderMap) -> Response {
    if token(&headers) != SERVER_TOKEN {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"MediaContainer": {"Directory": [
        {"key": "1", "type": "artist"},
        {"key": "2", "type": "movie"},
    ]}}))
    .into_response()
}

async fn history(
    State(shared): State<Shared>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let plex = shared.lock().unwrap();
    if token(&headers) != SERVER_TOKEN {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    // Plays of another user come too: they are never taken.
    let mine = plex
        .history
        .iter()
        .map(|(item, at)| json!({"ratingKey": item, "viewedAt": at, "accountID": 1}));
    let other = json!({"ratingKey": "901", "viewedAt": 1_500_000_000, "accountID": 2});
    let rows: Vec<Value> = if query.get("accountID").map(String::as_str) == Some("1") {
        mine.chain([other]).collect()
    } else {
        Vec::new()
    };
    Json(json!({"MediaContainer": {"totalSize": rows.len(), "Metadata": rows}})).into_response()
}

async fn search(
    State(shared): State<Shared>,
    headers: HeaderMap,
    Path(key): Path<u32>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let plex = shared.lock().unwrap();
    if token(&headers) != SERVER_TOKEN {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    // The state of the user: one section holds the songs, the other films.
    let state = ["viewCount>>", "viewOffset>>"]
        .into_iter()
        .find(|name| query.contains_key(*name));
    if let Some(filter) = state {
        let kind = if key == 1 { "track" } else { "movie" };
        let rows: Vec<&Value> = plex
            .catalog
            .iter()
            .filter(|row| {
                row["type"] == kind
                    && (plex.unfiltered || row[filter.trim_end_matches(">>")].is_i64())
            })
            .collect();
        return Json(json!({"MediaContainer": {"totalSize": rows.len(), "Metadata": rows}}))
            .into_response();
    }
    let rows: Vec<&Value> = plex
        .catalog
        .iter()
        .filter(|row| {
            key == 1
                && query
                    .get("title")
                    .is_some_and(|title| row["title"] == *title)
        })
        .collect();
    Json(json!({"MediaContainer": {"Metadata": rows}})).into_response()
}

/// The playlist stand-in, with its changes, and how many requests it ever had
/// at one time.
async fn stand_in(shared: Shared) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    shared.lock().unwrap().port = address.port();
    let (running, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let worst = most.clone();
    let watched = shared.clone();
    let server = Router::new()
        .route("/identity", get(identity))
        .route("/playlists", get(playlists))
        .route("/playlists/{id}", get(playlist))
        .route("/playlists/{id}/items", get(items).put(add_items))
        .route("/playlists/{id}/items/{entry}", delete(remove_item))
        .route("/playlists/{id}/items/{entry}/move", put(move_item))
        .route("/library/sections", get(sections))
        .route("/library/sections/{key}/all", get(search))
        .route("/status/sessions/history/all", get(history))
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            let (running, most) = (running.clone(), worst.clone());
            let watched = watched.clone();
            async move {
                // The token is a header and never part of an address.
                assert!(!request.uri().to_string().contains(SERVER_TOKEN));
                most.fetch_max(running.fetch_add(1, SeqCst) + 1, SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
                let changes = request.method() != Method::GET;
                let slow = changes && watched.lock().unwrap().slow;
                if slow {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                let response = next.run(request).await;
                let hang = {
                    let plex = watched.lock().unwrap();
                    changes && plex.hang_at == Some(plex.writes.len())
                };
                if hang {
                    // The server that asked is killed meanwhile.
                    running.fetch_sub(1, SeqCst);
                    std::future::pending::<()>().await;
                }
                running.fetch_sub(1, SeqCst);
                response
            }
        }));
    let router = server
        .route("/api/v2/pins", post(pin))
        .route("/api/v2/pins/{id}", get(pin_state))
        .route("/api/v2/user", get(user))
        .route("/api/v2/resources", get(resources))
        .with_state(shared);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("http://{address}"), most)
}

/// The titles of list `id` on the other side, by their keys.
fn there(shared: &Shared, id: u32) -> Vec<String> {
    let plex = shared.lock().unwrap();
    let list = plex.lists.iter().find(|list| list.0 == id).unwrap();
    list.2
        .iter()
        .map(|row| row["ratingKey"].as_str().unwrap().to_owned())
        .collect()
}

fn writes(shared: &Shared) -> usize {
    shared.lock().unwrap().writes.len()
}

/// Put songs into the list here as its owner would.
async fn arrange(db: &PgPool, list: Uuid, titles: &[&str]) {
    sqlx::query("DELETE FROM list_items WHERE origin='saved' AND list_id=$1")
        .bind(list)
        .execute(db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO list_items(origin,id,queue_removed,queue_shuffle_added,queue_dj_added,list_id,entity_id,position)
         SELECT 'saved',uuidv7(),false,false,false,$1,e.id,w.at-1 FROM unnest($2::text[]) WITH ORDINALITY w(title,at)
         JOIN entities e ON e.kind='track' AND e.display_title=w.title",
    )
    .bind(list)
    .bind(titles)
    .execute(db)
    .await
    .unwrap();
}

fn titles(lines: &Value) -> Vec<&str> {
    lines
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line["title"].as_str().unwrap())
        .collect()
}

fn set_list(shared: &Shared, id: u32, title: &str, entries: Vec<Value>) {
    let mut plex = shared.lock().unwrap();
    plex.updated += 1;
    plex.lists.retain(|list| list.0 != id);
    plex.lists.push((id, title.to_owned(), entries));
    plex.lists.sort_by_key(|list| list.0);
}

/// One entry of a list. `place` tells entries of one title apart.
fn entry(place: u32, number: u8, path: Option<&str>, size: u64) -> Value {
    let mut entry = json!({
        "type": "track", "ratingKey": format!("90{number}"), "playlistItemID": place,
        "title": format!("Song {number}"), "grandparentTitle": "Artist",
        "parentTitle": "Record", "duration": 12_000,
    });
    if let Some(path) = path {
        entry["Media"] = json!([{"Part": [{"file": path, "size": size}]}]);
    }
    entry
}

/// The songs of `folder`, under the name that Plex has for it.
fn file(folder: &FilePath, number: u8) -> (String, u64) {
    let below = format!("Artist/Record/0{number} Song {number}.flac");
    let size = fs::metadata(folder.join(&below)).map_or(1_000, |file| file.len());
    (format!("/plex/media/{below}"), size)
}

pub(super) async fn song(folder: &FilePath, number: u8) {
    let album = folder.join("Artist/Record");
    fs::create_dir_all(&album).unwrap();
    let tags = [
        format!("title=Song {number}"),
        "artist=Artist".into(),
        "album_artist=Artist".into(),
        "album=Record".into(),
        format!("track={number}"),
    ];
    let tone = format!(
        "sine=frequency={}:duration=12",
        300 + u32::from(number) * 100
    );
    let mut args = vec!["-f", "lavfi", "-i", &tone];
    for tag in &tags {
        args.extend(["-metadata", tag]);
    }
    ffmpeg(&args, &album.join(format!("0{number} Song {number}.flac"))).await;
}

/// Titles of the list here, in order.
pub(super) async fn here(db: &PgPool, list: Uuid) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT e.display_title FROM list_items i JOIN entities e ON e.id=i.entity_id
         WHERE i.origin='saved' AND i.list_id=$1 ORDER BY i.position",
    )
    .bind(list)
    .fetch_all(db)
    .await
    .unwrap()
}

pub(super) async fn visible_tracks(db: &PgPool, count: i64) {
    eventually("tracks visible", async || {
        let ready: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM entities e JOIN entity_files m ON m.entity_id=e.id
             JOIN library_files f ON f.id=m.file_id AND f.duration_ms>0
             WHERE e.kind='track' AND e.available",
        )
        .fetch_one(db)
        .await
        .unwrap();
        (ready == count).then_some(())
    })
    .await;
}

/// Start a run and wait for its end.
async fn run(api: &Api<'_>, body: Value) -> Value {
    let started = api
        .request(Method::POST, "/v1/services/plex/runs", Some(&body), 202)
        .await;
    let path = format!("/v1/services/plex/runs/{}", started["id"].as_str().unwrap());
    eventually("run finished", async || {
        let run = api.get(&path).await;
        (run["state"] != "running").then_some(run)
    })
    .await
}

fn new_list(remote: u32, list: Uuid) -> Value {
    json!({"remote_id": remote.to_string(), "target": {"new": {"op_id": list, "name": null}}})
}

/// Preview one playlist and give what stopped it.
async fn fault(api: &Api<'_>, shared: &Shared, fault: Fault, remote: u32) -> String {
    shared.lock().unwrap().fault = fault;
    let done = run(
        api,
        json!({"preview": true, "lists": [{"remote_id": remote.to_string()}]}),
    )
    .await;
    shared.lock().unwrap().fault = Fault::None;
    done["lists"][0]["error"]
        .as_str()
        .unwrap_or("none")
        .to_owned()
}

pub(super) fn states(rows: &Value) -> Vec<&str> {
    rows["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["state"].as_str().unwrap())
        .collect()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn plex_playlist_import() {
    let shared = Shared::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/api/v2/pins", post(pin))
        .route("/api/v2/pins/{id}", get(pin_state))
        .route("/api/v2/user", get(user))
        .route("/api/v2/resources", get(resources))
        .route("/identity", get(identity))
        .route("/elsewhere", get(elsewhere))
        .route("/playlists", get(playlists))
        .route("/playlists/{id}", get(playlist))
        .route("/playlists/{id}/items", get(items))
        .with_state(shared.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let plex_url = format!("http://{address}");
    // Something else at an address, such as a router.
    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other_url = format!("http://{}", other.local_addr().unwrap());
    let page_of_a_router = Router::new().route("/identity", get(|| async { "<html></html>" }));
    tokio::spawn(async move { axum::serve(other, page_of_a_router).await.unwrap() });

    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_PLEX_TV_URL", plex_url.clone());
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner_login = service.create_account("owner", true).await;
    let listener_login = service.create_account("listener", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner_login).await;
    let api = Api::login(&service, &server, &listener_login).await;

    // Songs 1 to 3 are in the library that the listener sees, song 6 is in
    // another one. Song 4 arrives later.
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (music, closed) = (root.join("Music"), root.join("Closed"));
    for number in 1..=3 {
        song(&music, number).await;
    }
    song(&closed, 6).await;
    let mut libraries = Vec::new();
    for (name, folder) in [("music", &music), ("closed", &closed)] {
        let library = owner
            .request(
                Method::POST,
                "/v1/admin/libraries",
                Some(&json!({"name":name,"kind":"music",
                    "paths":[{"storage":"local","path":folder}]})),
                201,
            )
            .await["id"]
            .take();
        libraries.push(library.as_str().unwrap().to_owned());
    }
    service.cli(&["user", "grant", "listener", "music"]).await;
    let worker = service.start("worker").await;
    for library in &libraries {
        owner
            .request(
                Method::POST,
                &format!("/v1/admin/libraries/{library}/scans"),
                Some(&json!({})),
                202,
            )
            .await;
    }
    visible_tracks(&db, 4).await;
    worker.stop().await;

    // An address that is not Plex is refused, and the answer is not repeated.
    let refused = owner
        .request(
            Method::POST,
            "/v1/admin/service-servers",
            Some(&json!({"service":"plex","name":"Router","url":other_url})),
            400,
        )
        .await;
    assert_eq!(refused, json!({"code": "not_plex"}));
    for wrong in [
        "ftp://host",
        "http://user:word@host",
        "http://host?x=1",
        "http://host/web",
    ] {
        owner
            .request(
                Method::POST,
                "/v1/admin/service-servers",
                Some(&json!({"service":"plex","name":"Wrong","url":wrong})),
                400,
            )
            .await;
    }
    let body = json!({"service":"plex","name":"Home","url":plex_url});
    api.request(Method::POST, "/v1/admin/service-servers", Some(&body), 403)
        .await;
    // An API token cannot say where the tokens of the accounts go.
    let script = owner
        .request(
            Method::POST,
            "/v1/account/tokens",
            Some(&json!({"name":"script"})),
            201,
        )
        .await;
    let script = Api::bearer(&service, &server, script["token"].as_str().unwrap());
    script.get("/v1/admin/service-servers").await;
    script
        .request(Method::POST, "/v1/admin/service-servers", Some(&body), 403)
        .await;
    // Plain HTTP is for addresses at home.
    for away in ["http://93.184.216.34:32400", "http://[2606:4700::1111]"] {
        let body = json!({"service":"plex","name":"Away","url":away});
        let refused = owner
            .request(Method::POST, "/v1/admin/service-servers", Some(&body), 409)
            .await;
        assert_eq!(refused, json!({"code": "needs_https"}));
    }
    let added = owner
        .request(Method::POST, "/v1/admin/service-servers", Some(&body), 201)
        .await;
    assert_eq!(added["machine_id"], MACHINE);
    let server_id = added["id"].as_str().unwrap();
    owner
        .request(Method::POST, "/v1/admin/service-servers", Some(&body), 409)
        .await;

    // Sign in by PIN. Another account does not see the sign-in.
    let sign_in = api
        .request(
            Method::POST,
            "/v1/services/plex/sign-in",
            Some(&json!({})),
            200,
        )
        .await;
    assert_eq!(sign_in["state"], "waiting");
    assert!(
        sign_in["url"]
            .as_str()
            .unwrap()
            .starts_with("https://app.plex.tv/auth#?")
    );
    let path = format!(
        "/v1/services/plex/sign-in/{}",
        sign_in["id"].as_str().unwrap()
    );
    owner.request(Method::GET, &path, None, 404).await;
    shared.lock().unwrap().allowed = true;
    choose(&api, &path, MACHINE).await;
    eventually("signed in", async || {
        (api.get(&path).await["state"] == "done").then_some(())
    })
    .await;
    // The account token is nowhere, and the server token is sealed.
    let stored: (String, String) =
        sqlx::query_as("SELECT secret,remote_name FROM service_connections WHERE service='plex'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(!stored.0.contains(SERVER_TOKEN) && !stored.0.contains(ACCOUNT_TOKEN));
    assert_eq!(stored.1, "plexer");

    let one = file(&music, 1);
    let two = file(&music, 2);
    let six = file(&closed, 6);
    // In Plex's order: a song twice, one without a file, one of a library that
    // the listener does not see, one that is not here yet.
    let four_path = "/plex/media/Artist/Record/04 Song 4.flac";
    let later = tempfile::tempdir().unwrap();
    song(later.path(), 4).await;
    let four_size = file(later.path(), 4).1;
    let mixed = vec![
        entry(1, 2, Some(&two.0), two.1),
        entry(2, 4, Some(four_path), four_size),
        entry(3, 1, Some(&one.0), one.1),
        entry(4, 2, Some(&two.0), two.1),
        entry(5, 3, None, 0),
        entry(6, 6, Some(&six.0), six.1),
    ];
    set_list(&shared, 10, "Road", mixed.clone());
    set_list(&shared, 11, "Road", vec![entry(7, 1, Some(&one.0), one.1)]);
    set_list(&shared, 12, "Nothing", Vec::new());

    let offered = api.get("/v1/services/plex/lists").await;
    let lists = offered["lists"].as_array().unwrap();
    assert_eq!(lists.len(), 3);
    assert_eq!(lists[2]["reason"], "empty");

    // A preview writes nothing.
    let preview = run(
        &api,
        json!({"preview": true, "lists": [{"remote_id":"10"}]}),
    )
    .await;
    assert_eq!(preview["state"], "done", "{preview}");
    assert_eq!(preview["lists"][0]["read"], 6);
    let run_path = format!("/v1/services/plex/runs/{}", preview["id"].as_str().unwrap());
    owner.request(Method::GET, &run_path, None, 404).await;
    let rows = api.get(&format!("{run_path}/lists/10/items")).await;
    assert_eq!(rows["total"], 6);
    assert_eq!(
        states(&rows),
        ["found", "missing", "found", "found", "found", "missing"]
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM lists WHERE origin='saved'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(count, 0);

    // What stops a read leaves no rows.
    assert_eq!(
        fault(&api, &shared, Fault::Changes, 10).await,
        "remote_changed"
    );
    assert_eq!(
        fault(&api, &shared, Fault::Fails, 10).await,
        "service_unavailable"
    );
    assert_eq!(fault(&api, &shared, Fault::Short, 10).await, "incomplete");
    assert_eq!(
        fault(&api, &shared, Fault::Refused, 10).await,
        "token_refused"
    );
    assert_eq!(
        fault(&api, &shared, Fault::Redirects, 10).await,
        "service_unavailable"
    );
    assert_eq!(fault(&api, &shared, Fault::None, 12).await, "empty");
    assert!(!shared.lock().unwrap().leaked);

    // Two lists of one title, in one run.
    let (road, second) = (Uuid::now_v7(), Uuid::now_v7());
    let done = run(
        &api,
        json!({"preview": false, "lists": [new_list(10, road), new_list(11, second)]}),
    )
    .await;
    assert_eq!(done["state"], "done", "{done}");
    let names: Vec<String> =
        sqlx::query_scalar("SELECT name FROM lists WHERE origin='saved' ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(names, ["Road", "Road (2)"]);
    assert_eq!(
        here(&db, road).await,
        ["Song 2", "Song 1", "Song 2", "Song 3"]
    );
    // The page of the playlist shows the missing entries in their places.
    let page = api
        .get(&format!(
            "/v1/browse?view=playlist&list=playlist-{road}&group=songs"
        ))
        .await;
    assert_eq!(page["missing_count"], 2, "{page}");
    let missing = page["missing"].as_array().unwrap();
    assert_eq!(missing[0]["title"], "Song 4");
    assert_eq!(missing[0]["after_item_id"], page["shelves"]["results"][0]);
    assert_eq!(missing[1]["title"], "Song 6");
    let link_path = format!("/v1/lists/{road}/link");
    let link = api.get(&link_path).await["link"].take();
    assert_eq!(
        (link["found"].as_u64(), link["missing"].as_u64()),
        (Some(4), Some(2))
    );
    owner.request(Method::GET, &link_path, None, 404).await;

    // The missing file arrives, and takes its place without a read of Plex.
    song(&music, 4).await;
    let worker = service.start("worker").await;
    owner
        .request(
            Method::POST,
            &format!("/v1/admin/libraries/{}/scans", libraries[0]),
            Some(&json!({})),
            202,
        )
        .await;
    visible_tracks(&db, 5).await;
    worker.stop().await;
    shared.lock().unwrap().fault = Fault::Refused;
    let worker = service.start("worker").await;
    eventually("the arrived song is in the list", async || {
        (here(&db, road).await == ["Song 2", "Song 4", "Song 1", "Song 2", "Song 3"]).then_some(())
    })
    .await;
    worker.stop().await;
    shared.lock().unwrap().fault = Fault::None;

    // A title that was deleted here is missing, not removed by the listener.
    sqlx::query("DELETE FROM entities WHERE kind='track' AND display_title='Song 3'")
        .execute(&db)
        .await
        .unwrap();
    api.request(Method::POST, &format!("{link_path}/run"), None, 200)
        .await;
    let rows = api.get(&format!("{link_path}/items")).await;
    assert_eq!(
        states(&rows),
        ["found", "found", "found", "found", "missing", "missing"]
    );

    // A large removal waits for a yes.
    set_list(&shared, 10, "Road", vec![entry(3, 1, Some(&one.0), one.1)]);
    let link = api
        .request(Method::POST, &format!("{link_path}/run"), None, 200)
        .await["link"]
        .take();
    assert_eq!(link["waiting"]["reason"], "large_removal");
    assert_eq!(here(&db, road).await.len(), 4);
    let decision = json!({"token": link["waiting"]["token"], "accept": true});
    let link = api
        .request(
            Method::POST,
            &format!("{link_path}/decision"),
            Some(&decision),
            200,
        )
        .await["link"]
        .take();
    assert_eq!(link["waiting"], Value::Null);
    assert_eq!(here(&db, road).await, ["Song 1"]);

    // A server that is away is never an empty list or an empty library.
    let address: String = sqlx::query_scalar("SELECT url FROM service_servers")
        .fetch_one(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE service_servers SET url='http://127.0.0.1:1'")
        .execute(&db)
        .await
        .unwrap();
    let away = api
        .request(Method::GET, "/v1/services/plex/lists", None, 503)
        .await;
    assert_eq!(away, json!({"code": "server_unreachable"}));
    let link = api
        .request(Method::POST, &format!("{link_path}/run"), None, 200)
        .await["link"]
        .take();
    assert_eq!(link["error"], "server_unreachable");
    assert_eq!(link["waiting"], Value::Null);
    assert_eq!(
        fault(&api, &shared, Fault::None, 10).await,
        "server_unreachable"
    );
    assert_eq!(here(&db, road).await, ["Song 1"]);
    // An address that got into the table is checked again before the token goes.
    sqlx::query("UPDATE service_servers SET url='http://93.184.216.34:32400'")
        .execute(&db)
        .await
        .unwrap();
    let refused = api
        .request(Method::GET, "/v1/services/plex/lists", None, 409)
        .await;
    assert_eq!(refused, json!({"code": "needs_https"}));
    sqlx::query("UPDATE service_servers SET url=$1")
        .bind(address)
        .execute(&db)
        .await
        .unwrap();

    // Disconnecting keeps the lists.
    api.request(Method::DELETE, "/v1/services/plex", None, 204)
        .await;
    assert_eq!(api.get(&link_path).await, json!({"link": null}));
    assert_eq!(here(&db, road).await, ["Song 1"]);
    let secrets: i64 = sqlx::query_scalar("SELECT count(*) FROM service_connections")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(secrets, 0);
    // A disconnect while a sign-in is being finished wins. The test holds the
    // account, so that the disconnect waits first and the sign-in behind it.
    shared.lock().unwrap().allowed = false;
    // One code in five seconds for each account.
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    let mut held = db.begin().await.unwrap();
    sqlx::query("SELECT FROM accounts WHERE username='listener' FOR NO KEY UPDATE")
        .execute(&mut *held)
        .await
        .unwrap();
    let sign_in = api
        .request(
            Method::POST,
            "/v1/services/plex/sign-in",
            Some(&json!({})),
            200,
        )
        .await;
    let path = format!(
        "/v1/services/plex/sign-in/{}",
        sign_in["id"].as_str().unwrap()
    );
    let waiting = async |count: i64| {
        eventually("waiting for the account", async || {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname=current_database() AND wait_event_type='Lock'",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            (waiting == count).then_some(())
        })
        .await;
    };
    tokio::join!(
        api.request(Method::DELETE, "/v1/services/plex", None, 204),
        async {
            waiting(1).await;
            shared.lock().unwrap().allowed = true;
            choose(&api, &path, MACHINE).await;
            waiting(2).await;
            held.commit().await.unwrap();
        }
    );
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let secrets: i64 = sqlx::query_scalar("SELECT count(*) FROM service_connections")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(secrets, 0);
    let changes: Vec<String> =
        sqlx::query_scalar("SELECT object_key FROM audit_log WHERE action='service_server.added'")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(changes, [format!("{server_id} {plex_url}")]);
    assert!(!shared.lock().unwrap().leaked);

    server.stop().await;
}

/// Writes that stopped halfway.
async fn unfinished(db: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM list_links WHERE plan IS NOT NULL")
        .fetch_one(db)
        .await
        .unwrap()
}

/// Writing a linked playlist, against the stand-in only.
#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn plex_playlist_write() {
    let shared = Shared::default();
    let (plex_url, most) = stand_in(shared.clone()).await;
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_PLEX_TV_URL", plex_url.clone());
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner_login = service.create_account("owner", true).await;
    let listener_login = service.create_account("listener", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner_login).await;
    let api = Api::login(&service, &server, &listener_login).await;

    let temp = tempfile::tempdir().unwrap();
    let music = temp.path().canonicalize().unwrap().join("Music");
    for number in 1..=5 {
        song(&music, number).await;
    }
    let library = owner
        .request(
            Method::POST,
            "/v1/admin/libraries",
            Some(&json!({"name":"music","kind":"music",
                "paths":[{"storage":"local","path":music}]})),
            201,
        )
        .await["id"]
        .take();
    let library = library.as_str().unwrap();
    service.cli(&["user", "grant", "listener", "music"]).await;
    let worker = service.start("worker").await;
    owner
        .request(
            Method::POST,
            &format!("/v1/admin/libraries/{library}/scans"),
            Some(&json!({})),
            202,
        )
        .await;
    visible_tracks(&db, 5).await;
    worker.stop().await;

    owner
        .request(
            Method::POST,
            "/v1/admin/service-servers",
            Some(&json!({"service":"plex","name":"Home","url":plex_url})),
            201,
        )
        .await;
    shared.lock().unwrap().allowed = true;
    let sign_in = api
        .request(
            Method::POST,
            "/v1/services/plex/sign-in",
            Some(&json!({})),
            200,
        )
        .await;
    let path = format!(
        "/v1/services/plex/sign-in/{}",
        sign_in["id"].as_str().unwrap()
    );
    choose(&api, &path, MACHINE).await;
    eventually("signed in", async || {
        (api.get(&path).await["state"] == "done").then_some(())
    })
    .await;

    // Plex holds all five songs, and one of its playlists holds a title that
    // is not here.
    let files: Vec<(String, u64)> = (1..=5).map(|number| file(&music, number)).collect();
    let song_there = |place: u32, number: u8| {
        let found = &files[usize::from(number) - 1];
        entry(place, number, Some(&found.0), found.1)
    };
    shared.lock().unwrap().catalog = (1..=5).map(|number| song_there(0, number)).collect();
    shared.lock().unwrap().last_entry = 100;
    let original = vec![
        song_there(1, 1),
        song_there(2, 2),
        entry(3, 8, None, 0),
        song_there(4, 3),
    ];
    set_list(&shared, 10, "Road", original);
    let road = Uuid::now_v7();
    let done = run(
        &api,
        json!({"preview": false, "lists": [new_list(10, road)]}),
    )
    .await;
    assert_eq!(done["state"], "done", "{done}");
    let link_path = format!("/v1/lists/{road}/link");
    let write = format!("{link_path}/write");
    let preview = format!("{write}/preview");
    let run_now = async || {
        api.request(Method::POST, &format!("{link_path}/run"), None, 200)
            .await["link"]
            .take()
    };

    // Writing is off until a preview is confirmed: a change here stays here.
    arrange(&db, road, &["Song 3", "Song 1", "Song 4"]).await;
    let link = run_now().await;
    assert_eq!(link["direction"], "in");
    assert_eq!(writes(&shared), 0);
    // That run took the order from Plex again, so the owner sorts once more.
    arrange(&db, road, &["Song 3", "Song 1", "Song 4"]).await;
    // Only its owner, not an administrator.
    owner.request(Method::POST, &preview, None, 404).await;

    // A playlist that held titles and now answers with none is never shown for
    // a yes, and never written.
    let held = std::mem::take(&mut shared.lock().unwrap().lists[0].2);
    let refused = api.request(Method::POST, &preview, None, 409).await;
    assert_eq!(refused, json!({"code":"empty_answer"}));
    let refused = api
        .request(Method::PUT, &write, Some(&json!({"token":"0"})), 409)
        .await;
    assert_eq!(refused, json!({"code":"empty_answer"}));
    assert_eq!(writes(&shared), 0);
    shared.lock().unwrap().lists[0].2 = held;

    let shown = api.request(Method::POST, &preview, None, 200).await;
    assert_eq!(titles(&shown["add"]), ["Song 4"], "{shown}");
    assert_eq!(titles(&shown["remove"]), ["Song 2"]);
    assert!(!shown["move"].as_array().unwrap().is_empty());
    assert!(!shown.to_string().contains(SERVER_TOKEN));
    assert_eq!(writes(&shared), 0);
    let originals = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM service_originals")
            .fetch_one(&db)
            .await
            .unwrap()
    };
    assert_eq!(originals().await, 0);
    let wrong = api
        .request(Method::PUT, &write, Some(&json!({"token":"0"})), 409)
        .await;
    assert_eq!(wrong, json!({"code":"changed"}));
    assert_eq!(writes(&shared), 0);

    // Neither a list made by rules nor one that is closed to the account.
    shared.lock().unwrap().smart = true;
    let refused = api.request(Method::POST, &preview, None, 409).await;
    assert_eq!(refused, json!({"code":"smart_playlist"}));
    shared.lock().unwrap().smart = false;
    shared.lock().unwrap().read_only = true;
    let refused = api.request(Method::POST, &preview, None, 409).await;
    assert_eq!(refused, json!({"code":"read_only"}));
    shared.lock().unwrap().read_only = false;

    let shown = api.request(Method::POST, &preview, None, 200).await;
    let link = api
        .request(
            Method::PUT,
            &write,
            Some(&json!({"token": shown["token"]})),
            200,
        )
        .await["link"]
        .take();
    assert_eq!(link["direction"], "both", "{link}");
    assert!(link["original_at"].is_string());
    // The title that is not here keeps its place after the one before it.
    let agreed = there(&shared, 10);
    assert_eq!(agreed.len(), 4);
    assert!(agreed.contains(&"908".to_owned()) && !agreed.contains(&"902".to_owned()));
    let ours: Vec<&str> = agreed
        .iter()
        .map(String::as_str)
        .filter(|key| *key != "908")
        .collect();
    assert_eq!(ours, ["903", "901", "904"]);
    assert_eq!(here(&db, road).await, ["Song 3", "Song 1", "Song 4"]);
    // A second run has nothing to do.
    let count = writes(&shared);
    run_now().await;
    assert_eq!(writes(&shared), count);

    // Nothing is removed there for a title that the account may not see.
    sqlx::query("UPDATE entities SET min_age=18 WHERE kind='track' AND display_title='Song 1'")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE accounts SET max_age=12 WHERE username='listener'")
        .execute(&db)
        .await
        .unwrap();
    // Heya hears of a limit written past it with the next read.
    api.get("/v1/services").await;
    run_now().await;
    assert_eq!(
        writes(&shared),
        count,
        "{:?}",
        shared.lock().unwrap().writes
    );
    sqlx::query("UPDATE accounts SET max_age=NULL WHERE username='listener'")
        .execute(&db)
        .await
        .unwrap();

    // Nothing is written while the storage does not answer.
    arrange(&db, road, &["Song 3", "Song 4"]).await;
    let away = music.with_extension("away");
    fs::rename(&music, &away).unwrap();
    assert_eq!(run_now().await["error"], "storage_unavailable");
    let refused = api.request(Method::POST, &preview, None, 409).await;
    assert_eq!(refused, json!({"code":"storage_unavailable"}));
    // An empty folder in its place is no answer either.
    fs::create_dir(&music).unwrap();
    assert_eq!(run_now().await["error"], "storage_unavailable");
    fs::remove_dir(&music).unwrap();
    fs::rename(&away, &music).unwrap();
    // Nor while a scan holds files back.
    sqlx::query(
        "INSERT INTO scan_missing(file_id,library_path_id,job_id,reason)
         SELECT id,library_path_id,1,'held' FROM library_files LIMIT 1",
    )
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(run_now().await["error"], "storage_unavailable");
    sqlx::query("DELETE FROM scan_missing")
        .execute(&db)
        .await
        .unwrap();
    // Nor when the server does not answer.
    let address: String = sqlx::query_scalar("SELECT url FROM service_servers")
        .fetch_one(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE service_servers SET url='http://127.0.0.1:1'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(run_now().await["error"], "server_unreachable");
    sqlx::query("UPDATE service_servers SET url=$1")
        .bind(address)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(writes(&shared), count);

    // A change on both sides: what was added there comes here, what was
    // removed here goes there.
    {
        let mut plex = shared.lock().unwrap();
        plex.updated += 1;
        plex.lists[0].2.push(song_there(50, 5));
    }
    let link = run_now().await;
    assert_eq!(link["error"], Value::Null, "{link}");
    assert_eq!(here(&db, road).await, ["Song 3", "Song 4", "Song 5"]);
    let now = there(&shared, 10);
    assert!(!now.contains(&"901".to_owned()), "{now:?}");
    assert!(now.contains(&"905".to_owned()) && now.contains(&"908".to_owned()));
    assert_eq!(writes(&shared), count + 1);

    // A large removal waits, with the titles in the preview.
    let count = writes(&shared);
    arrange(&db, road, &["Song 3"]).await;
    let link = run_now().await;
    assert_eq!(link["waiting"]["reason"], "large_removal", "{link}");
    assert_eq!(writes(&shared), count);
    let shown = api.request(Method::POST, &preview, None, 200).await;
    assert_eq!(shown["token"], link["waiting"]["token"]);
    assert_eq!(titles(&shown["remove"]), ["Song 4", "Song 5"]);
    // A yes counts for these songs, not for as many others.
    arrange(&db, road, &["Song 5"]).await;
    let yes = json!({"token": link["waiting"]["token"], "accept": true});
    let refused = api
        .request(
            Method::POST,
            &format!("{link_path}/decision"),
            Some(&yes),
            409,
        )
        .await;
    assert_eq!(refused, json!({"code":"changed"}));
    assert_eq!(writes(&shared), count);
    let link = api.get(&link_path).await["link"].take();
    assert_ne!(link["waiting"]["token"], yes["token"]);
    // A no turns writing off.
    let refusal = json!({"token": link["waiting"]["token"], "accept": false});
    let link = api
        .request(
            Method::POST,
            &format!("{link_path}/decision"),
            Some(&refusal),
            200,
        )
        .await["link"]
        .take();
    assert_eq!(link["direction"], "in");
    assert_eq!(writes(&shared), count);

    // Back to what it was before the first write. The owner has another order
    // here by then.
    arrange(&db, road, &["Song 3", "Song 5", "Song 1"]).await;
    let count = writes(&shared);
    let back = format!("{link_path}/original");
    owner
        .request(Method::POST, &format!("{back}/preview"), None, 404)
        .await;
    let shown = api
        .request(Method::POST, &format!("{back}/preview"), None, 200)
        .await;
    assert_eq!(titles(&shown["add"]), ["Song 1", "Song 2"], "{shown}");
    assert_eq!(writes(&shared), count);
    let link = api
        .request(
            Method::PUT,
            &back,
            Some(&json!({"token": shown["token"]})),
            200,
        )
        .await["link"]
        .take();
    assert_eq!(there(&shared, 10), ["901", "902", "908", "903"]);
    assert_eq!(link["direction"], "in");
    assert_eq!(link["original_at"], Value::Null);
    assert_eq!(originals().await, 0);

    // The hourly follow finds Plex as it was put back, and leaves the list
    // here as it is.
    let count = writes(&shared);
    let listed = shared.lock().unwrap().listed;
    let worker = service.start("worker").await;
    eventually("followed", async || {
        (shared.lock().unwrap().listed > listed).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    worker.stop().await;
    assert_eq!(here(&db, road).await, ["Song 3", "Song 5", "Song 1"]);
    // A sync by hand, as after a change in Plex, takes the order from Plex.
    // What was removed here stays removed.
    run_now().await;
    assert_eq!(here(&db, road).await, ["Song 1", "Song 3", "Song 5"]);
    assert_eq!(writes(&shared), count);

    assert_eq!(most.load(SeqCst), 1);
    assert!(!shared.lock().unwrap().leaked);

    // A playlist of its own for what stops a write: songs 1 to 3 there, and 4,
    // 3, 1 here. Turning writing on then takes a removal, an addition and two
    // moves.
    let numbers = |keys: &[u8]| -> Vec<String> { keys.iter().map(|n| format!("90{n}")).collect() };
    let names = |keys: &[u8]| -> Vec<String> { keys.iter().map(|n| format!("Song {n}")).collect() };
    let link_new = async |api: &Api<'_>| {
        let old: Option<Uuid> =
            sqlx::query_scalar("SELECT list_id FROM list_links WHERE remote_id='20'")
                .fetch_optional(&db)
                .await
                .unwrap();
        if let Some(old) = old {
            api.request(Method::DELETE, &format!("/v1/lists/{old}/link"), None, 204)
                .await;
        }
        // The plan goes with the link.
        assert_eq!(unfinished(&db).await, 0);
        let rows = vec![song_there(1, 1), song_there(2, 2), song_there(3, 3)];
        set_list(&shared, 20, "Stops", rows);
        let list = Uuid::now_v7();
        let done = run(
            api,
            json!({"preview": false, "lists": [new_list(20, list)]}),
        )
        .await;
        assert_eq!(done["state"], "done", "{done}");
        arrange(&db, list, &["Song 4", "Song 3", "Song 1"]).await;
        (list, format!("/v1/lists/{list}/link"))
    };
    let shown = async |api: &Api<'_>, request: &str| {
        let preview = format!("{request}/preview");
        let shown = api.request(Method::POST, &preview, None, 200).await;
        json!({"token": shown["token"]})
    };

    // A request that is dropped halfway still ends the write.
    let (_, path) = link_new(&api).await;
    let write = format!("{path}/write");
    let token = shown(&api, &write).await;
    shared.lock().unwrap().slow = true;
    let dropped = tokio::time::timeout(
        Duration::from_millis(900),
        api.request(Method::PUT, &write, Some(&token), 200),
    )
    .await;
    assert!(dropped.is_err());
    eventually("the write ended", async || {
        (api.get(&path).await["link"]["direction"] == "both").then_some(())
    })
    .await;
    shared.lock().unwrap().slow = false;
    assert_eq!(there(&shared, 20), numbers(&[4, 3, 1]));

    // A server that is killed after any change: the next run ends the write,
    // with nothing twice and nothing lost.
    let mut server = server;
    // Ask for a write and kill the server after its change `at`.
    macro_rules! killed {
        ($request:expr, $token:expr, $at:expr, $api:expr) => {{
            let stop = writes(&shared) + $at;
            shared.lock().unwrap().hang_at = Some(stop);
            tokio::select! {
                _ = $api.request(Method::PUT, $request, Some($token), 200) => {
                    panic!("answered before change {}", $at)
                }
                _ = eventually("the change was made", async || {
                    (writes(&shared) == stop).then_some(())
                }) => {}
            }
        }};
    }
    for (back, changes) in [(false, 4), (true, 3)] {
        for at in 1..=changes {
            let (list, path) = {
                let api = Api::login(&service, &server, &listener_login).await;
                let (list, path) = link_new(&api).await;
                let mut request = format!("{path}/write");
                let mut token = shown(&api, &request).await;
                if back {
                    api.request(Method::PUT, &request, Some(&token), 200).await;
                    request = format!("{path}/original");
                    token = shown(&api, &request).await;
                }
                killed!(&request, &token, at, api);
                (list, path)
            };
            server.crash();
            shared.lock().unwrap().hang_at = None;
            server = service.start("serve").await;
            let api = Api::login(&service, &server, &listener_login).await;
            let link = api
                .request(Method::POST, &format!("{path}/run"), None, 200)
                .await["link"]
                .take();
            let case = format!("back {back}, after change {at}");
            let (keys, direction): (&[u8], &str) = if back {
                (&[1, 2, 3], "in")
            } else {
                (&[4, 3, 1], "both")
            };
            assert_eq!(link["error"], Value::Null, "{case}");
            assert_eq!(there(&shared, 20), numbers(keys), "{case}");
            assert_eq!(here(&db, list).await, names(&[4, 3, 1]), "{case}");
            assert_eq!(link["direction"], direction, "{case}");
            assert_eq!(unfinished(&db).await, 0, "{case}");
        }
    }

    // A playlist that was changed in Plex after the stop is left alone, and so
    // is one while the storage does not answer.
    let (list, path) = {
        let api = Api::login(&service, &server, &listener_login).await;
        let (list, path) = link_new(&api).await;
        let request = format!("{path}/write");
        let token = shown(&api, &request).await;
        killed!(&request, &token, 1, api);
        (list, path)
    };
    server.crash();
    shared.lock().unwrap().hang_at = None;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &listener_login).await;
    let run_path = format!("{path}/run");
    let run_now = async || api.request(Method::POST, &run_path, None, 200).await["link"].take();
    let count = writes(&shared);

    // A plan of another version is not guessed at.
    let version = async |version: i32| {
        sqlx::query("UPDATE list_links SET plan=jsonb_set(plan,'{version}',to_jsonb($1)) WHERE plan IS NOT NULL")
            .bind(version)
            .execute(&db)
            .await
            .unwrap();
    };
    version(0).await;
    let link = run_now().await;
    assert_eq!(link["waiting"]["reason"], "remote_changed", "{link}");
    assert_eq!((writes(&shared), unfinished(&db).await), (count, 1));
    version(1).await;

    let away = music.with_extension("away");
    fs::rename(&music, &away).unwrap();
    assert_eq!(run_now().await["error"], "storage_unavailable");
    fs::rename(&away, &music).unwrap();
    assert_eq!((writes(&shared), unfinished(&db).await), (count, 1));
    let preview = format!("{path}/write/preview");
    let refused = api.request(Method::POST, &preview, None, 409).await;
    assert_eq!(refused, json!({"code":"write_unfinished"}));

    {
        let mut plex = shared.lock().unwrap();
        plex.updated += 1;
        let list = plex.lists.iter_mut().find(|list| list.0 == 20).unwrap();
        list.2.push(song_there(60, 5));
    }
    let link = run_now().await;
    assert_eq!(link["waiting"]["reason"], "remote_changed", "{link}");
    assert_eq!((writes(&shared), unfinished(&db).await), (count, 1));
    let decision = format!("{path}/decision");
    let yes = json!({"token": link["waiting"]["token"], "accept": true});
    let refused = api.request(Method::POST, &decision, Some(&yes), 409).await;
    assert_eq!(refused, json!({"code":"remote_changed"}));
    let no = json!({"token": link["waiting"]["token"], "accept": false});
    let link = api.request(Method::POST, &decision, Some(&no), 200).await["link"].take();
    assert_eq!(link["waiting"], Value::Null);
    assert_eq!(link["direction"], "in");
    assert_eq!((writes(&shared), unfinished(&db).await), (count, 0));
    // The follow afterwards takes nothing out of the list here.
    run_now().await;
    let songs = here(&db, list).await;
    for song in names(&[1, 3, 4, 5]) {
        assert!(songs.contains(&song), "{songs:?}");
    }
    assert_eq!(writes(&shared), count);
    server.stop().await;
}

#[tokio::test]
async fn plex_sign_in() {
    let shared = Shared::default();
    let (plex_url, _) = stand_in(shared.clone()).await;
    let other = Shared::default();
    other.lock().unwrap().machine = Some("another-machine");
    let (_keep, _) = stand_in(other.clone()).await;
    let (port, wrong) = (shared.lock().unwrap().port, other.lock().unwrap().port);
    // A port where nothing listens.
    let dead = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let offers = |ports: &[u16]| {
        let mut shared_one = offered("gone-machine", "Gone", &[dead]);
        shared_one["owned"] = json!(false);
        shared_one["sourceTitle"] = json!("friend");
        json!([
            {"clientIdentifier": "a-player", "provides": "player", "accessToken": "other"},
            shared_one,
            // The same machine as somebody shares it: the own entry wins.
            {"clientIdentifier": MACHINE, "name": "Shared", "provides": "server",
             "accessToken": "other", "owned": false, "connections": []},
            offered(MACHINE, "Home", ports),
        ])
    };
    {
        let mut plex = shared.lock().unwrap();
        plex.offers = Some(offers(&[dead, wrong, port]));
        plex.allowed = true;
    }

    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_PLEX_TV_URL", plex_url.clone());
    service.setting("HEYA_PLEX_SIGN_IN_SECONDS", "15");
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner_login = service.create_account("owner", true).await;
    let listener_login = service.create_account("listener", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner_login).await;
    let api = Api::login(&service, &server, &listener_login).await;
    let pause = || tokio::time::sleep(std::time::Duration::from_secs(5));
    let start = async |api: &Api<'_>| {
        let sign_in = api
            .request(
                Method::POST,
                "/v1/services/plex/sign-in",
                Some(&json!({})),
                200,
            )
            .await;
        let path = format!(
            "/v1/services/plex/sign-in/{}",
            sign_in["id"].as_str().unwrap()
        );
        eventually("to choose", async || {
            (api.get(&path).await["state"] == "choose").then_some(())
        })
        .await;
        path
    };
    let pick = async |api: &Api<'_>, path: &str, machine: &str, status: u16| {
        api.request(
            Method::POST,
            &format!("{path}/server"),
            Some(&json!({"machine_id": machine})),
            status,
        )
        .await
    };
    let ended = async |api: &Api<'_>, path: &str| {
        eventually("an answer", async || {
            let state = api.get(path).await;
            (state["state"] != "connecting").then_some(state)
        })
        .await
    };
    let stored = async || {
        sqlx::query_scalar::<_, String>("SELECT url FROM service_servers")
            .fetch_all(&db)
            .await
            .unwrap()
    };

    // Another account adds no server.
    let path = start(&api).await;
    let list = api.get(&path).await["servers"].take();
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert_eq!(list[0]["name"], "Home");
    assert_eq!(list[0]["reason"], "ask_admin");
    assert_eq!(list[1]["owner"], "friend");
    let refused = pick(&api, &path, MACHINE, 409).await;
    assert_eq!(refused, json!({"code": "ask_admin"}));
    assert!(stored().await.is_empty());

    // An administrator does. A failed choice leaves the other ones.
    let path = start(&owner).await;
    assert_eq!(owner.get(&path).await["servers"][0]["reason"], Value::Null);
    pick(&owner, &path, "gone-machine", 200).await;
    let state = ended(&owner, &path).await;
    assert_eq!(state["state"], "choose");
    assert_eq!(state["error"], "server_unreachable");
    pick(&owner, &path, MACHINE, 200).await;
    assert_eq!(ended(&owner, &path).await["state"], "done");
    let good = format!("http://127.0.0.1:{port}");
    assert_eq!(stored().await, std::slice::from_ref(&good));

    pause().await;
    let path = start(&api).await;
    assert_eq!(api.get(&path).await["servers"][0]["known"], true);
    pick(&api, &path, MACHINE, 200).await;
    assert_eq!(ended(&api, &path).await["state"], "done");

    // The stored address is dead: only an administrator moves the server.
    let old = format!("http://127.0.0.1:{dead}");
    sqlx::query("UPDATE service_servers SET url=$1")
        .bind(&old)
        .execute(&db)
        .await
        .unwrap();
    pause().await;
    let path = start(&api).await;
    pick(&api, &path, MACHINE, 200).await;
    assert_eq!(ended(&api, &path).await["error"], "server_unreachable");
    assert_eq!(stored().await, [old]);
    let path = start(&owner).await;
    pick(&owner, &path, MACHINE, 200).await;
    assert_eq!(ended(&owner, &path).await["state"], "done");
    assert_eq!(stored().await, [good]);

    // Another machine answers where the chosen one should.
    sqlx::query("DELETE FROM service_servers")
        .execute(&db)
        .await
        .unwrap();
    shared.lock().unwrap().offers = Some(offers(&[wrong]));
    pause().await;
    let path = start(&owner).await;
    pick(&owner, &path, MACHINE, 200).await;
    assert_eq!(ended(&owner, &path).await["error"], "wrong_machine");
    assert!(stored().await.is_empty());

    // The code runs out, and no token is left to choose with.
    eventually("expired", async || {
        (owner.get(&path).await["state"] == "expired").then_some(())
    })
    .await;
    pick(&owner, &path, MACHINE, 404).await;

    // No token was sent to a server before it gave its machine ID, and none
    // is in the log.
    assert!(!shared.lock().unwrap().leaked);
    assert!(!other.lock().unwrap().leaked);
    let log = server.log();
    assert!(!log.contains(ACCOUNT_TOKEN) && !log.contains(SERVER_TOKEN));
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn plex_reads_the_songs_once_for_a_run() {
    let shared = Shared::default();
    let (plex_url, _) = stand_in(shared.clone()).await;
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_TEST_FAST_PASSES", "1");
    service.setting("HEYA_PLEX_TV_URL", plex_url.clone());
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner_login = service.create_account("owner", true).await;
    let listener_login = service.create_account("listener", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner_login).await;
    let api = Api::login(&service, &server, &listener_login).await;

    let temp = tempfile::tempdir().unwrap();
    let music = temp.path().canonicalize().unwrap().join("Music");
    for number in 1..=5 {
        song(&music, number).await;
    }
    let library = owner
        .request(
            Method::POST,
            "/v1/admin/libraries",
            Some(&json!({"name":"music","kind":"music",
                "paths":[{"storage":"local","path":music}]})),
            201,
        )
        .await["id"]
        .take();
    let library = library.as_str().unwrap();
    service.cli(&["user", "grant", "listener", "music"]).await;
    let worker = service.start("worker").await;
    owner
        .request(
            Method::POST,
            &format!("/v1/admin/libraries/{library}/scans"),
            Some(&json!({})),
            202,
        )
        .await;
    visible_tracks(&db, 5).await;
    worker.stop().await;

    owner
        .request(
            Method::POST,
            "/v1/admin/service-servers",
            Some(&json!({"service":"plex","name":"Home","url":plex_url})),
            201,
        )
        .await;
    shared.lock().unwrap().allowed = true;
    let sign_in = api
        .request(
            Method::POST,
            "/v1/services/plex/sign-in",
            Some(&json!({})),
            200,
        )
        .await;
    let path = format!(
        "/v1/services/plex/sign-in/{}",
        sign_in["id"].as_str().unwrap()
    );
    choose(&api, &path, MACHINE).await;
    eventually("signed in", async || {
        (api.get(&path).await["state"] == "done").then_some(())
    })
    .await;

    // Twenty lists whose entries have no path, so that only names place them.
    for list in 1..=20 {
        let entries = (1..=5).map(|number| entry(number, number as u8, None, 0));
        set_list(&shared, list, &format!("List {list}"), entries.collect());
    }
    let reads = || {
        server
            .log()
            .matches("reading the songs to match by name")
            .count()
    };
    assert_eq!(reads(), 0);
    let lists: Vec<Value> = (1..=20)
        .map(|list| json!({"remote_id": list.to_string()}))
        .collect();
    let began = std::time::Instant::now();
    let done = run(&api, json!({"preview": true, "lists": lists})).await;
    println!(
        "20 lists in {} ms, songs read {} times",
        began.elapsed().as_millis(),
        reads()
    );
    assert_eq!(done["state"], "done");
    for list in done["lists"].as_array().unwrap() {
        assert_eq!(list["found"], 5);
    }
    assert_eq!(reads(), 1);

    // A song that gets its right title long after it was added: the looks
    // through new songs pass it by, the weekly look through all finds it.
    let wanted = vec![entry(1, 9, None, 0)];
    set_list(&shared, 30, "Late", wanted);
    let late = Uuid::new_v4();
    run(
        &api,
        json!({"preview": false, "lists": [new_list(30, late)]}),
    )
    .await;
    assert_eq!(here(&db, late).await, Vec::<String>::new());
    let _worker = service.start("worker").await;
    let looked = async || {
        sqlx::query_scalar::<_, String>(
            "SELECT value FROM config WHERE key='playlist_songs_looked'",
        )
        .fetch_optional(&db)
        .await
        .unwrap()
    };
    let first = eventually("looked through all songs", &looked).await;
    let open = first.split('|').nth(1).unwrap().to_owned();
    // As if the last look was after every song here was added.
    let ahead = (chrono::Utc::now() + chrono::TimeDelta::days(2)).timestamp_millis();
    let part = format!(
        "{}|{open}|{}",
        Uuid::from_u128((ahead as u128) << 80),
        chrono::Utc::now().timestamp_millis()
    );
    let remember = async |value: &str| {
        sqlx::query("UPDATE config SET value=$1 WHERE key='playlist_songs_looked'")
            .bind(value)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("UPDATE task_runs SET finished_at=clock_timestamp() WHERE record_type='task' AND added_count>0")
            .execute(&db)
            .await
            .unwrap();
    };
    sqlx::query("UPDATE entities SET display_title='Song 9' WHERE display_title='Song 5'")
        .execute(&db)
        .await
        .unwrap();
    remember(&part).await;
    crate::support::eventually_within(
        std::time::Duration::from_secs(90),
        std::time::Duration::from_millis(250),
        "looked through the new songs",
        async || looked().await.filter(|now| *now != part),
    )
    .await;
    assert_eq!(here(&db, late).await, Vec::<String>::new());
    let week_old = format!("{}|{open}|0", Uuid::from_u128((ahead as u128) << 80));
    remember(&week_old).await;
    crate::support::eventually_within(
        std::time::Duration::from_secs(90),
        std::time::Duration::from_millis(250),
        "the song is in the list",
        async || (here(&db, late).await == ["Song 9"]).then_some(()),
    )
    .await;

    // A server that is killed goes on with an import, says of a preview that it
    // was interrupted, and leaves alone what the person stopped.
    let start = async |api: &Api<'_>, body: Value| {
        api.request(Method::POST, "/v1/services/plex/runs", Some(&body), 202)
            .await["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let held_at = async |api: &Api<'_>, run: &str| {
        let path = format!("/v1/services/plex/runs/{run}");
        eventually("the third list is read", async || {
            (api.get(&path).await["lists"][2]["state"] == "reading").then_some(())
        })
        .await;
    };
    let ended = async |api: &Api<'_>, run: &str| {
        let path = format!("/v1/services/plex/runs/{run}");
        eventually("run finished", async || {
            let run = api.get(&path).await;
            (run["state"] != "running").then_some(run)
        })
        .await
    };
    let five = || -> Vec<Value> { (1..=5).map(|list| new_list(list, Uuid::now_v7())).collect() };
    let lists_here = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM lists WHERE origin='saved'")
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let row = async || -> (String, Option<String>, i32) {
        sqlx::query_as("SELECT state,error,starts FROM account_imports WHERE source='plex_lists'")
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let before = lists_here().await;

    shared.lock().unwrap().hold = Some(3);
    let run = start(&api, json!({"preview": false, "lists": five()})).await;
    held_at(&api, &run).await;
    drop(api);
    drop(owner);
    server.crash();
    shared.lock().unwrap().hold = None;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &listener_login).await;
    let done = ended(&api, &run).await;
    assert_eq!(done["state"], "done", "{done}");
    for list in done["lists"].as_array().unwrap() {
        assert_eq!(list["state"], "done", "{done}");
        // One song was renamed above.
        assert_eq!(list["found"], 4, "{done}");
        assert!(list["list_id"].is_string(), "{done}");
    }
    assert_eq!(lists_here().await, before + 5);
    assert_eq!(row().await.0, "done");

    shared.lock().unwrap().hold = Some(3);
    let lists: Vec<Value> = (1..=5)
        .map(|list| json!({"remote_id": list.to_string()}))
        .collect();
    let run = start(&api, json!({"preview": true, "lists": lists})).await;
    held_at(&api, &run).await;
    drop(api);
    server.crash();
    shared.lock().unwrap().hold = None;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &listener_login).await;
    let gone = ended(&api, &run).await;
    assert_eq!(gone["state"], "failed", "{gone}");
    assert_eq!(gone["lists"][0]["error"], "interrupted", "{gone}");

    shared.lock().unwrap().hold = Some(3);
    let run = start(&api, json!({"preview": false, "lists": five()})).await;
    held_at(&api, &run).await;
    let stop = format!("/v1/services/plex/runs/{run}/stop");
    api.request(Method::POST, &stop, None, 200).await;
    drop(api);
    server.stop().await;
    let stopped_with = lists_here().await;
    shared.lock().unwrap().hold = None;
    let server = service.start("serve").await;
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert_eq!(row().await.0, "stopped");
    assert_eq!(lists_here().await, stopped_with);
    server.stop().await;

    // Killed after a list was written and before the run kept that: the next
    // server writes the same list again, not a second one.
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &listener_login).await;
    let count = async |table: &str| -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let (lists_before, items_before) = (count("lists").await, count("list_items").await);
    shared.lock().unwrap().hold = Some(8);
    let lists: Vec<Value> = (6..=10)
        .map(|list| new_list(list, Uuid::now_v7()))
        .collect();
    let run = start(&api, json!({"preview": false, "lists": lists})).await;
    held_at(&api, &run).await;
    let mut blocked = db.begin().await.unwrap();
    sqlx::query("LOCK TABLE account_imports IN EXCLUSIVE MODE")
        .execute(&mut *blocked)
        .await
        .unwrap();
    shared.lock().unwrap().hold = None;
    eventually(
        "the list is written and the run waits to keep it",
        async || {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks
             WHERE NOT granted AND relation='account_imports'::regclass
               AND database=(SELECT oid FROM pg_database WHERE datname=current_database())",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            (waiting > 0 && count("lists").await == lists_before + 3).then_some(())
        },
    )
    .await;
    drop(api);
    server.crash();
    // The statement that waits would still be kept by the database.
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_locks
         WHERE NOT granted AND relation='account_imports'::regclass
           AND database=(SELECT oid FROM pg_database WHERE datname=current_database())",
    )
    .execute(&db)
    .await
    .unwrap();
    blocked.rollback().await.unwrap();
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &listener_login).await;
    let done = ended(&api, &run).await;
    assert_eq!(done["state"], "done", "{done}");
    assert_eq!(count("lists").await, lists_before + 5);
    assert_eq!(count("list_items").await, items_before + 5 * 4);

    // A row that cannot be read is ended, and does not stop the others.
    sqlx::query(
        "UPDATE account_imports SET state='running',starts=0,place='{\"x\":1}'
         WHERE source='plex_lists'",
    )
    .execute(&db)
    .await
    .unwrap();
    eventually("the unreadable row is ended", async || {
        (row().await.1.as_deref() == Some("interrupted")).then_some(())
    })
    .await;
    server.stop().await;
}

/// What the user watched and listened to, brought over once, against the
/// stand-in only.
#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn plex_play_state() {
    let shared = Shared::default();
    let (plex_url, _) = stand_in(shared.clone()).await;
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_PLEX_TV_URL", plex_url.clone());
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner_login = service.create_account("owner", true).await;
    let listener_login = service.create_account("listener", false).await;
    let server = service.start("serve").await;
    let owner = Api::login(&service, &server, &owner_login).await;
    let api = Api::login(&service, &server, &listener_login).await;

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let (music, films) = (base.join("Music"), base.join("Films"));
    for number in 1..=4 {
        song(&music, number).await;
    }
    fs::create_dir_all(films.join("Harbor (2001)")).unwrap();
    let film = films.join("Harbor (2001)/Harbor (2001).mkv");
    ffmpeg(
        &["-f", "lavfi", "-i", "testsrc=size=64x64:duration=30"],
        &film,
    )
    .await;
    let worker = service.start("worker").await;
    for (name, kind, path) in [("music", "music", &music), ("films", "movies", &films)] {
        let library = owner
            .request(
                Method::POST,
                "/v1/admin/libraries",
                Some(&json!({"name":name,"kind":kind,
                    "paths":[{"storage":"local","path":path}]})),
                201,
            )
            .await["id"]
            .take();
        service.cli(&["user", "grant", "listener", name]).await;
        owner
            .request(
                Method::POST,
                &format!("/v1/admin/libraries/{}/scans", library.as_str().unwrap()),
                Some(&json!({})),
                202,
            )
            .await;
    }
    visible_tracks(&db, 4).await;
    eventually("the film is there", async || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM entity_files m JOIN entities e ON e.id=m.entity_id
             WHERE e.kind='movie' AND e.available",
        )
        .fetch_one(&db)
        .await
        .ok()
        .filter(|&n| n == 1)
    })
    .await;
    worker.stop().await;

    owner
        .request(
            Method::POST,
            "/v1/admin/service-servers",
            Some(&json!({"service":"plex","name":"Home","url":plex_url})),
            201,
        )
        .await;
    shared.lock().unwrap().allowed = true;
    let sign_in = api
        .request(
            Method::POST,
            "/v1/services/plex/sign-in",
            Some(&json!({})),
            200,
        )
        .await;
    let path = format!(
        "/v1/services/plex/sign-in/{}",
        sign_in["id"].as_str().unwrap()
    );
    choose(&api, &path, MACHINE).await;
    eventually("signed in", async || {
        (api.get(&path).await["state"] == "done").then_some(())
    })
    .await;

    // Song 1: three plays, two with a date. Song 2: one play, and it was
    // played here later. Song 3: a count alone. Song 4: never played. One
    // title is not here. The film was stopped halfway in 2020.
    const LAST: i64 = 1_700_000_000;
    let there = |number: u8, count: i64| {
        let found = file(&music, number);
        let mut row = entry(0, number, Some(&found.0), found.1);
        row["viewCount"] = json!(count);
        row["lastViewedAt"] = json!(LAST);
        row
    };
    let mut gone = entry(0, 8, None, 0);
    gone["title"] = json!("Elsewhere");
    gone["viewCount"] = json!(1);
    let size = fs::metadata(&film).unwrap().len();
    let film_there = json!({
        "type": "movie", "ratingKey": "700", "title": "Harbor", "duration": 30_000,
        "viewOffset": 12_000, "lastViewedAt": 1_600_000_000,
        "Media": [{"Part": [{"file": "/plex/media/Harbor (2001)/Harbor (2001).mkv",
            "size": size}]}],
    });
    {
        let mut plex = shared.lock().unwrap();
        plex.catalog = vec![there(1, 3), there(2, 1), there(3, 2), gone, film_there];
        plex.history = vec![
            ("901".into(), LAST),
            ("902".into(), LAST),
            ("901".into(), LAST - 5_000),
        ];
    }
    let account: Uuid = sqlx::query_scalar("SELECT id FROM accounts WHERE username='listener'")
        .fetch_one(&db)
        .await
        .unwrap();
    // Song 1 was also heard by ListenBrainz, which keeps the start.
    sqlx::query(
        "INSERT INTO play_events(account_id,entity_id,started_at,last_at,completed,
             device_name,source,scrobbled_at,lastfm_sent_at)
         SELECT $1,id,to_timestamp($2),to_timestamp($2),true,'ListenBrainz','listenbrainz',
             now(),now() FROM entities WHERE kind='track' AND display_title='Song 1'",
    )
    .bind(account)
    .bind((LAST - 5_012) as f64)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO account_items(account_id,entity_id,position_unit,play_count,finished,
             last_played_at)
         SELECT $1,id,'ms',1,true,to_timestamp($2) FROM entities
         WHERE kind='track' AND display_title='Song 1'",
    )
    .bind(account)
    .bind((LAST - 5_012) as f64)
    .execute(&db)
    .await
    .unwrap();
    // Song 2 was marked unwatched here after its last play in Plex.
    sqlx::query(
        "INSERT INTO account_items(account_id,entity_id,position_unit,play_count,finished)
         SELECT $1,id,'ms',0,false FROM entities WHERE kind='track' AND display_title='Song 2'",
    )
    .bind(account)
    .execute(&db)
    .await
    .unwrap();

    let state = async || {
        sqlx::query_as::<_, (String, i64, bool, i32)>(
            "SELECT e.display_title,p.position,p.finished,p.play_count
             FROM account_items p JOIN entities e ON e.id=p.entity_id
             WHERE p.position_unit IS NOT NULL AND p.account_id=$1 ORDER BY 1",
        )
        .bind(account)
        .fetch_all(&db)
        .await
        .unwrap()
    };
    let plays = async || -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT e.display_title,p.source FROM play_events p
             JOIN entities e ON e.id=p.entity_id WHERE p.account_id=$1 ORDER BY 1,2",
        )
        .bind(account)
        .fetch_all(&db)
        .await
        .unwrap()
    };
    let before = state().await;
    let preview = async || {
        let started = api
            .request(Method::POST, "/v1/services/plex/plays/preview", None, 202)
            .await;
        let path = format!(
            "/v1/services/plex/plays/preview/{}",
            started["id"].as_str().unwrap()
        );
        let done = eventually("read", async || {
            let job = api.get(&path).await;
            (job["state"] == "ready" || job["state"] == "failed").then_some(job)
        })
        .await;
        (path, done)
    };
    // A preview locks nothing: it is read while a place is being saved.
    let mut saving = db.begin().await.unwrap();
    sqlx::query("SELECT FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(account)
        .execute(&mut *saving)
        .await
        .unwrap();
    sqlx::query(
        "SELECT FROM account_items WHERE position_unit IS NOT NULL AND account_id=$1 FOR UPDATE",
    )
    .bind(account)
    .execute(&mut *saving)
    .await
    .unwrap();
    let (job, read) = preview().await;
    saving.rollback().await.unwrap();
    assert_eq!(read["state"], "ready", "{read}");
    assert_eq!(read["history"], true, "{read}");
    let movie = &read["kinds"][0];
    let songs = &read["kinds"][1];
    assert_eq!(
        (movie["found"].as_i64(), movie["resume"].as_i64()),
        (Some(1), Some(1))
    );
    for (name, number) in [
        ("found", 3),
        ("missing", 1),
        ("watched", 1),
        // Song 1's other date and Song 2's one.
        ("plays_dated", 2),
        // Three in Plex, two here with a date; two counted alone for Song 3.
        ("plays_only_counted", 3),
        ("newer_here", 1),
        ("resume", 0),
    ] {
        assert_eq!(songs[name], number, "{name} {read}");
    }
    // The preview wrote nothing.
    assert_eq!(state().await, before);
    assert_eq!(plays().await.len(), 1);
    let rows = api.get(&format!("{job}/items?filter=missing")).await;
    assert_eq!(rows["total"], 1, "{rows}");

    let import = async |job: &str| {
        api.request(
            Method::POST,
            &format!("{job}/import"),
            Some(&json!({"kinds":["movie","track"]})),
            202,
        )
        .await;
        eventually("imported", async || {
            let job = api.get(job).await;
            (job["state"] == "done").then_some(job)
        })
        .await
    };
    let imported = import(&job).await;
    // The import does what the preview said.
    assert_eq!(imported["kinds"][0], read["kinds"][0]);
    assert_eq!(imported["kinds"][1], read["kinds"][1]);
    let after = state().await;
    let expected = [
        ("Harbor", 12_000, false, 0),
        ("Song 1", 0, true, 3),
        ("Song 2", 0, false, 1),
        ("Song 3", 0, true, 2),
    ]
    .map(|(title, position, finished, count)| (title.to_owned(), position, finished, count));
    assert_eq!(after, expected);
    let brought = plays().await;
    assert_eq!(
        brought,
        [
            ("Song 1", "listenbrainz"),
            ("Song 1", "plex"),
            ("Song 2", "plex")
        ]
        .map(|(a, b)| (a.to_owned(), b.to_owned()))
    );
    // The resume point keeps the date of Plex.
    let dated: i64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM p.updated_at)::bigint FROM account_items p
         JOIN entities e ON e.id=p.entity_id WHERE p.position_unit IS NOT NULL AND e.kind='movie' AND p.account_id=$1",
    )
    .bind(account)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(dated, 1_600_000_000);

    // Again: nothing twice.
    let (job, _) = preview().await;
    import(&job).await;
    assert_eq!(state().await, after);
    assert_eq!(plays().await, brought);
    let cards = api.get("/v1/services").await;
    assert_eq!(cards["services"][0]["plays"]["undo"], true, "{cards}");

    // A title that was changed here since keeps its state.
    sqlx::query(
        "UPDATE account_items p SET play_count=play_count+1 FROM entities e
         WHERE p.position_unit IS NOT NULL AND e.id=p.entity_id AND e.display_title='Song 3' AND p.account_id=$1",
    )
    .bind(account)
    .execute(&db)
    .await
    .unwrap();
    let undone = api
        .request(Method::DELETE, "/v1/services/plex/plays", None, 200)
        .await;
    assert_eq!(undone, json!({"plays":2,"marks":3,"changed_since":1}));
    let mut left = before.clone();
    left.push(("Song 3".into(), 0, true, 3));
    assert_eq!(state().await, left);
    assert_eq!(plays().await.len(), 1);

    // A lyric choice arriving during undo is independent of the imported play.
    shared.lock().unwrap().catalog.push(there(4, 1));
    let (job, _) = preview().await;
    import(&job).await;
    shared.lock().unwrap().catalog.pop();
    let mut saving = db.begin().await.unwrap();
    let track: Uuid = sqlx::query_scalar(
        "UPDATE account_items p SET hidden='{}',shift_ms=250 FROM entities e
         WHERE p.account_id=$1 AND p.entity_id=e.id AND e.display_title='Song 4'
           AND p.position_unit IS NOT NULL AND p.shift_ms IS NULL RETURNING p.entity_id",
    )
    .bind(account)
    .fetch_one(&mut *saving)
    .await
    .unwrap();
    let finish = async {
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *saving)
            .await
            .unwrap();
        eventually("undo waits for the song", async || {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE datname=current_database()
                     AND $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(&db)
            .await
            .unwrap()
            .then_some(())
        })
        .await;
        saving.commit().await.unwrap();
    };
    let (undone, ()) = tokio::join!(
        api.request(Method::DELETE, "/v1/services/plex/plays", None, 200),
        finish
    );
    assert_eq!(undone["changed_since"], 0);
    let shift: i32 = sqlx::query_scalar(
        "SELECT shift_ms FROM account_items WHERE account_id=$1 AND entity_id=$2
           AND position_unit IS NULL AND shift_ms IS NOT NULL",
    )
    .bind(account)
    .bind(track)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(shift, 250);

    // A server that ignores the filter is not read through.
    shared.lock().unwrap().unfiltered = true;
    shared.lock().unwrap().catalog.push(entry(0, 4, None, 0));
    let (_, failed) = preview().await;
    assert_eq!(failed["error_code"], "filter_ignored", "{failed}");
    // An account with a limit gets numbers, never names.
    shared.lock().unwrap().unfiltered = false;
    sqlx::query("UPDATE accounts SET max_age=12 WHERE id=$1")
        .bind(account)
        .execute(&db)
        .await
        .unwrap();
    // Heya hears of a limit written past it with the next read.
    api.get("/v1/services").await;
    let (job, read) = preview().await;
    assert_eq!(read["state"], "ready", "{read}");
    let rows = api.get(&format!("{job}/items?filter=missing")).await;
    assert_eq!(rows["total"], 0, "{rows}");
    server.stop().await;
}
