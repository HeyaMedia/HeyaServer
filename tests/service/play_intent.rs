use std::fs;
use std::path::Path;
use std::time::Duration;

use reqwest::{Client, Method};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::process::Command;
use uuid::Uuid;

use super::support::{Api, Postgres, Service, command_output, stdout};

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn session(row: &Value) -> String {
    format!("/v1/play/{}", text(&row["playback"]["id"]))
}

async fn play(api: &Api<'_>, item: Uuid, intent: &str, extra: Value, status: u16) -> Value {
    let mut body = json!({"item": item, "intent": intent, "profile":{"preset":"native","hdr":false,"hls":true}});
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    api.request(Method::POST, "/v1/play", Some(&body), status)
        .await
}

async fn start(api: &Api<'_>, item: Uuid) -> Value {
    play(api, item, "start", json!({}), 201).await
}

async fn report(db: &PgPool, api: &Api<'_>, row: &Value, ms: u64, status: u16) -> Value {
    let observed: String = sqlx::query_scalar(
        r#"SELECT to_char(now() AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.US"Z"')"#,
    )
    .fetch_one(db)
    .await
    .unwrap();
    api.request(
        Method::PUT,
        &format!("/v1/items/{}/progress?return_item=true", text(&row["item"]["id"])),
        Some(&json!({"unit":"ms","position":ms,"file_id":row["file_id"],"playback_id":row["playback"]["id"],"observed_at":observed})),
        status,
    ).await
}

async fn next(api: &Api<'_>, row: &Value, automatic: bool, status: u16) -> Value {
    api.request(
        Method::POST,
        &format!("{}/next", session(row)),
        Some(&json!({"automatic":automatic})),
        status,
    )
    .await
}

async fn renew(api: &Api<'_>, row: &Value, ms: u64, status: u16) -> Value {
    api.request(
        Method::POST,
        &format!("{}/renew", session(row)),
        Some(&json!({"part_position_ms":ms})),
        status,
    )
    .await
}

async fn invalid_ticket(guest: &Api<'_>, row: &Value) {
    guest
        .request(Method::GET, text(&row["playback"]["url"]), None, 404)
        .await;
}

async fn fixture(folder: &Path) {
    let sample = folder.join("sample.mp4");
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=640x480:r=1",
            "-t",
            "120",
            "-an",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "libx264",
            "-movflags",
            "+faststart",
        ])
        .arg(&sample);
    stdout(
        command_output(ffmpeg, Duration::from_secs(20)).await,
        "generate video fixture",
        true,
    );

    let film = folder.join("movies/Two Parts (2025)");
    let season = folder.join("tv/Tides (2025)/Season 01");
    fs::create_dir_all(&film).unwrap();
    fs::create_dir_all(&season).unwrap();
    for i in 1..=2 {
        fs::copy(&sample, film.join(format!("Two Parts (2025) - cd{i}.mp4"))).unwrap();
    }
    for i in 1..=5 {
        fs::copy(
            &sample,
            season.join(format!("Tides (2025) - S01E{i:02}.mp4")),
        )
        .unwrap();
    }
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, and FFmpeg"]
async fn video_intents_and_automatic_transitions() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    fixture(folder.path()).await;
    for library in ["movies", "tv"] {
        service
            .cli(&[
                "library",
                "add",
                library,
                library,
                folder.path().join(library).to_str().unwrap(),
            ])
            .await;
        service.cli(&["library", "scan", library]).await;
    }
    let movie: Uuid = sqlx::query_scalar("SELECT id FROM entities WHERE kind='movie'")
        .fetch_one(&db)
        .await
        .unwrap();
    let series: Uuid = sqlx::query_scalar("SELECT id FROM entities WHERE kind='series'")
        .fetch_one(&db)
        .await
        .unwrap();
    let episodes: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM entity_specs WHERE kind='episode' ORDER BY episode_number",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(episodes.len(), 5);
    let account = service.account("viewer", "movies").await;
    service.cli(&["user", "grant", "viewer", "tv"]).await;
    let running = service.start("serve").await;
    let viewer = Api::login(&service, &running, &account).await;
    let device = Api::login(&service, &running, &account).await;
    let guest = Api::public(&service, &running);
    play(&guest, movie, "start", json!({}), 401).await;
    play(
        &viewer,
        episodes[0],
        "episode",
        json!({"context":{"kind":"series","id":movie}}),
        404,
    )
    .await;
    let foreign_file: Uuid =
        sqlx::query_scalar("SELECT file_id FROM entity_files WHERE entity_id=$1")
            .bind(episodes[0])
            .fetch_one(&db)
            .await
            .unwrap();
    play(
        &viewer,
        movie,
        "start",
        json!({"file_id":foreign_file}),
        404,
    )
    .await;
    movie_transitions(&db, &viewer, &device, &guest, &running.url(""), movie).await;
    series_transitions(&db, &service, &viewer, &guest, series, &episodes).await;

    // A new server goes on with an open playback and its sequence.
    let open = start(&viewer, movie).await;
    let token = viewer.session_token().to_owned();
    running.stop().await;
    let running = service.start("serve").await;
    let viewer = Api::bearer(&service, &running, &token);
    let guest = Api::public(&service, &running);
    guest.media(text(&open["playback"]["url"])).await;
    let second = next(&viewer, &open, false, 201).await;
    assert_eq!(second["part_index"], 1);
    assert_eq!(second["position_ms"], 120_000);
    invalid_ticket(&guest, &open).await;
    let id = |started: &Value| text(&started["playback"]["id"]).parse::<Uuid>().unwrap();
    let kept: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM playbacks WHERE state IS NOT NULL AND id=ANY($1)")
            .bind([id(&open), id(&second)])
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(kept, [id(&second)]);
    running.stop().await;

    service.setting("PATH", folder.path().to_str().unwrap());
    let running = service.start("serve").await;
    let viewer = Api::login(&service, &running, &account).await;
    assert_eq!(
        start(&viewer, movie).await["playback"]["plan"]["action"],
        "direct"
    );
    for (hls, status, code) in [
        (false, 422, "no_compatible_output"),
        (true, 503, "transcoder_unavailable"),
    ] {
        let response = play(
            &viewer,
            movie,
            "start",
            json!({"profile":{"preset":"native","max_height":240,"hls":hls}}),
            status,
        )
        .await;
        assert_eq!(response["code"], code);
    }
    running.stop().await;
}

async fn movie_transitions(
    db: &PgPool,
    viewer: &Api<'_>,
    device: &Api<'_>,
    guest: &Api<'_>,
    base: &str,
    movie: Uuid,
) {
    let first = start(viewer, movie).await;
    assert_eq!(first["part_index"], 0);
    assert_eq!(first["duration_ms"], 240_000);
    assert_eq!(first["up_next"]["action"], "next_part");
    assert_eq!(first["up_next"]["show_at_ms"], 120_000);
    let tickets = || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM playbacks").fetch_one(db);
    assert_eq!(tickets().await.unwrap(), 1);
    let link = text(&first["playback"]["url"]);
    let mut decode = Command::new("ffmpeg");
    decode.args([
        "-nostdin",
        "-v",
        "error",
        "-i",
        &format!("{base}{link}"),
        "-frames:v",
        "1",
        "-f",
        "null",
        "-",
    ]);
    let output = command_output(decode, Duration::from_secs(20)).await;
    assert!(
        output.status.success(),
        "could not decode the first video frame"
    );
    assert_eq!(
        report(db, viewer, &first, 119_000, 200).await["finished"],
        false
    );
    report(db, device, &first, 1000, 404).await;
    next(device, &first, true, 404).await;
    renew(device, &first, 400, 404).await;

    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let endpoint = format!("{base}{}/next", session(&first));
    let transition = || async {
        let response = client
            .post(&endpoint)
            .bearer_auth(viewer.session_token())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body = response.bytes().await.unwrap();
        (status, serde_json::from_slice::<Value>(&body).unwrap())
    };
    let (left, right) = tokio::join!(transition(), transition());
    let mut results = [left, right];
    results.sort_by_key(|(status, _)| *status);
    assert_eq!(results[0].0, 201);
    // A request already in flight sees a changed playback. A later one
    // can arrive after the original session has been retired.
    match results[1].0 {
        409 => assert_eq!(results[1].1["code"], "playback_changed"),
        status => assert_eq!(status, 404),
    }
    let second = &results[0].1;
    assert_eq!(second["part_index"], 1);
    assert_eq!(second["part_position_ms"], 0);
    assert_eq!(second["position_ms"], 120_000);
    assert_eq!(second["up_next"]["action"], "none");
    assert_ne!(first["playback"]["id"], second["playback"]["id"]);
    invalid_ticket(guest, &first).await;
    report(db, viewer, &first, 119_500, 404).await;
    assert_eq!(tickets().await.unwrap(), 1);
    let progress = report(db, viewer, second, 5000, 200).await;
    assert_eq!(progress["position"], 125_000);
    assert_eq!(progress["finished"], false);
    let changed = viewer
        .request(
            Method::POST,
            &format!("{}/tracks", session(second)),
            Some(&json!({"subtitle_track":-1,"part_position_ms":5000})),
            200,
        )
        .await;
    assert_eq!(changed["reused"], true);
    assert!(changed["replacement"].is_null());
    let observed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM playbacks WHERE last_observed_at IS NOT NULL")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(observed, 1);
    let renewed = renew(viewer, second, 5100, 201).await;
    assert_eq!(renewed["part_position_ms"], 5100);
    assert_eq!(renewed["position_ms"], 125_100);
    invalid_ticket(guest, second).await;
    let resumed = play(device, movie, "resume", json!({}), 201).await;
    assert_eq!(resumed["position_ms"], 125_000);
    assert_eq!(resumed["part_index"], 1);
    assert_eq!(resumed["part_position_ms"], 5000);
    assert_eq!(
        report(db, device, &resumed, 119_000, 200).await["finished"],
        true
    );
    assert_eq!(
        play(viewer, movie, "resume", json!({}), 201).await["position_ms"],
        0
    );
    assert_eq!(next(viewer, &renewed, true, 409).await["code"], "no_next");
    sqlx::query("UPDATE playbacks SET created_at=now()-interval '4 hours', expires_at=now()-interval '1 second' WHERE file_id=$1")
        .bind(Uuid::parse_str(text(&renewed["file_id"])).unwrap())
        .execute(db)
        .await
        .unwrap();
    assert_eq!(
        renew(viewer, &renewed, 1, 410).await["code"],
        "playback_expired"
    );
    let file = Uuid::parse_str(text(&first["file_id"])).unwrap();
    sqlx::query("UPDATE library_files SET status='missing' WHERE id=$1")
        .bind(file)
        .execute(db)
        .await
        .unwrap();
    assert_eq!(
        play(viewer, movie, "start", json!({}), 422).await["code"],
        "missing_source"
    );
    sqlx::query("UPDATE library_files SET status='ok' WHERE id=$1")
        .bind(file)
        .execute(db)
        .await
        .unwrap();
}

/// Another 800 episodes for the show, in a season of their own.
async fn long_show(db: &PgPool, series: Uuid) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
           SELECT md5('long')::uuid,library_id,'long','Season 2','season 2','Season 2','season',id
           FROM entities WHERE id='{series}';
         INSERT INTO entity_specs(kind,id,season_number) VALUES('season',md5('long')::uuid,2);
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
           SELECT md5('long'||n)::uuid,s.library_id,'long'||n,'Part '||n,'part '||n,'Part '||n,'episode',s.id
           FROM entities s,generate_series(1,800) n WHERE s.id=md5('long')::uuid;
         INSERT INTO entity_specs(kind,id,episode_number)
           SELECT 'episode',md5('long'||n)::uuid,n FROM generate_series(1,800) n;
         INSERT INTO library_files(id,library_path_id,path,class,size_bytes,modified_at,content_stamp,status,library_id)
           SELECT e.id,p.id,e.entity_key||'.mp4','primary',123,now(),e.entity_key,'ok',e.library_id
           FROM entities e JOIN library_paths p ON p.library_id=e.library_id
           WHERE e.parent_id=md5('long')::uuid;
         INSERT INTO entity_files(entity_id,file_id,part_number,library_id)
           SELECT id,id,1,library_id FROM entities WHERE parent_id=md5('long')::uuid;
         ANALYZE entities; ANALYZE entity_specs; ANALYZE entity_files; ANALYZE library_files;"
    )))
    .execute(db)
    .await
    .unwrap();
}

async fn series_transitions(
    db: &PgPool,
    service: &Service,
    viewer: &Api<'_>,
    guest: &Api<'_>,
    series: Uuid,
    episodes: &[Uuid],
) {
    let preference = |value: bool, revision: Value| async move {
        viewer
            .request(
                Method::PATCH,
                "/v1/profile/preferences",
                Some(&json!({"revision":revision,"set":{"autoplay":value}})),
                200,
            )
            .await
    };
    let first = start(viewer, series).await;
    assert_eq!(first["item"]["id"], json!(episodes[0]));
    assert_eq!(first["up_next"]["item"]["id"], json!(episodes[1]));
    let episode = play(
        viewer,
        episodes[1],
        "episode",
        json!({"context":{"kind":"series","id":series}}),
        201,
    )
    .await;
    assert_eq!(episode["up_next"]["item"]["id"], json!(episodes[2]));
    assert_eq!(
        report(db, viewer, &episode, 118_000, 200).await["finished"],
        true
    );
    assert_eq!(
        play(viewer, series, "resume", json!({}), 201).await["item"]["id"],
        json!(episodes[2])
    );
    let random = play(viewer, series, "random", json!({}), 201).await;
    assert!(episodes.contains(&Uuid::parse_str(text(&random["item"]["id"])).unwrap()));
    let revision = preference(false, json!("0")).await["revision"].take();
    assert_eq!(
        next(viewer, &first, true, 409).await["code"],
        "autoplay_disabled"
    );
    let fresh = start(viewer, series).await;
    assert_eq!(fresh["up_next"]["autoplay"], false);
    assert_eq!(fresh["up_next"]["item"]["id"], json!(episodes[1]));
    assert_eq!(
        next(viewer, &fresh, false, 201).await["item"]["id"],
        json!(episodes[1])
    );
    preference(true, revision).await;
    let mut current = first;
    for (index, id) in episodes.iter().enumerate().take(4).skip(1) {
        current = next(viewer, &current, true, 201).await;
        assert_eq!(current["item"]["id"], json!(id));
        assert_eq!(current["up_next"]["consecutive"], index);
    }
    assert_eq!(current["up_next"]["requires_confirmation"], true);
    assert_eq!(
        next(viewer, &current, true, 409).await["code"],
        "confirmation_required"
    );
    let last = next(viewer, &current, false, 201).await;
    assert_eq!(last["up_next"]["consecutive"], 0);
    assert_eq!(last["up_next"]["action"], "none");
    long_show(db, series).await;
    // It took more than 20 seconds when each episode was compared with all.
    let before = std::time::Instant::now();
    let long = start(viewer, series).await;
    assert_eq!(long["item"]["id"], json!(episodes[0]));
    assert_eq!(long["up_next"]["item"]["id"], json!(episodes[1]));
    play(viewer, series, "resume", json!({}), 201).await;
    assert!(before.elapsed() < Duration::from_secs(4));
    service.cli(&["user", "revoke", "viewer", "tv"]).await;
    play(viewer, series, "start", json!({}), 404).await;
    invalid_ticket(guest, &last).await;
    next(viewer, &last, true, 404).await;
}
