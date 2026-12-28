//! A loopback receiver for the public AirPlay HTTP video commands.
use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::to_bytes,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;
use tokio::net::TcpListener;
use uuid::Uuid;

use super::{
    casting::{command, player, titles},
    support::{Api, Postgres, Service, eventually},
    video_made::drawn,
};

#[derive(Default)]
struct Receiver {
    calls: Vec<String>,
    session: String,
    refused: bool,
    fetched: bool,
    loading: bool,
    position: f64,
    rate: f64,
}

fn property_list(entries: &[(&str, plist::Value)]) -> Response {
    let contents: plist::Dictionary = entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect();
    let mut bytes = Vec::new();
    plist::Value::Dictionary(contents)
        .to_writer_xml(&mut bytes)
        .unwrap();
    ([("content-type", "text/x-apple-plist+xml")], bytes).into_response()
}

async fn receive(State(receiver): State<Arc<Mutex<Receiver>>>, request: Request) -> Response {
    let path = request.uri().path().to_owned();
    let session = request.headers()["x-apple-session-id"].to_str().unwrap();
    {
        let mut state = receiver.lock().unwrap();
        state.calls.push(request.uri().to_string());
        if path == "/server-info" {
            Uuid::parse_str(session).unwrap();
            state.session = session.to_owned();
            return if state.refused {
                StatusCode::UNAUTHORIZED.into_response()
            } else {
                property_list(&[("features", plist::Value::Integer(17_u64.into()))])
            };
        }
        assert_eq!(session, state.session);
        assert!(!state.refused);
    }
    if path == "/play" {
        assert_eq!(request.headers()["content-type"], "text/parameters");
        let body = to_bytes(request.into_body(), 8192).await.unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        let mut lines = body.lines();
        let url = lines
            .next()
            .unwrap()
            .strip_prefix("Content-Location: ")
            .unwrap();
        assert_eq!(lines.next().unwrap(), "Start-Position: 0.25");
        let url = reqwest::Url::parse(url).unwrap();
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        let answer = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(url)
            .header("Range", "bytes=0-63")
            .send()
            .await
            .unwrap();
        assert!(answer.status().is_success());
        assert_eq!(&answer.bytes().await.unwrap()[4..8], b"ftyp");
        let mut state = receiver.lock().unwrap();
        state.fetched = true;
        state.loading = true;
        state.rate = 1.0;
        return StatusCode::OK.into_response();
    }
    let mut state = receiver.lock().unwrap();
    match path.as_str() {
        "/playback-info" if std::mem::take(&mut state.loading) => {
            return property_list(&[("readyToPlay", plist::Value::Boolean(false))]);
        }
        "/playback-info" => {
            return property_list(&[
                ("readyToPlay", plist::Value::Boolean(true)),
                ("position", plist::Value::Real(state.position)),
                ("duration", plist::Value::Real(8.0)),
                ("rate", plist::Value::Real(state.rate)),
            ]);
        }
        "/rate" => {
            let query = request.uri().query().unwrap();
            state.rate = query.strip_prefix("value=").unwrap().parse().unwrap();
        }
        "/scrub" => {
            let query = request.uri().query().unwrap();
            state.position = query.strip_prefix("position=").unwrap().parse().unwrap();
        }
        "/stop" => state.rate = 0.0,
        _ => return StatusCode::NOT_FOUND.into_response(),
    }
    StatusCode::OK.into_response()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn an_airplay_video_receiver_fetches_a_film_and_obeys_controls() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_TEST_CAST_STANDIN", "1");
    let (films, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    drawn(
        "color=blue:size=320x180:rate=24:d=8",
        &[
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
        ],
        &films.path().join("Blue Room (2024).mp4"),
    )
    .await;
    service.cli(&["migrate"]).await;
    let root = films.path().to_str().unwrap();
    service
        .cli(&["library", "add", "films", "movies", root])
        .await;
    service.cli(&["library", "scan", "films"]).await;
    let film = titles(&db, "movie").await[0];
    let owner = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "films"]).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let receiver = Arc::new(Mutex::new(Receiver::default()));
    let app = Router::new().fallback(receive).with_state(receiver.clone());
    let stand_in = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let nearby = json!({"server": server.url(""), "devices": [{"kind": "airplay", "video": true,
        "key": "air-test", "name": "Blue room", "model": "Test screen", "address": "127.0.0.1", "port": port}]});
    api.request(
        reqwest::Method::PUT,
        "/v1/players/nearby",
        Some(&nearby),
        204,
    )
    .await;
    let found = player(&api, |p| p["name"] == "Blue room").await;
    assert_eq!(found["video"], true);
    let id = found["id"].as_str().unwrap();
    assert!(receiver.lock().unwrap().calls.is_empty());

    let open = json!({"command":"open", "item":film, "position_ms":2000});
    receiver.lock().unwrap().refused = true;
    command(&api, id, open.clone()).await;
    player(&api, |p| p["state"] == "unreachable").await;
    {
        let mut state = receiver.lock().unwrap();
        assert_eq!(state.calls, ["/server-info"]);
        state.refused = false;
    }

    command(&api, id, open).await;
    eventually(
        "the AirPlay receiver opens and seeks the film",
        async || {
            let state = receiver.lock().unwrap();
            (state.fetched && state.position == 2.0).then_some(())
        },
    )
    .await;
    player(&api, |p| p["state"] == "ready" && p["item"] == json!(film)).await;
    command(&api, id, json!({"command":"pause"})).await;
    player(&api, |p| p["paused"] == true).await;
    command(&api, id, json!({"command":"seek", "position_ms":5000})).await;
    player(&api, |p| p["position_ms"] == 5000).await;
    command(&api, id, json!({"command":"play"})).await;
    player(&api, |p| p["paused"] == false).await;
    command(&api, id, json!({"command":"stop"})).await;
    eventually("the AirPlay receiver is stopped", async || {
        let state = receiver.lock().unwrap();
        state.calls.iter().any(|call| call == "/stop").then_some(())
    })
    .await;
    player(&api, |p| p["item"].is_null()).await;
    server.stop().await;
    stand_in.abort();
}
