use std::{
    collections::HashMap,
    fs,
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
use tokio::process::Command;

use super::support::{Api, Postgres, Service, eventually};

/// What the two invented services were asked, and what they do next.
#[derive(Default)]
struct Asked {
    questions: Vec<HashMap<String, String>>,
    unchanged: usize,
    gone: bool,
}
type Shared = Arc<Mutex<Asked>>;

const TTML: &str = r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttm="http://www.w3.org/ns/ttml#metadata"><head/><body><p begin="0:00.5" end="0:01.5"><span begin="0:00.5" end="0:01">Hel</span><span begin="0:01" end="0:01.2">lo</span> <span begin="0:01.2" end="0:01.5">you</span><span ttm:role="x-bg"><span begin="0:01.3" end="0:01.5">(ooh)</span></span></p></body></tt>"#;

async fn unison(
    State(asked): State<Shared>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let mut asked = asked.lock().unwrap();
    asked.questions.push(params);
    if asked.gone {
        return StatusCode::NOT_FOUND.into_response();
    }
    if headers
        .get("if-none-match")
        .is_some_and(|tag| tag == "W/\"1\"")
    {
        asked.unchanged += 1;
        return StatusCode::NOT_MODIFIED.into_response();
    }
    let row = json!({"success": true, "data": {
        "id": 1, "videoId": "vid_1", "song": "Song", "artist": "Singer", "format": "ttml",
        "lyrics": TTML, "matchedBy": "isrc", "hidden": false,
        "submitter": {"keyId": "abc", "displayName": "Ann"}
    }});
    ([("etag", "W/\"1\"")], Json(row)).into_response()
}

async fn search(
    State(asked): State<Shared>,
    Query(params): Query<HashMap<String, String>>,
) -> Json<Value> {
    asked.lock().unwrap().questions.push(params);
    let row = |id: u64, title: &str, plain: &str| {
        json!({"id": id, "trackName": title, "artistName": "Singer", "albumName": "Album",
            "duration": 3.0, "instrumental": false, "hasWordSync": false,
            "plainLyrics": plain, "syncedLyrics": format!("[00:01.00]{plain}")})
    };
    Json(json!([
        row(5, "Song", "Hello you"),
        row(6, "Song (Remix)", "Wrong")
    ]))
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn lyrics_from_services_and_what_a_person_chooses() {
    let asked = Shared::default();
    let app = Router::new()
        .route("/unison/lyrics", get(unison))
        .route("/lrclib/api/search", get(search))
        .with_state(asked.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let services = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_UNISON_URL", format!("{base}/unison"));
    service.setting("HEYA_LRCLIB_URL", format!("{base}/lrclib"));
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("Singer/Album");
    fs::create_dir_all(&folder).unwrap();
    let song = folder.join("01 - Song.flac");
    let done = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i", "sine=duration=3"])
        .args(["-metadata", "title=Song", "-metadata", "artist=Singer"])
        .args([
            "-metadata",
            "album=Album",
            "-metadata",
            "ISRC=ZZ-AAA-24-00001",
        ])
        .arg(&song)
        .status()
        .await
        .unwrap();
    assert!(done.success());
    let path = root.path().to_str().unwrap();
    service
        .cli(&["library", "add", "music", "music", path])
        .await;
    service.cli(&["library", "scan", "music"]).await;
    let owner = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "music"]).await;
    let other = service.account("other", "music").await;
    let stranger = service.create_account("stranger", false).await;
    let running = service.start("serve").await;
    let api = Api::login(&service, &running, &owner).await;
    let id: String = sqlx::query_scalar("SELECT id::text FROM entities WHERE kind='track'")
        .fetch_one(&db)
        .await
        .unwrap();
    let sheet = format!("/v1/items/{id}/lyrics/sheet");
    let choice = format!("/v1/items/{id}/lyrics/choice");
    let lookups = async |on: bool| {
        sqlx::query(
            "INSERT INTO libraries_config(library_id,key,value)
             SELECT id,'metadata_lookups',$1 FROM libraries
             ON CONFLICT(library_id,library_path_id,key) DO UPDATE SET value=excluded.value",
        )
        .bind(on.to_string())
        .execute(&db)
        .await
        .unwrap();
    };
    let due = async || {
        sqlx::query("UPDATE song_lyrics SET asked_at=now()-interval '1 day',due_at=now()")
            .execute(&db)
            .await
            .unwrap();
    };

    // Nothing leaves the server without the library's permission.
    lookups(false).await;
    api.request(Method::GET, &sheet, None, 404).await;
    assert!(asked.lock().unwrap().questions.is_empty());
    lookups(true).await;
    let shown = api.get(&sheet).await;
    assert_eq!(
        shown["source"],
        json!({"key": "unison:1", "name": "Unison"}),
        "{shown}"
    );
    assert_eq!(shown["timing"], "word");
    assert_eq!(
        shown["lines"],
        json!([{"at_ms": 500, "end_ms": 1500, "text": "Hello you",
            "words": [{"at_ms": 500, "end_ms": 1000, "text": "Hel"},
                {"at_ms": 1000, "end_ms": 1200, "text": "lo "},
                {"at_ms": 1200, "end_ms": 1500, "text": "you"}],
            "background": {"text": "(ooh)",
                "words": [{"at_ms": 1300, "end_ms": 1500, "text": "(ooh)"}]}}])
    );
    assert_eq!(
        shown["credit"],
        json!([{"text": "Lyrics from Unison", "url": "https://unison.betterlyrics.org/song/vid_1"},
            {"text": "submitted by Ann",
             "say": {"code": "submitted_by", "values": {"name": "Ann"}}, "url": "https://unison.betterlyrics.org/curator/abc"}])
    );
    assert_eq!(shown["others"].as_array().unwrap().len(), 1);
    assert_eq!(shown["others"][0]["key"], "lrclib:5");
    assert_eq!(
        (&shown["hidden"], &shown["pending"]),
        (&json!(0), &json!(false))
    );
    // The question holds the song and nothing else.
    let sent = std::mem::take(&mut asked.lock().unwrap().questions);
    for question in &sent {
        for key in question.keys() {
            assert!(
                [
                    "song",
                    "artist",
                    "duration",
                    "isrc",
                    "track_name",
                    "artist_name"
                ]
                .contains(&key.as_str()),
                "{question:?}"
            );
        }
    }
    let first = sent
        .iter()
        .find(|question| question.contains_key("isrc"))
        .unwrap();
    assert_eq!(
        (first["isrc"].as_str(), first["duration"].as_str()),
        ("ZZAAA2400001", "3")
    );
    // Kept, so nobody is asked again. The older route has the same lines.
    // It has no place for the thanks, so they are its last line.
    let lines = api.get(&format!("/v1/items/{id}/lyrics")).await;
    assert_eq!(lines[0], shown["lines"][0]);
    assert_eq!(
        lines.as_array().unwrap()[1..],
        [json!({"at_ms": 1500, "text":
            "Lyrics from Unison (https://unison.betterlyrics.org/song/vid_1) · submitted by Ann"})]
    );
    assert!(asked.lock().unwrap().questions.is_empty());

    // A choice belongs to one person.
    let put = async |change: Value, status| {
        api.request(Method::PUT, &choice, Some(&change), status)
            .await
    };
    let shown = put(json!({"show": "lrclib:5", "shift_ms": -300}), 200).await;
    assert_eq!(
        (&shown["source"]["key"], &shown["shift_ms"]),
        (&json!("lrclib:5"), &json!(-300))
    );
    assert_eq!(shown["timing"], "line");
    // A choice alone must not put a song in the play history.
    let progress = async || {
        sqlx::query_scalar::<_, i64>(
            "SELECT position FROM account_items WHERE position_unit IS NOT NULL",
        )
        .fetch_optional(&db)
        .await
        .unwrap()
    };
    assert_eq!(progress().await, None);
    put(json!({"reset": true}), 200).await;
    assert_eq!(progress().await, None);
    put(json!({"show": "lrclib:5", "shift_ms": -300}), 200).await;
    api.request(
        Method::PUT,
        &format!("/v1/items/{id}/progress"),
        Some(&json!({"position":420,"unit":"ms","finished":false})),
        204,
    )
    .await;
    // A song keeps its position on the play, not on the shared progress row.
    assert_eq!(progress().await, Some(0));
    assert_eq!(api.get(&sheet).await["shift_ms"], -300);
    let neighbour = Api::login(&service, &running, &other).await;
    assert_eq!(neighbour.get(&sheet).await["source"]["key"], "unison:1");
    // A first play can commit while resetting a lyric choice.
    neighbour
        .request(Method::PUT, &choice, Some(&json!({"shift_ms":250})), 200)
        .await;
    let mut saving = db.begin().await.unwrap();
    sqlx::query(
        "UPDATE account_items SET position_unit='ms',play_count=1
         WHERE account_id=(SELECT id FROM accounts WHERE username='other')
           AND entity_id=$1::text::uuid AND position_unit IS NULL AND shift_ms IS NOT NULL",
    )
    .bind(&id)
    .execute(&mut *saving)
    .await
    .unwrap();
    let finish = async {
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *saving)
            .await
            .unwrap();
        eventually("reset waits for the song", async || {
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
    let reset = json!({"reset":true});
    let (shown, ()) = tokio::join!(
        neighbour.request(Method::PUT, &choice, Some(&reset), 200),
        finish
    );
    assert_eq!(shown["shift_ms"], 0);
    let plays: i32 = sqlx::query_scalar(
        "SELECT play_count FROM account_items WHERE account_id=(SELECT id FROM accounts WHERE username='other')
           AND entity_id=$1::text::uuid AND position_unit IS NOT NULL AND shift_ms IS NULL",
    ).bind(&id).fetch_one(&db).await.unwrap();
    assert_eq!(plays, 1);
    let outside = Api::login(&service, &running, &stranger).await;
    outside.request(Method::GET, &sheet, None, 404).await;
    outside
        .request(Method::PUT, &choice, Some(&json!({"shift_ms": 1})), 404)
        .await;
    outside
        .request(
            Method::PUT,
            &choice,
            Some(&json!({"show": "unison:1"})),
            404,
        )
        .await;
    let shown = put(json!({"hide": "lrclib:5"}), 200).await;
    assert_eq!(
        (&shown["source"]["key"], &shown["hidden"]),
        (&json!("unison:1"), &json!(1))
    );
    assert_eq!(
        (&shown["others"], &shown["shift_ms"]),
        (&json!([]), &json!(-300))
    );
    let shown = put(json!({"hide": "unison:1"}), 200).await;
    assert_eq!(
        (&shown["source"], &shown["timing"]),
        (&Value::Null, &json!("missing"))
    );
    let shown = put(json!({"reset": true}), 200).await;
    assert_eq!(
        (&shown["source"]["key"], &shown["hidden"]),
        (&json!("unison:1"), &json!(0))
    );
    assert_eq!(progress().await, Some(0));
    put(json!({"show": "lrclib:6"}), 404).await;
    put(json!({"show": "file"}), 404).await;
    put(json!({"shift_ms": 10_001}), 400).await;
    put(json!({"shift_ms": i32::MIN}), 400).await;

    // Words come before a file with lines, until an administrator says no.
    fs::write(song.with_extension("lrc"), "[00:01.00]From the file").unwrap();
    service.cli(&["library", "scan", "music"]).await;
    let shown = api.get(&sheet).await;
    assert_eq!(shown["source"]["key"], "unison:1");
    assert_eq!(shown["others"][0]["key"], "file");
    let shown = put(json!({"show": "file"}), 200).await;
    assert_eq!(
        shown["source"],
        json!({"key": "file", "name": "Lyrics file"})
    );
    assert_eq!(
        (&shown["credit"], &shown["lines"][0]["text"]),
        (&json!([]), &json!("From the file"))
    );
    put(json!({"reset": true}), 200).await;
    let admin = "/v1/admin/lyrics";
    assert_eq!(
        api.get(admin).await,
        json!({"sources": ["unison", "lrclib"], "words_first": true})
    );
    let set = async |sources: Value, words: bool, status| {
        let body = json!({"sources": sources, "words_first": words});
        api.request(Method::PUT, admin, Some(&body), status).await;
    };
    set(json!(["unison", "unison"]), true, 400).await;
    set(json!(["elsewhere"]), true, 400).await;
    neighbour.request(Method::GET, admin, None, 403).await;
    set(json!(["lrclib", "unison"]), false, 204).await;
    assert_eq!(api.get(&sheet).await["source"]["key"], "file");
    fs::remove_file(song.with_extension("lrc")).unwrap();
    service.cli(&["library", "scan", "music"]).await;
    set(json!(["lrclib"]), true, 204).await;
    let shown = api.get(&sheet).await;
    assert_eq!(
        (&shown["source"]["key"], &shown["others"]),
        (&json!("lrclib:5"), &json!([]))
    );
    set(json!([]), true, 204).await;
    assert_eq!(api.get(&sheet).await["timing"], "missing");
    set(json!(["unison", "lrclib"]), true, 204).await;

    // The next check is a small one. What the service took back goes here too.
    due().await;
    assert_eq!(api.get(&sheet).await["source"]["key"], "unison:1");
    eventually("the small check", async || {
        (asked.lock().unwrap().unchanged == 1).then_some(())
    })
    .await;
    eventually("the later date", async || {
        sqlx::query_scalar::<_, bool>("SELECT bool_and(due_at>now()) FROM song_lyrics")
            .fetch_one(&db)
            .await
            .unwrap()
            .then_some(())
    })
    .await;
    asked.lock().unwrap().gone = true;
    due().await;
    api.get(&sheet).await;
    eventually("what went", async || {
        sqlx::query_scalar::<_, bool>(
            "SELECT count(*)=0 FROM song_lyrics WHERE source='unison' AND body IS NOT NULL",
        )
        .fetch_one(&db)
        .await
        .unwrap()
        .then_some(())
    })
    .await;
    assert_eq!(api.get(&sheet).await["source"]["key"], "lrclib:5");
    running.stop().await;
    services.abort();
}

/// What the invented translators got, and whether the first one takes the key.
#[derive(Default)]
struct Told {
    deepl: Vec<(String, Value)>,
    google: Vec<(String, Value)>,
    refuse: bool,
}
type Translators = Arc<Mutex<Told>>;

fn header(headers: &HeaderMap, name: &str) -> String {
    headers[name].to_str().unwrap().to_owned()
}

async fn deepl(
    State(told): State<Translators>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let mut told = told.lock().unwrap();
    let texts = body["text"].as_array().unwrap().clone();
    let unknown = body["target_lang"] == "XX";
    told.deepl.push((header(&headers, "authorization"), body));
    if unknown {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if told.refuse {
        return StatusCode::FORBIDDEN.into_response();
    }
    let rows: Vec<Value> = texts
        .iter()
        .map(|text| json!({"detected_source_language": "JA", "text": format!("D {}", text.as_str().unwrap())}))
        .collect();
    Json(json!({ "translations": rows })).into_response()
}

async fn google(
    State(told): State<Translators>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    let texts = body["q"].as_array().unwrap().clone();
    let key = header(&headers, "x-goog-api-key");
    told.lock().unwrap().google.push((key, body));
    let rows: Vec<Value> = texts
        .iter()
        .map(|text| json!({"translatedText": format!("G {}", text.as_str().unwrap())}))
        .collect();
    Json(json!({"data": {"translations": rows}}))
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn lyrics_in_another_language() {
    const KEY: &str = "0123456789abcdef-secret:fx";
    let told = Translators::default();
    let app = Router::new()
        .route("/deepl", post(deepl))
        .route("/google", post(google))
        .with_state(told.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let services = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.setting("HEYA_TEST_TRANSLATORS_URL", base);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let song = root.path().join("01 - Secret Title.flac");
    let done = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i", "sine=duration=3"])
        .args([
            "-metadata",
            "title=Secret Title",
            "-metadata",
            "artist=Singer",
        ])
        .arg(&song)
        .status()
        .await
        .unwrap();
    assert!(done.success());
    fs::write(
        song.with_extension("lrc"),
        "[00:00.50]この部屋から\n[00:01.00]動けなくなって\n[00:01.50]♪\n[00:02.00]この部屋から\n",
    )
    .unwrap();
    let path = root.path().to_str().unwrap();
    service
        .cli(&["library", "add", "music", "music", path])
        .await;
    service.cli(&["library", "scan", "music"]).await;
    let owner = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "music"]).await;
    let other = service.account("other", "music").await;
    let running = service.start("serve").await;
    let owner = Api::login(&service, &running, &owner).await;
    let viewer = Api::login(&service, &running, &other).await;
    let id: String = sqlx::query_scalar("SELECT id::text FROM entities WHERE kind='track'")
        .fetch_one(&db)
        .await
        .unwrap();
    let sheet = |language: &str| format!("/v1/items/{id}/lyrics/sheet?translate={language}");
    let settings = "/v1/admin/translation";
    let key = |maker: &str| format!("{settings}/{maker}/key");
    let used = async || {
        sqlx::query_scalar::<_, i64>(
            "SELECT coalesce(sum(characters),0)::bigint FROM usage_buckets WHERE unit='provider_characters' AND maker='deepl'",
        )
        .fetch_one(&db)
        .await
        .unwrap()
    };
    let asked = || {
        let told = told.lock().unwrap();
        (told.deepl.len(), told.google.len())
    };

    // Without a key nobody is asked.
    let shown = viewer.get(&sheet("en")).await;
    assert_eq!(
        (&shown["untranslated"], &shown["translators"]),
        (&json!("unavailable"), &json!([]))
    );
    viewer
        .request(Method::GET, &sheet("english"), None, 400)
        .await;
    let secret = json!({ "key": KEY });
    viewer
        .request(Method::PUT, &key("deepl"), Some(&secret), 403)
        .await;
    let short = json!({"key": "short"});
    owner
        .request(Method::PUT, &key("deepl"), Some(&short), 400)
        .await;
    owner
        .request(Method::PUT, &key("other"), Some(&secret), 404)
        .await;
    let stored = owner
        .request(Method::PUT, &key("deepl"), Some(&secret), 200)
        .await;
    assert_eq!(stored["translators"][0]["state"], "ready");
    assert_eq!(stored["translators"][1]["state"], "no_key");
    assert!(!stored.to_string().contains("0123456789"));
    let kept: String = sqlx::query_scalar("SELECT value FROM config WHERE key='deepl_key'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(!kept.contains("0123456789"));

    // The same language costs nothing.
    let shown = viewer.get(&sheet("ja")).await;
    assert_eq!(shown["untranslated"], "same_language");
    assert_eq!(asked(), (0, 0));
    let shown = viewer.get(&sheet("en")).await;
    let lines: Vec<&Value> = shown["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| &line["translation"])
        .collect();
    assert_eq!(
        lines,
        [
            &json!("D この部屋から"),
            &json!("D 動けなくなって"),
            &Value::Null,
            &json!("D この部屋から")
        ],
        "{shown}"
    );
    assert_eq!(
        shown["translation"],
        json!({"language": "en", "maker": "deepl", "name": "DeepL"})
    );
    // Two different lines went out, with the key of the server and no title.
    {
        let told = told.lock().unwrap();
        let (header, body) = &told.deepl[0];
        assert_eq!(*header, format!("DeepL-Auth-Key {KEY}"));
        assert_eq!(body["text"], json!(["この部屋から", "動けなくなって"]));
        assert_eq!(
            (&body["target_lang"], &body["source_lang"]),
            (&json!("EN-US"), &json!("JA"))
        );
        assert!(!body.to_string().contains("Secret") && !body.to_string().contains("Singer"));
    }
    assert_eq!(used().await, 13);
    // Kept for everyone who may open the song.
    owner.get(&sheet("en")).await;
    assert_eq!((asked(), used().await), ((1, 0), 13));

    // A language that it does not have is asked for once, and costs nothing.
    for _ in 0..2 {
        let shown = viewer.get(&sheet("xx")).await;
        assert_eq!(shown["untranslated"], "unavailable");
        assert_eq!((asked(), used().await), ((2, 0), 13));
    }
    told.lock().unwrap().deepl.pop();

    // The share of an account. The owner has one of their own.
    let change = |order: Value, day: i64| {
        json!({"order": order, "characters_per_month": 1000,
            "characters_per_account_and_day": day})
    };
    let both = json!(["deepl", "google"]);
    owner
        .request(Method::PUT, settings, Some(&change(both.clone(), 20)), 200)
        .await;
    let shown = viewer.get(&sheet("de")).await;
    assert_eq!(shown["untranslated"], "limit");
    assert_eq!((asked(), used().await), ((1, 0), 13));
    owner.get(&sheet("de")).await;
    assert_eq!((asked(), used().await), ((2, 0), 26));
    owner
        .request(
            Method::PUT,
            settings,
            Some(&change(both.clone(), 1000)),
            200,
        )
        .await;
    for wrong in [json!(["deepl", "deepl"]), json!(["x"])] {
        owner
            .request(Method::PUT, settings, Some(&change(wrong, 1)), 400)
            .await;
    }

    // A refused key is not tried again, its characters come back, and the
    // next translator is asked.
    let google_key = json!({"key": "abcdefghijklmnop-other"});
    owner
        .request(Method::PUT, &key("google"), Some(&google_key), 200)
        .await;
    told.lock().unwrap().refuse = true;
    let shown = viewer.get(&sheet("fr")).await;
    assert_eq!(shown["translation"]["name"], "Google Translate", "{shown}");
    assert_eq!((asked(), used().await), ((3, 1), 26));
    assert_eq!(told.lock().unwrap().google[0].0, "abcdefghijklmnop-other");
    let state = owner.get(settings).await;
    assert_eq!(state["translators"][0]["state"], "key_refused");
    viewer.get(&sheet("it")).await;
    assert_eq!(asked(), (3, 2));

    // An administrator can take the right away, also while somebody is signed in.
    let account: String =
        sqlx::query_scalar("SELECT id::text FROM accounts WHERE username='other'")
            .fetch_one(&db)
            .await
            .unwrap();
    let may = json!({"permissions": {"may_download": true, "may_edit_metadata": false,
        "may_see_activity": false, "may_translate": false,"may_fetch_subtitles":true}});
    owner
        .request(
            Method::PATCH,
            &format!("/v1/admin/users/{account}"),
            Some(&may),
            204,
        )
        .await;
    let shown = viewer.get(&sheet("en")).await;
    assert_eq!(
        (&shown["untranslated"], &shown["translators"]),
        (&json!("not_allowed"), &json!([]))
    );
    assert!(shown["lines"][0].get("translation").is_none());
    owner
        .request(Method::DELETE, &key("deepl"), None, 204)
        .await;
    let state = owner.get(settings).await;
    assert_eq!(state["translators"][0]["state"], "no_key");
    let told_to_log: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log a WHERE a::text LIKE '%0123456789%'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(told_to_log, 0);
    services.abort();
}
