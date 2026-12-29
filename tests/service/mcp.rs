use reqwest::Method;
use serde_json::{Value, json};

use super::support::{Api, Postgres, Service};

const TOKENS: &str = "/v1/account/tokens";
const NEWEST: &str = "2026-07-28";

fn text(value: &Value) -> &str {
    value.as_str().expect("string")
}

/// One message, as an app of an older version sends it.
async fn send(api: &Api<'_>, method: &str, params: Value) -> Value {
    let body = json!({"jsonrpc":"2.0","id":7,"method":method,"params":params});
    let answer = api.request(Method::POST, "/mcp", Some(&body), 200).await;
    assert_eq!(
        (&answer["jsonrpc"], &answer["id"]),
        (&json!("2.0"), &json!(7))
    );
    answer
}

/// The answer of a tool and whether it failed.
async fn call(api: &Api<'_>, tool: &str, arguments: Value) -> (Value, bool) {
    let answer = send(
        api,
        "tools/call",
        json!({"name":tool,"arguments":arguments}),
    )
    .await;
    let result = &answer["result"];
    let said: Value = serde_json::from_str(text(&result["content"][0]["text"])).unwrap();
    assert_eq!(said, result["structuredContent"], "{answer}");
    (said, result["isError"] == true)
}

async fn done(api: &Api<'_>, tool: &str, arguments: Value) -> Value {
    let (said, failed) = call(api, tool, arguments).await;
    assert!(!failed, "{tool}: {said}");
    said
}

fn ids(rows: &Value) -> Vec<String> {
    let rows = rows.as_array().expect("rows").iter();
    rows.map(|row| text(&row["id"]).to_owned()).collect()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn an_ai_app_uses_the_library_with_a_token() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("music");
    super::play_audio::album(&path).await;
    service
        .cli(&["library", "add", "music", "music", path.to_str().unwrap()])
        .await;
    service.cli(&["library", "scan", "music"]).await;
    let owner = service.create_account("owner", true).await;
    let listener = service.account("listener", "music").await;
    let stranger = service.create_account("stranger", false).await;
    let running = service.start("serve").await;
    let owner = Api::login(&service, &running, &owner).await;
    let listener = Api::login(&service, &running, &listener).await;
    let stranger = Api::login(&service, &running, &stranger).await;
    let token = async |of: &Api<'_>, read_only: bool| {
        let body = json!({"name":"AI","read_only":read_only});
        let made = of.request(Method::POST, TOKENS, Some(&body), 201).await;
        assert_eq!(made["read_only"], read_only);
        Api::bearer(&service, &running, text(&made["token"]))
    };
    let reader = token(&listener, true).await;
    let maker = token(&listener, false).await;
    let nobody = token(&stranger, false).await;
    let ping = json!({"jsonrpc":"2.0","id":1,"method":"ping"});
    let status = async |api: &Api<'_>| api.send_status(Method::POST, "/mcp", Some(&ping)).await;

    // Off until an administrator turns it on. Only tokens open it.
    assert_eq!(status(&maker).await, 404);
    let switch = "/v1/admin/apps/mcp";
    let on = json!({"enabled":true});
    listener.request(Method::PUT, switch, Some(&on), 403).await;
    owner.request(Method::PUT, switch, Some(&on), 200).await;
    assert_eq!(status(&maker).await, 200);
    assert_eq!(status(&listener).await, 401);
    assert_eq!(status(&Api::public(&service, &running)).await, 401);
    assert_eq!(maker.send_status(Method::GET, "/mcp", None).await, 405);

    // An app of an older version begins with a handshake.
    let hello = json!({"protocolVersion":"2025-06-18","capabilities":{},
        "clientInfo":{"name":"test-app","version":"1"}});
    let begun = send(&reader, "initialize", hello).await;
    assert_eq!(begun["result"]["protocolVersion"], "2025-06-18");
    let begun = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    reader
        .request(Method::POST, "/mcp", Some(&begun), 202)
        .await;
    let tokens = listener.get(TOKENS).await;
    let used: Vec<_> = tokens
        .as_array()
        .unwrap()
        .iter()
        .map(|t| &t["app"])
        .collect();
    assert_eq!(used, [&Value::Null, &json!("test-app")]);
    assert_eq!(owner.get(switch).await["sign_ins"], 1);
    assert_eq!(
        send(&reader, "resources/list", json!({})).await["error"]["code"],
        -32601
    );

    // The newest version says everything in each request.
    let modern = async |version: &str| {
        let body = json!({"jsonrpc":"2.0","id":"a","method":"tools/list","params":{"_meta":{
            "io.modelcontextprotocol/protocolVersion":version,
            "io.modelcontextprotocol/clientCapabilities":{}}}});
        let answer = reqwest::Client::new()
            .post(running.url("/mcp"))
            .bearer_auth(reader.session_token())
            .header("mcp-protocol-version", version)
            .header("mcp-method", "tools/list")
            .json(&body)
            .send()
            .await
            .unwrap();
        (
            answer.status().as_u16(),
            answer.json::<Value>().await.unwrap(),
        )
    };
    let (code, listed) = modern(NEWEST).await;
    assert_eq!(
        (code, &listed["result"]["resultType"]),
        (200, &json!("complete"))
    );
    let names = |answer: &Value| -> Vec<String> {
        let tools = answer["result"]["tools"].as_array().unwrap();
        tools.iter().map(|t| text(&t["name"]).to_owned()).collect()
    };
    assert!(names(&listed).contains(&"find_songs".into()));
    assert!(!names(&listed).contains(&"create_playlist".into()));
    let (code, refused) = modern("2027-01-01").await;
    assert_eq!((code, &refused["error"]["code"]), (400, &json!(-32022)));
    let all = send(&maker, "tools/list", json!({})).await;
    assert!(names(&all).contains(&"create_playlist".into()));

    // Finding and reading. What the account cannot open is not there.
    sqlx::query(
        "INSERT INTO sonic_analysis(file_id,tags,tag_scores)
         SELECT f.id,ARRAY['mood_aggressive','mood_party','mood_relaxed'],
             ARRAY[t.track_number*0.3,0.3,0.3]::real[]
         FROM library_files f JOIN entity_files s ON s.file_id=f.id
         JOIN entity_specs t ON t.kind='track' AND t.id=s.entity_id",
    )
    .execute(&db)
    .await
    .unwrap();
    // The tag of a file goes before the measured tempo, which can be half of it.
    sqlx::query("UPDATE sonic_analysis SET tempo_bpm=70.2,musical_key='A minor'")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO file_tempo(file_id,bpm) SELECT s.file_id,140 FROM entity_files s
         JOIN entity_specs t ON t.kind='track' AND t.id=s.entity_id WHERE t.track_number=1
         ON CONFLICT (file_id) DO UPDATE SET bpm=excluded.bpm",
    )
    .execute(&db)
    .await
    .unwrap();
    let fast = done(&reader, "find_songs", json!({"tempo_from":100})).await;
    assert_eq!(fast["total"], 1, "{fast}");
    assert_eq!(fast["songs"][0]["tempo"], 140);
    assert_eq!(fast["songs"][0]["key"], "A minor");
    let slow = done(&reader, "find_songs", json!({"tempo_to":100})).await;
    assert_eq!(
        (&slow["total"], &slow["songs"][0]["tempo"]),
        (&json!(2), &json!(70))
    );
    // Steady beats go before the tag.
    sqlx::query(
        "INSERT INTO file_mix(has_beats,file_id,tempo_bpm,start_beat_ms,start_bar_ms,
             start_from_ms,start_low,start_all)
         SELECT true,file_id,127.8,469.5,0,0,'\\x01','\\x01' FROM file_tempo",
    )
    .execute(&db)
    .await
    .unwrap();
    let fast = done(&reader, "find_songs", json!({"tempo_from":100})).await;
    assert_eq!(fast["songs"][0]["tempo"], 128);
    let calm = json!({"order":"calm_last","limit":2});
    let songs = done(&reader, "find_songs", calm.clone()).await;
    assert_eq!((&songs["total"], &songs["shown"]), (&json!(3), &json!(2)));
    assert_eq!(songs["songs"][0]["title"], "Tone 3");
    assert_eq!(songs["songs"][0]["seconds"], 6);
    let energy = |row: &Value| row["energy"].as_i64().unwrap();
    assert!(
        energy(&songs["songs"][0]) > energy(&songs["songs"][1]),
        "{songs}"
    );
    let some = done(
        &reader,
        "find_songs",
        json!({"energy_to":energy(&songs["songs"][1])}),
    )
    .await;
    assert_eq!(some["total"], 2);
    assert_eq!(done(&nobody, "find_songs", calm).await["total"], 0);
    let found = done(&reader, "search", json!({"query":"Waves","kind":"album"})).await;
    assert_eq!(found["results"][0]["artist"], "Sine");
    let album = found["results"][0]["id"].clone();
    let read = done(&reader, "get_title", json!({"id":album})).await;
    let tracks = ids(&read["holds"]);
    assert_eq!(tracks.len(), 3, "{read}");
    let (refused, failed) = call(&nobody, "get_title", json!({"id":album})).await;
    assert_eq!((failed, &refused["error"]), (true, &json!("not_found")));
    for (tool, arguments) in [
        ("list_genres", json!({"of":"songs"})),
        (
            "find_films_and_shows",
            json!({"of":"all","watched":"unwatched","minutes_to":90}),
        ),
        ("next_episodes", json!({})),
        ("list_playlists", json!({"name":null})),
        ("my_statistics", json!({"days":30})),
        (
            "find_songs",
            json!({"genre":"trance","mood":"happy","year_from":1990,"tempo_to":150,
            "minutes_to":9,"loved":true,"not_played_days":10,"words":"tone"}),
        ),
    ] {
        done(&reader, tool, arguments).await;
    }

    // A read only token changes nothing, here and at every other route.
    let list = json!({"name":"Tones","songs":[tracks[2],tracks[0]],"description":"Two tones"});
    let (refused, failed) = call(&reader, "create_playlist", list.clone()).await;
    assert_eq!((failed, &refused["error"]), (true, &json!("not_allowed")));
    let op = json!({"op":"create","op_id":uuid::Uuid::now_v7(),"name":"x"});
    let path = "/v1/profile/playlists/ops";
    let refused = reader.request(Method::POST, path, Some(&op), 403).await;
    assert_eq!(refused["code"], "read_only");
    let resolve = json!({"ids":tracks});
    reader
        .request(Method::POST, "/v1/browse/resolve", Some(&resolve), 200)
        .await;

    // The other token makes, changes and orders a playlist.
    let made = done(&maker, "create_playlist", list).await;
    assert_eq!(
        (&made["saved"], &made["seconds"]),
        (&json!(true), &json!(12))
    );
    let id = made["id"].clone();
    let invented = json!({"name":"y","songs":[uuid::Uuid::now_v7()]});
    let (refused, failed) = call(&maker, "create_playlist", invented).await;
    assert_eq!((failed, &refused["error"]), (true, &json!("not_found")));
    let change = json!({"playlist_id":id,"name":"Three tones","add":[tracks[1]]});
    let changed = done(&maker, "change_playlist", change).await;
    assert_eq!(
        (&changed["name"], &changed["songs"]),
        (&json!("Three tones"), &json!(3))
    );
    let order = json!({"playlist_id":id,"songs":tracks});
    done(&maker, "order_playlist", order).await;
    let (_, failed) = call(
        &maker,
        "order_playlist",
        json!({"playlist_id":id,"songs":[tracks[0]]}),
    )
    .await;
    assert!(failed);
    let read = done(&reader, "get_playlist", json!({"playlist_id":id})).await;
    assert_eq!(ids(&read["songs"]), tracks);
    assert_eq!(read["description"], "Two tones");
    done(&maker, "set_loved", json!({"id":tracks[0],"loved":true})).await;
    let loved = done(&reader, "find_songs", json!({"loved":true})).await;
    assert_eq!(ids(&loved["songs"]), tracks[..1]);

    // Playing needs a running app of the same account.
    let now = json!({"songs":tracks,"when":"now"});
    assert!(call(&maker, "play_songs", now.clone()).await.1);
    let idle = json!({"item":null,"paused":false,"volume":1.0});
    listener
        .request(Method::PUT, "/v1/players/current", Some(&idle), 204)
        .await;
    done(&maker, "play_songs", now).await;
    let queue = listener.get("/v1/profile/queue").await;
    assert!(queue.to_string().contains(&tracks[2]), "{queue}");
    assert_eq!(done(&nobody, "list_players", json!({})).await["total"], 0);

    // The account turns it off for itself, the administrator for the account.
    let own = "/v1/account/mcp";
    let off = json!({"on":false});
    maker.request(Method::PUT, own, Some(&off), 403).await;
    let said = listener.request(Method::PUT, own, Some(&off), 200).await;
    assert_eq!(
        said,
        json!({"enabled":true,"allowed":true,"on":false,"path":"/mcp"})
    );
    assert_eq!(status(&maker).await, 403);
    assert_eq!(status(&nobody).await, 200);
    listener
        .request(Method::PUT, own, Some(&json!({"on":true})), 200)
        .await;
    assert_eq!(status(&maker).await, 200);
    let me = listener.get("/v1/sessions/current").await;
    let mut may = me["permissions"].clone();
    may["may_use_mcp"] = json!(false);
    let user = format!("/v1/admin/users/{}", text(&me["id"]));
    owner
        .request(Method::PATCH, &user, Some(&json!({"permissions":may})), 204)
        .await;
    assert_eq!(status(&maker).await, 403);
    assert_eq!(listener.get(own).await["allowed"], false);
}
