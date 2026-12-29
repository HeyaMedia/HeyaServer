//! A cover for a playlist, painted by a stand-in for the AI provider.
use std::io::Cursor;

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use image::{ImageFormat, Rgb, RgbImage};
use reqwest::Method;
use serde_json::{Value, json};

use super::ai::{KEY, Provider, stand_in};
use crate::support::{Api, Postgres, Service};

fn picture() -> Vec<u8> {
    let mut output = Cursor::new(Vec::new());
    RgbImage::from_pixel(64, 64, Rgb([200, 80, 40]))
        .write_to(&mut output, ImageFormat::Png)
        .unwrap();
    output.into_inner()
}

pub(super) async fn generations(State(told): State<Provider>, Json(body): Json<Value>) -> Response {
    let mut told = told.lock().unwrap();
    told.asked.push((String::new(), body));
    if let Some((status, code)) = told.refuse {
        let status = StatusCode::from_u16(status).unwrap();
        return (status, Json(json!({"error": {"code": code}}))).into_response();
    }
    Json(json!({
        "data": [{"b64_json": STANDARD.encode(picture())}],
        "usage": {"input_tokens": 100, "output_tokens": 439, "total_tokens": 539,
            "input_tokens_details": {"text_tokens": 100, "image_tokens": 0}},
    }))
    .into_response()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_playlist_gets_a_painted_cover() {
    let (told, base, provider) = stand_in().await;
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let music = root.path().join("music");
    super::play_audio::album(&music).await;
    service
        .cli(&["library", "add", "music", "music", music.to_str().unwrap()])
        .await;
    service.cli(&["library", "scan", "music"]).await;
    let owner = service.create_account("owner", true).await;
    let other = service.create_account("other", false).await;
    let running = service.start("serve").await;
    let owner = Api::login(&service, &running, &owner).await;
    let other = Api::login(&service, &running, &other).await;
    sqlx::raw_sql(
        "UPDATE accounts SET may_use_ai=true WHERE username='other';
         DELETE FROM entity_fields WHERE field_type='detail' AND key='genre';
         INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
             SELECT 'detail',id,'genre',0,'Dream Trance' FROM entities WHERE kind='album';
         UPDATE entities SET year=1996 WHERE kind='album';
         UPDATE entities SET year=NULL WHERE kind='track'",
    )
    .execute(&db)
    .await
    .unwrap();
    let list: uuid::Uuid = sqlx::query_scalar(
        "WITH list AS (INSERT INTO lists(origin,id,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,
                 account_id,type,name)
             SELECT 'saved',uuidv7(),false,'off',false,now(),'{}',false,id,'playlist','Night drive' FROM accounts WHERE username='owner' RETURNING id),
         items AS (INSERT INTO list_items(origin,id,queue_removed,queue_shuffle_added,queue_dj_added,
                 list_id,entity_id,position)
             SELECT 'saved',uuidv7(),false,false,false,list.id,e.id,row_number() OVER (ORDER BY e.id)
             FROM entities e,list WHERE e.kind='track')
         SELECT id FROM list",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let suggest = format!("/v1/playlists/{list}/cover/suggestion");
    let wish = json!({"wish": "a lighthouse"});
    let refused = async |api: &Api<'_>, status| {
        let answer = api
            .request(Method::POST, &suggest, Some(&wish), status)
            .await;
        answer["code"].as_str().unwrap().to_owned()
    };
    assert_eq!(refused(&owner, 409).await, "off");

    // A model that writes cannot paint, and the other way round.
    let settings = |task: &str, model: &str| {
        json!({"on": true, "address": base, "cents_per_month": 100,
            "tasks": [{"name": task, "model": model}]})
    };
    for (task, model) in [
        ("covers", "gpt-6.2-sol"),
        ("assistant", "gpt-image-2.5-flare"),
    ] {
        let wrong = settings(task, model);
        owner
            .request(Method::PUT, "/v1/admin/ai", Some(&wrong), 400)
            .await;
    }
    let chosen = settings("covers", "gpt-image-2.5-flare");
    let view = owner
        .request(Method::PUT, "/v1/admin/ai", Some(&chosen), 200)
        .await;
    let covers = view["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["name"] == "covers")
        .unwrap();
    assert_eq!(covers["needs"], "pictures");
    owner
        .request(
            Method::PUT,
            "/v1/admin/ai/key",
            Some(&json!({ "key": KEY })),
            200,
        )
        .await;

    let (kind, bytes) = owner.painted(&suggest, &wish).await;
    assert_eq!((kind.as_str(), bytes), ("image/png", picture()));
    let sent = told.lock().unwrap().asked.pop().unwrap().1;
    assert_eq!(sent["model"], "gpt-image-2.5-flare");
    let prompt = sent["prompt"].as_str().unwrap();
    for part in ["Night drive", "Dream Trance", "1990s", "a lighthouse"] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
    // No song and no artist leaves the server.
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT display_title FROM entities WHERE kind IN ('track','album','artist')",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(!names.is_empty() && names.iter().all(|name| !prompt.contains(name.as_str())));
    // 100 tokens at 5 dollars and 439 at 30 dollars for a million.
    let micros: i64 =
        sqlx::query_scalar("SELECT sum(micros)::bigint FROM ai_use WHERE task='covers'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(micros, 500 + 13_170);
    // Nothing is kept until the person uploads it.
    let kept: Option<String> =
        sqlx::query_scalar("SELECT cover FROM lists WHERE origin='saved' AND id=$1")
            .bind(list)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(kept, None);

    told.lock().unwrap().refuse = Some((400, "moderation_blocked"));
    assert_eq!(refused(&owner, 409).await, "declined");
    // The playlist of another account does not exist for this one.
    assert_eq!(refused(&other, 404).await, "not_found");
    let long = json!({"wish": "a".repeat(301)});
    owner
        .request(Method::POST, &suggest, Some(&long), 400)
        .await;
    provider.abort();
}
