use std::collections::BTreeMap;

use reqwest::Method;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

type Items = BTreeMap<&'static str, Uuid>;
type Source<'a> = (&'a str, i32, Option<u64>, &'a [(u64, u64)]);

async fn seed(db: &PgPool, library: Uuid) -> Items {
    let rows: &[(&str, &[Source<'_>])] = &[
        (
            "multipart",
            &[
                ("default", 10, Some(100), &[(80, 100)]),
                ("extended", 10, Some(160), &[(130, 160)]),
                ("final", 20, Some(80), &[(50, 60), (65, 80)]),
            ],
        ),
        (
            "unknown_prefix",
            &[("unknown", 1, None, &[]), ("last", 2, Some(100), &[])],
        ),
        (
            "unknown_tail",
            &[("known", 1, Some(100), &[]), ("tail", 2, None, &[])],
        ),
        ("single", &[("only", 11, Some(120), &[])]),
    ];
    let mut ids = Items::new();
    for (title, files) in rows {
        let item = Uuid::new_v4();
        ids.insert(title, item);
        sqlx::query("INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind) VALUES($1,$2,$3,$3,$3,$3,'movie')")
            .bind(item).bind(library).bind(title).execute(db).await.unwrap();
        for (key, order, seconds, credits) in *files {
            // Pick the short cut deterministically before playback chooses an edition.
            let file = if *key == "default" {
                Uuid::from_u128(0x00000000_0000_4000_8000_000000000022)
            } else {
                Uuid::new_v4()
            };
            ids.insert(key, file);
            let duration = seconds.map(|seconds| i64::try_from(seconds * 1000).unwrap());
            sqlx::query("INSERT INTO library_files(id,library_path_id,path,class,size_bytes,modified_at,content_stamp,duration_ms,probed_at,container,library_id)
                SELECT $1,id,$3,'primary',123,now(),$4,$5,now(),'mp4',library_id FROM library_paths WHERE library_id=$2")
                .bind(file).bind(library).bind(format!("{key}.mp4")).bind(key).bind(duration).execute(db).await.unwrap();
            sqlx::query("INSERT INTO file_streams(file_id,kind,codec,width,height) VALUES($1,'video','h264',640,360)")
                .bind(file).execute(db).await.unwrap();
            for (ordinal, (start, end)) in credits.iter().enumerate() {
                sqlx::query("INSERT INTO segments(owner,id,source,file_id,kind,title,start_ms,end_ms,ordinal) VALUES('file',uuidv7(),'local',$1,'chapter','End Credits',$2,$3,$4)")
                    .bind(file).bind(i64::try_from(start*1000).unwrap()).bind(i64::try_from(end*1000).unwrap())
                    .bind(i32::try_from(ordinal).unwrap()).execute(db).await.unwrap();
            }
            sqlx::query("INSERT INTO entity_files(entity_id,file_id,part_number,library_id) SELECT id,$2,$3,library_id FROM entities WHERE id=$1")
                .bind(item)
                .bind(file)
                .bind(order)
                .execute(db)
                .await
                .unwrap();
        }
    }
    ids
}

struct Playback {
    item: Uuid,
    file: Uuid,
    id: Uuid,
}

impl Playback {
    async fn seed(
        db: &PgPool,
        api: &Api<'_>,
        item: Uuid,
        parts: &[(Uuid, Option<u64>)],
        index: usize,
    ) -> Self {
        let file = parts[index].0;
        let ticket = Uuid::new_v4();
        let id = Uuid::new_v4();
        let start = parts[..index]
            .iter()
            .try_fold(0_u64, |total, (_, duration)| Some(total + (*duration)?));
        let session = Sha256::digest(api.session_token().as_bytes()).to_vec();
        let stored = sqlx::query("INSERT INTO playbacks(id,account_id,account_session_id,entity_id,file_id,ticket_hash,file_stamp,mode,part_start_ms,part_duration_ms)
            SELECT $1,s.account_id,s.id,$2,f.id,$3,f.content_stamp,'direct',$4,$5 FROM library_files f
            JOIN account_sessions s ON s.token_hash=$6 WHERE f.id=$7")
            .bind(id).bind(item).bind(Sha256::digest(ticket.as_bytes()).to_vec())
            .bind(start.map(|ms| i64::try_from(ms).unwrap()))
            .bind(parts[index].1.map(|ms| i64::try_from(ms).unwrap()))
            .bind(session).bind(file).execute(db).await.unwrap();
        assert_eq!(stored.rows_affected(), 1);
        Self { item, file, id }
    }

    async fn report(
        &self,
        api: &Api<'_>,
        local: u64,
        stamp: &str,
        finished: bool,
        code: u16,
    ) -> Value {
        save(api, self.item, local, json!({"file_id":self.file,"playback_id":self.id,"observed_at":stamp,"finished":finished}), code).await
    }
}

async fn save(api: &Api<'_>, item: Uuid, position: u64, extra: Value, code: u16) -> Value {
    let mut data = json!({"position": position, "unit": "ms"});
    data.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    api.request(
        Method::PUT,
        &format!("/v1/items/{item}/progress?return_item=true"),
        Some(&data),
        code,
    )
    .await
}

async fn detail(api: &Api<'_>, item: Uuid) -> Value {
    api.get(&format!("/v1/items/{item}")).await["item"].take()
}

async fn stamps(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        r#"SELECT to_char((now() - interval '1 minute' + make_interval(secs=>i)) AT TIME ZONE 'UTC',
        'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') FROM generate_series(0,24) i ORDER BY i"#,
    )
    .fetch_all(db)
    .await
    .unwrap()
}

async fn clock(db: &PgPool, future: bool) -> String {
    sqlx::query_scalar(r#"SELECT to_char((now() + CASE WHEN $1 THEN interval '1 day' ELSE interval '0' END) AT TIME ZONE 'UTC',
        'YYYY-MM-DD"T"HH24:MI:SS.US"Z"')"#).bind(future).fetch_one(db).await.unwrap()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn session_bound_video_progress() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let library = service
        .json(&[
            "library",
            "add",
            "cinema",
            "movies",
            folder.path().to_str().unwrap(),
        ])
        .await;
    let library = Uuid::parse_str(library.as_str().unwrap()).unwrap();
    let ids = seed(&db, library).await;
    let owner = service.account("alice", "cinema").await;
    let other = service.account("other", "cinema").await;
    let server = service.start("serve").await;
    let alice = Api::login(&service, &server, &owner).await;
    let remote = Api::login(&service, &server, &owner).await;
    let stranger = Api::login(&service, &server, &other).await;
    let times = stamps(&db).await;
    let first = multipart(&db, &alice, &remote, &stranger, &ids, &times).await;
    unknown_durations(&db, &alice, &ids).await;

    let item = ids["multipart"];
    let choices = || {
        sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT preferred_file_id FROM account_items p
        JOIN accounts a ON a.id=p.account_id WHERE p.position_unit IS NOT NULL AND p.entity_id=$1 AND a.username='other'",
        )
        .bind(item)
        .fetch_one(&db)
    };
    save(&stranger, item, 12_000, json!({}), 200).await;
    assert_eq!(choices().await.unwrap(), None);
    save(
        &stranger,
        item,
        15_000,
        json!({"file_id":ids["extended"]}),
        200,
    )
    .await;
    assert_eq!(choices().await.unwrap(), Some(ids["extended"]));
    save(&stranger, item, 18_000, json!({}), 200).await;
    assert_eq!(choices().await.unwrap(), Some(ids["extended"]));
    access(&db, &service, &alice, &remote, &ids, &first, &times[10]).await;
    let single = ids["single"];
    assert_eq!(
        save(&alice, single, 1000, json!({}), 200).await["position"],
        1000
    );
    assert_eq!(
        save(
            &alice,
            single,
            2000,
            json!({"file_id":ids["only"],"finished":true}),
            200
        )
        .await["finished"],
        true
    );
    assert_eq!(
        save(
            &stranger,
            item,
            100_000,
            json!({"file_id":ids["default"],"finished":true}),
            200
        )
        .await["finished"],
        false
    );
    let last = save(
        &stranger,
        item,
        65_000,
        json!({"file_id":ids["final"]}),
        200,
    )
    .await;
    assert_eq!(last["position"], 165_000);
    assert_eq!(last["finished"], true);
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn play_history_and_statistics() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let folder = folder.path().to_str().unwrap();
    let library = service
        .json(&["library", "add", "cinema", "movies", folder])
        .await;
    let ids = seed(&db, Uuid::parse_str(library.as_str().unwrap()).unwrap()).await;
    let account = service.account("other", "cinema").await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &account).await;
    plays(&db, &api, ids["single"]).await;
    server.stop().await;
}

/// One film is one play across sessions, and only real time counts.
async fn plays(db: &PgPool, api: &Api<'_>, film: Uuid) {
    let earlier = async || {
        sqlx::query("UPDATE play_events SET started_at=started_at-interval '20 seconds',last_at=last_at-interval '20 seconds' WHERE entity_id=$1")
            .bind(film).execute(db).await.unwrap();
    };
    let rows = async || -> Vec<(i64, bool)> {
        sqlx::query_as(
            "SELECT e.played_ms,e.completed FROM play_events e JOIN accounts a ON a.id=e.account_id
             WHERE e.entity_id=$1 AND a.username='other' ORDER BY e.started_at",
        )
        .bind(film)
        .fetch_all(db)
        .await
        .unwrap()
    };
    save(api, film, 10_000, json!({}), 200).await;
    earlier().await;
    save(api, film, 25_000, json!({}), 200).await;
    assert_eq!(rows().await, [(15_000, false)]);
    // Seeking ahead adds no more than the moment it took.
    save(api, film, 100_000, json!({}), 200).await;
    let [(played, false)] = rows().await[..] else {
        panic!("one unfinished play")
    };
    assert!((15_000..20_000).contains(&played));
    earlier().await;
    for position in [118_000, 119_000] {
        save(api, film, position, json!({}), 200).await;
        assert!(matches!(rows().await[..], [(_, true)]));
    }
    save(api, film, 1000, json!({}), 200).await;
    assert!(matches!(rows().await[..], [(_, true), (_, false)]));
    let count: i32 = sqlx::query_scalar(
        "SELECT p.play_count FROM account_items p JOIN accounts a ON a.id=p.account_id
         WHERE p.position_unit IS NOT NULL AND p.entity_id=$1 AND a.username='other'",
    )
    .bind(film)
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(count, 1);

    let stats = api.get("/v1/profile/stats?days=7&utc_offset=60").await;
    let movies = &stats["totals"][0];
    assert_eq!(movies["group"], "movies");
    assert_eq!(movies["plays"], 1);
    assert!(movies["played_ms"].as_i64().unwrap() >= 30_000);
    assert_eq!(stats["span"], "day");
    assert_eq!(stats["streak"], 1);
    assert!(
        stats["top"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == json!(film))
    );
    assert_eq!(api.get("/v1/profile/stats").await["span"], "month");
    assert_eq!(
        api.get("/v1/profile/stats?group=music").await["totals"],
        json!([])
    );
    api.request(Method::GET, "/v1/profile/stats?days=0", None, 400)
        .await;
}

async fn multipart(
    db: &PgPool,
    alice: &Api<'_>,
    remote: &Api<'_>,
    stranger: &Api<'_>,
    ids: &Items,
    times: &[String],
) -> Playback {
    let item = ids["multipart"];
    let parts = [
        (ids["extended"], Some(160_000)),
        (ids["final"], Some(80_000)),
    ];
    let first = Playback::seed(db, alice, item, &parts, 0).await;
    let last = Playback::seed(db, alice, item, &parts, 1).await;
    let other = Playback::seed(db, remote, item, &parts, 1).await;
    assert_eq!(detail(alice, item).await["duration_ms"], 180_000);
    save(
        alice,
        item,
        1,
        json!({"playback_id":first.id,"observed_at":times[0]}),
        400,
    )
    .await;
    save(
        alice,
        item,
        1,
        json!({"playback_id":first.id,"file_id":first.file}),
        400,
    )
    .await;
    save(
        alice,
        item,
        1000,
        json!({"playback_id":first.id,"file_id":last.file,"observed_at":times[0]}),
        404,
    )
    .await;
    save(
        alice,
        ids["single"],
        1000,
        json!({"playback_id":first.id,"file_id":first.file,"observed_at":times[0]}),
        404,
    )
    .await;
    for api in [remote, stranger] {
        first.report(api, 1000, &times[0], false, 404).await;
    }

    let early = first.report(alice, 2500, &times[0], true, 200).await;
    assert_eq!(early["position"], 2500);
    assert_eq!(early["finished"], false);
    assert_eq!(early["duration_ms"], 240_000);
    assert_eq!(early["progress_fraction"], 2500.0 / 240_000.0);
    assert_eq!(detail(remote, item).await["duration_ms"], 240_000);
    assert_eq!(detail(stranger, item).await["duration_ms"], 180_000);
    let titles = remote.get("/v1/browse?view=library&group=movies").await;
    let saved = titles["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == json!(item))
        .unwrap();
    assert_eq!(saved["duration_ms"], 240_000);
    assert_eq!(
        first.report(alice, 140_000, &times[1], false, 200).await["finished"],
        false
    );
    let first_end = first.report(alice, 160_000, &times[2], true, 200).await;
    assert_eq!(first_end["position"], 160_000);
    assert_eq!(first_end["finished"], false);
    let in_final = last.report(alice, 10_000, &times[3], true, 200).await;
    assert_eq!(in_final["position"], 170_000);
    assert_eq!(in_final["finished"], false);
    assert_eq!(
        other.report(remote, 10_000, &times[5], false, 200).await["progress_at"],
        in_final["progress_at"]
    );
    assert_eq!(
        last.report(alice, 4000, &times[4], false, 200).await["position"],
        170_000
    );
    assert_eq!(
        last.report(alice, 1000, &times[5], false, 200).await["position"],
        170_000
    );
    let post_credit = other.report(remote, 55_000, &times[6], false, 200).await;
    assert_eq!(post_credit["position"], 215_000);
    assert_eq!(post_credit["finished"], false);
    let end = last.report(alice, 65_000, &times[7], false, 200).await;
    assert_eq!(end["position"], 225_000);
    assert_eq!(end["finished"], true);
    assert_eq!(end["progress_fraction"].as_f64(), Some(1.0));
    assert_eq!(end["resume_position"], 0);
    assert!(
        !remote.get("/v1/browse?view=home").await["shelves"]["continuing"]
            .as_array()
            .unwrap()
            .contains(&json!(item))
    );
    assert_eq!(
        last.report(alice, 250_000, &times[8], false, 200).await["position"],
        240_000
    );
    let future = clock(db, true).await;
    last.report(alice, 80_000, &future, false, 200).await;
    let current = clock(db, false).await;
    assert_eq!(
        other.report(remote, 12_000, &current, false, 200).await["position"],
        172_000
    );
    assert_eq!(
        last.report(alice, 80_000, &future, false, 200).await["position"],
        172_000
    );
    sqlx::query("DELETE FROM playbacks WHERE id=$1")
        .bind(last.id)
        .execute(db)
        .await
        .unwrap();
    assert_eq!(detail(remote, item).await["duration_ms"], 240_000);
    last.report(alice, 1100, &times[9], false, 404).await;
    first
}

async fn unknown_durations(db: &PgPool, api: &Api<'_>, ids: &Items) {
    let times = stamps(db).await;
    let prefix = ids["unknown_prefix"];
    let playback = Playback::seed(
        db,
        api,
        prefix,
        &[(ids["unknown"], None), (ids["last"], Some(100_000))],
        1,
    )
    .await;
    let mid = playback.report(api, 20_000, &times[0], false, 200).await;
    for key in ["duration_ms", "position", "progress_fraction"] {
        assert!(mid[key].is_null());
    }
    assert_eq!(mid["finished"], false);
    let action = api
        .get(&format!("/v1/browse?view=detail&id={prefix}"))
        .await["detail"]["primary"]
        .take();
    assert_eq!(action["action"], "resume");
    assert!(action["position_ms"].is_null());
    let end = playback.report(api, 96_000, &times[1], false, 200).await;
    assert!(end["position"].is_null());
    assert_eq!(end["finished"], true);
    assert_eq!(end["progress_fraction"].as_f64(), Some(1.0));
    let clear = api
        .request(
            Method::PUT,
            &format!("/v1/items/{prefix}/watched?return_item=true"),
            Some(&json!({"finished":false})),
            200,
        )
        .await;
    assert_eq!(clear["position"], 0);
    assert_eq!(clear["finished"], false);
    assert_eq!(clear["progress_fraction"].as_f64(), Some(0.0));
    let tail = ids["unknown_tail"];
    let first = (ids["known"], Some(100_000));
    let playback = Playback::seed(db, api, tail, &[first, (ids["tail"], None)], 1).await;
    let row = playback.report(api, 40_000, &times[2], true, 200).await;
    assert_eq!(row["position"], 140_000);
    assert!(row["duration_ms"].is_null() && row["progress_fraction"].is_null());
    assert_eq!(row["finished"], false);
    // A missing file must not turn its predecessor into the end of the movie.
    sqlx::query("UPDATE library_files SET status='missing' WHERE id=$1")
        .bind(playback.file)
        .execute(db)
        .await
        .unwrap();
    let playback = Playback::seed(db, api, tail, &[first], 0).await;
    assert_eq!(
        playback.report(api, 98_000, &times[3], true, 200).await["finished"],
        false
    );
}

async fn access(
    db: &PgPool,
    service: &Service,
    alice: &Api<'_>,
    remote: &Api<'_>,
    ids: &Items,
    first: &Playback,
    stamp: &str,
) {
    sqlx::query("UPDATE library_files SET content_stamp='updated' WHERE id=$1")
        .bind(first.file)
        .execute(db)
        .await
        .unwrap();
    assert_eq!(
        first.report(alice, 5000, stamp, false, 409).await["code"],
        "rescan_required"
    );
    sqlx::query("UPDATE library_files SET content_stamp='extended',status='missing' WHERE id=$1")
        .bind(first.file)
        .execute(db)
        .await
        .unwrap();
    first.report(alice, 5000, stamp, false, 404).await;
    sqlx::query("UPDATE library_files SET status='ok' WHERE id=$1")
        .bind(first.file)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM entity_files WHERE entity_id=$1 AND file_id=$2")
        .bind(first.item)
        .bind(first.file)
        .execute(db)
        .await
        .unwrap();
    first.report(alice, 5000, stamp, false, 404).await;
    sqlx::query("INSERT INTO entity_files(entity_id,file_id,part_number,library_id) SELECT id,$2,10,library_id FROM entities WHERE id=$1")
        .bind(first.item)
        .bind(first.file)
        .execute(db)
        .await
        .unwrap();
    let expired = Playback::seed(
        db,
        alice,
        first.item,
        &[(first.file, Some(160_000)), (ids["final"], Some(80_000))],
        0,
    )
    .await;
    sqlx::query("UPDATE playbacks SET created_at=now()-interval '2 hours',expires_at=now()-interval '1 hour' WHERE id=$1").bind(expired.id).execute(db).await.unwrap();
    expired.report(alice, 5000, stamp, false, 404).await;
    let playback = Playback::seed(
        db,
        remote,
        first.item,
        &[(first.file, Some(160_000)), (ids["final"], Some(80_000))],
        0,
    )
    .await;
    sqlx::query("DELETE FROM library_access WHERE library_id=(SELECT library_id FROM entities WHERE id=$1) AND account_id=(SELECT id FROM accounts WHERE username='alice')").bind(first.item).execute(db).await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM playbacks WHERE id=$1")
        .bind(playback.id)
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(count, 1);
    playback.report(remote, 5000, stamp, false, 404).await;
    service.cli(&["user", "grant", "alice", "cinema"]).await;
    remote
        .request(Method::DELETE, "/v1/sessions/current", None, 204)
        .await;
    playback.report(remote, 5000, stamp, false, 401).await;
}
