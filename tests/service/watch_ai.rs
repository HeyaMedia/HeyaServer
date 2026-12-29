use reqwest::Method;
use serde_json::{Value, json};

use super::{
    ai::stand_in,
    play_tracks::start,
    profile::ops::{event, socket},
    video_made::drawn,
};
use crate::support::{Api, Postgres, Service, eventually};

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn watching_answers_locally_and_sends_only_finished_dialogue() {
    let (told, base, provider) = stand_in().await;
    told.lock().unwrap().says = Some(r#"{"lines":[0,999]}"#.into());
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    drawn(
        "color=blue:size=320x180:rate=24:d=12",
        &["-c:v", "libx264", "-pix_fmt", "yuv420p"],
        &root.path().join("Harbor Signal (2024).mp4"),
    )
    .await;
    std::fs::write(root.path().join("Harbor Signal (2024).en.srt"),
        "1\n00:00:02,000 --> 00:00:04,000\nOpen the gate.\n\n2\n00:00:05,000 --> 00:00:07,000\nThe full line ends later.\n\n3\n00:00:08,000 --> 00:00:10,000\nThe lighthouse is the ending.\n").unwrap();
    service.cli(&["migrate"]).await;
    service
        .cli(&[
            "library",
            "add",
            "films",
            "movies",
            root.path().to_str().unwrap(),
        ])
        .await;
    service.cli(&["library", "scan", "films"]).await;
    let film: uuid::Uuid = sqlx::query_scalar("SELECT id FROM entities WHERE kind='movie'")
        .fetch_one(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO entity_fields(field_type,ordinal,entity_id,key,value) VALUES('detail',0,$1,'overview','The ending is the lighthouse.'),('detail',0,$1,'genre','Mystery')")
        .bind(film).execute(&db).await.unwrap();
    sqlx::query(
        "WITH person AS (INSERT INTO people(name) VALUES('Avery Finch') RETURNING id),
         credit AS (INSERT INTO item_credits(credit_type,entity_id,person_id,role,character,ordinal)
             SELECT 'person',$1,id,'cast','Captain Finch',0 FROM person),
         watched AS (INSERT INTO on_screen_files(file_id,stamp,state)
             SELECT f.id,f.content_stamp,'working' FROM library_files f JOIN entity_files x ON x.file_id=f.id
             WHERE x.entity_id=$1 RETURNING file_id)
         INSERT INTO face_intervals(interval_type,file_id,person_id,from_ms,to_ms,x,face_group)
         SELECT 'display',file_id,id,4000,6000,200,0 FROM watched,person"
    ).bind(film).execute(&db).await.unwrap();
    sqlx::query(
        "WITH other AS (
            INSERT INTO entities(library_id,entity_key,title,sort_title,display_title,kind)
            SELECT library_id,'Tin Compass','Tin Compass','Tin Compass','Tin Compass','movie'
            FROM entities WHERE id=$1 RETURNING id
         ) INSERT INTO item_credits(credit_type,entity_id,person_id,role,character,ordinal)
         SELECT 'person',other.id,c.person_id,'cast','Pilot',0 FROM other,item_credits c WHERE c.credit_type='person' AND c.entity_id=$1",
    )
    .bind(film)
    .execute(&db)
    .await
    .unwrap();
    let record = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO entity_metadata(entity_id,provider_entity_key,match_state)
                 VALUES($1,$2,'ready') ON CONFLICT(entity_id) DO UPDATE
                 SET provider_entity_key=$2,match_state='ready'",
    )
    .bind(film)
    .bind(record)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO libraries_config(library_id,key,value)
                 SELECT library_id,'metadata_lookups','true' FROM entities WHERE id=$1
                 ON CONFLICT(library_id,library_path_id,key) DO UPDATE SET value='true'",
    )
    .bind(film)
    .execute(&db)
    .await
    .unwrap();
    let (metadata, upstream) = book_record(record).await;
    service.setting("HEYA_METADATA_URL", metadata);
    let owner = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "films"]).await;
    let running = service.start("serve").await;
    let api = Api::login(&service, &running, &owner).await;
    let other_login = Api::login(&service, &running, &owner).await;
    api.request(
        Method::PUT,
        "/v1/admin/ai",
        Some(&json!({
            "on": true, "address": base, "cents_per_month": 100, "tasks": [],
        })),
        200,
    )
    .await;
    let profile = json!({"preset":"native","hdr":false,"hls":true});
    let initial = start(&api, &json!(film), profile.clone(), json!({})).await;
    let text_track = &initial["subtitle_tracks"][0]["id"];
    assert!(text_track.is_i64());
    let play = start(
        &api,
        &json!(film),
        profile,
        json!({"subtitle_track":text_track}),
    )
    .await;
    let id = &play["playback"]["id"];
    let opt = format!("/v1/assistant/watch/{}", id.as_str().unwrap());
    assert_eq!(api.get(&opt).await["title"], "Harbor Signal");
    other_login.request(Method::GET, &opt, None, 404).await;
    let mut live = socket(&api).await;
    event(&mut live, "resync").await;
    let question = |intent| {
        json!({"question":"Invented question","watch":{
            "playback_id":id,"position_ms":5500,"intent":intent,"share_dialogue":true
        }})
    };
    let ask = "/v1/assistant/answers";
    let about = api
        .request(Method::POST, ask, Some(&question("about")), 202)
        .await;
    let about_result = result(&mut live, &about["answer_id"]).await;
    assert_eq!(about_result["lines"], json!(["Mystery"]));
    assert!(told.lock().unwrap().asked.is_empty());
    let scene = api
        .request(Method::POST, ask, Some(&question("scene")), 202)
        .await;
    let known = result(&mut live, &scene["answer_id"]).await;
    assert_eq!(known["people"][0]["name"], "Avery Finch");
    assert_eq!(known["people"][0]["role"], "Captain Finch");
    assert!(told.lock().unwrap().asked.is_empty());
    let mut before_face = question("scene");
    before_face["watch"]["position_ms"] = json!(1000);
    eventually("on-screen analysis queued by playback", async || {
        sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT FROM river_job WHERE kind='on_screen')")
            .fetch_one(&db)
            .await
            .unwrap()
            .then_some(())
    })
    .await;
    let scene = api
        .request(Method::POST, ask, Some(&before_face), 202)
        .await;
    let learning = result(&mut live, &scene["answer_id"]).await;
    assert_eq!(learning["status"], "scene_learning");
    assert_eq!(learning["people"][0]["role"], "Captain Finch");
    let typed = |text, consent| {
        json!({"question":text,"watch":{
            "playback_id":id,"position_ms":5500,"share_dialogue":consent
        }})
    };
    let role = api
        .request(
            Method::POST,
            ask,
            Some(&typed(
                "Who plays the captain and what else has she been in?",
                false,
            )),
            202,
        )
        .await;
    let role = result(&mut live, &role["answer_id"]).await;
    assert_eq!(role["status"], "role");
    assert_eq!(role["people"][0]["name"], "Avery Finch");
    assert_eq!(role["people"][0]["titles"][0]["title"], "Tin Compass");
    let book = api
        .request(
            Method::POST,
            ask,
            Some(&typed("Is this based on a book?", false)),
            202,
        )
        .await;
    let book = result(&mut live, &book["answer_id"]).await;
    assert_eq!(book["status"], "book");
    assert_eq!(book["lines"], json!(["The Copper Map"]));
    let wait = api
        .request(
            Method::POST,
            ask,
            Some(&typed("Why is he angry with her?", false)),
            202,
        )
        .await;
    assert_eq!(
        result(&mut live, &wait["answer_id"]).await["status"],
        "dialogue_permission"
    );
    let mut without = question("catch_up");
    without["watch"]["share_dialogue"] = json!(false);
    let wait = api.request(Method::POST, ask, Some(&without), 202).await;
    assert_eq!(
        result(&mut live, &wait["answer_id"]).await["status"],
        "recap_permission"
    );
    assert!(told.lock().unwrap().asked.is_empty());
    let ending = api
        .request(Method::POST, ask, Some(&question("ending")), 202)
        .await;
    assert_eq!(
        result(&mut live, &ending["answer_id"]).await["status"],
        "confirm_ending"
    );
    let mut follow = question("ending");
    follow["conversation_id"] = ending["conversation_id"].clone();
    follow["watch"]["confirm_ending"] = ending["answer_id"].clone();
    let confirmed = api.request(Method::POST, ask, Some(&follow), 202).await;
    assert_eq!(
        result(&mut live, &confirmed["answer_id"]).await["lines"],
        json!(["The ending is the lighthouse."])
    );
    let catch = api
        .request(Method::POST, ask, Some(&question("catch_up")), 202)
        .await;
    assert_eq!(
        result(&mut live, &catch["answer_id"]).await["lines"],
        json!(["Open the gate."])
    );
    {
        let log = told.lock().unwrap();
        assert_eq!(log.asked.len(), 1);
        let sent = &log.asked[0].1;
        let serialized = sent.to_string();
        assert!(serialized.contains("Open the gate."));
        for forbidden in [
            "ends later",
            "lighthouse",
            "Harbor Signal",
            "Invented question",
        ] {
            assert!(!serialized.contains(forbidden));
        }
    }
    told.lock().unwrap().says =
        Some(r#"{"answer":"He wants the gate opened.","evidence":[0]}"#.into());
    let reply = api
        .request(
            Method::POST,
            ask,
            Some(&typed("Why is he angry with her?", true)),
            202,
        )
        .await;
    let reply = result(&mut live, &reply["answer_id"]).await;
    assert_eq!(reply["status"], "answered");
    assert_eq!(reply["lines"], json!(["He wants the gate opened."]));
    {
        let log = told.lock().unwrap();
        assert_eq!(log.asked.len(), 2);
        let sent = log.asked[1].1.to_string();
        assert!(sent.contains("Why is he angry with her?"));
        assert!(sent.contains("Open the gate."));
        for forbidden in [
            "ends later",
            "lighthouse",
            "Harbor Signal",
            "Avery Finch",
            "The Copper Map",
        ] {
            assert!(!sent.contains(forbidden));
        }
        assert!(log.asked[1].1.get("tools").is_none());
    }
    told.lock().unwrap().says = Some(r#"{"answer":null,"evidence":[]}"#.into());
    let uncertain = api
        .request(
            Method::POST,
            ask,
            Some(&typed("Which person locked the gate?", true)),
            202,
        )
        .await;
    assert_eq!(
        result(&mut live, &uncertain["answer_id"]).await["status"],
        "dialogue_insufficient"
    );
    provider.abort();
    upstream.abort();
}

async fn book_record(record: uuid::Uuid) -> (String, tokio::task::JoinHandle<()>) {
    let app = axum::Router::new().route(
        "/v1/items/{id}/facts",
        axum::routing::get(move || async move {
            axum::Json(json!({
                "item_id": record,
                "based_on": [{"title":"The Copper Map","kind":"book","openlibrary_work":"OL991309W"}]
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (origin, task)
}

async fn result(live: &mut reqwest::Upgraded, id: &Value) -> Value {
    let mut result = Value::Null;
    loop {
        let one = event(live, "assistant").await;
        assert_eq!(&one["answer_id"], id);
        match one["part"]["kind"].as_str() {
            Some("watch") => result = one["part"]["result"].clone(),
            Some("finished") => return result,
            Some("failed") => panic!("the watch answer failed: {}", one["part"]),
            _ => {}
        }
    }
}
