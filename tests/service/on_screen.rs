use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    support::{Api, Postgres, Service, eventually},
    video_made::drawn,
};

/// Start the film as a client does, which queues the look at its pictures.
async fn play(api: &Api<'_>, film: Uuid) {
    let body = json!({"item": film, "intent": "start",
        "profile": {"preset": "native", "hdr": false, "hls": true}});
    api.request(Method::POST, "/v1/play", Some(&body), 201)
        .await;
}

async fn queued(db: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM river_job WHERE kind='on_screen'")
        .fetch_one(db)
        .await
        .unwrap()
}

/// The other jobs of a start are queued after this one.
async fn started(db: &PgPool) {
    eventually("the start has queued its jobs", async || {
        let found: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT FROM river_job WHERE kind='video_keyframes')")
                .fetch_one(db)
                .await
                .unwrap();
        found.then_some(())
    })
    .await;
}

async fn forget(db: &PgPool) {
    sqlx::raw_sql("DELETE FROM river_job")
        .execute(db)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn who_is_on_screen_is_asked_for_by_a_start_and_kept_with_the_file() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let media = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    let clip = media.path().join("Clip (2024).mp4");
    let encode = ["-c:v", "libx264", "-pix_fmt", "yuv420p"];
    drawn("color=blue:size=320x180:rate=24:d=12", &encode, &clip).await;
    service.cli(&["migrate"]).await;
    let root = media.path().to_str().unwrap();
    service
        .cli(&["library", "add", "films", "movies", root])
        .await;
    service.cli(&["library", "scan", "films"]).await;
    let (film, file, library): (Uuid, Uuid, Uuid) = sqlx::query_as(
        "SELECT x.entity_id,f.id,f.library_id FROM library_files f
         JOIN entity_files x ON x.file_id=f.id WHERE f.class='primary'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let owner = service.create_account("owner", true).await;
    let guest = service.create_account("guest", false).await;
    service.cli(&["user", "grant", "owner", "films"]).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let other = Api::login(&service, &server, &guest).await;
    let route = format!("/v1/items/{film}/on-screen");
    let settings = format!("/v1/admin/libraries/{library}");

    // Nothing is looked at before somebody starts the film.
    assert_eq!(api.get(&route).await["state"], "none");
    assert_eq!(queued(&db).await, 0);
    other.request(Method::GET, &route, None, 404).await;

    // A drawn film and a library that does not want it are left alone.
    sqlx::query("INSERT INTO entity_fields(field_type,ordinal,entity_id,key,value) VALUES('detail',0,$1,'genre','Animation')")
        .bind(film)
        .execute(&db)
        .await
        .unwrap();
    play(&api, film).await;
    started(&db).await;
    assert_eq!(queued(&db).await, 0);
    sqlx::query("DELETE FROM entity_fields WHERE field_type='detail' AND entity_id=$1 AND value='Animation'")
        .bind(film)
        .execute(&db)
        .await
        .unwrap();
    api.request(
        Method::PATCH,
        &settings,
        Some(&json!({"on_screen": false})),
        204,
    )
    .await;
    forget(&db).await;
    play(&api, film).await;
    started(&db).await;
    assert_eq!(queued(&db).await, 0);
    api.request(
        Method::PATCH,
        &settings,
        Some(&json!({"on_screen": true})),
        204,
    )
    .await;

    // A start asks for it, a little later than the start itself.
    forget(&db).await;
    play(&api, film).await;
    eventually("the film is queued", async || {
        (queued(&db).await == 1).then_some(())
    })
    .await;
    let later: bool = sqlx::query_scalar(
        "SELECT scheduled_at>now()+interval '5 seconds' FROM river_job WHERE kind='on_screen'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(later);
    assert_eq!(api.get(&route).await["state"], "working");

    // What was found: two people, one of them gone for a moment.
    sqlx::query(
        "WITH someone AS (
             INSERT INTO people(name) VALUES('Ada Actor'),('Ben Player') RETURNING id,name
         ), parts AS (
             INSERT INTO item_credits(credit_type,entity_id,person_id,role,character,ordinal)
             SELECT 'person',$1,id,'cast',CASE name WHEN 'Ada Actor' THEN 'Captain' ELSE 'Cook' END,
                 CASE name WHEN 'Ada Actor' THEN 0 ELSE 1 END FROM someone
         ), looked AS (
             INSERT INTO on_screen_files(file_id,stamp,state)
             SELECT id,content_stamp,'ready' FROM library_files WHERE id=$2 RETURNING file_id
         ) INSERT INTO face_intervals(interval_type,file_id,person_id,from_ms,to_ms,x,face_group)
         SELECT 'display',file_id,someone.id,t.a,t.b,t.x,0 FROM looked,someone,
             (VALUES ('Ada Actor',0,4000,250),('Ada Actor',8000,10000,300),
                     ('Ben Player',2000,4000,700)) t(name,a,b,x)
         WHERE t.name=someone.name",
    )
    .bind(film)
    .bind(file)
    .execute(&db)
    .await
    .unwrap();
    let found = api.get(&route).await;
    assert_eq!(found["state"], "ready");
    let people = found["people"].as_array().unwrap();
    assert_eq!(people.len(), 2);
    assert_eq!(people[0]["character"], "Captain");
    assert_eq!(
        people[0]["seen"],
        json!([[0, 4000, 250], [8000, 10000, 300]])
    );
    assert_eq!(people[0]["scenes"], json!([[0, 10000]]));
    assert_eq!(people[1]["scenes"], json!([[2000, 4000]]));

    // A library that is switched off shows nothing, and what was found comes
    // back with the switch.
    for (on, state, people) in [(false, "none", 0), (true, "ready", 2)] {
        let change = json!({"on_screen": on});
        api.request(Method::PATCH, &settings, Some(&change), 204)
            .await;
        let shown = api.get(&route).await;
        assert_eq!(shown["state"], state);
        assert_eq!(shown["people"].as_array().unwrap().len(), people);
    }

    // It is made once, for this content of the file. A look that failed is
    // tried again after some days.
    for (state, days, jobs) in [("ready", 30, 0), ("failed", 1, 0), ("failed", 4, 1)] {
        sqlx::query("UPDATE on_screen_files SET state=$1,at=now()-make_interval(days=>$2)")
            .bind(state)
            .bind(days)
            .execute(&db)
            .await
            .unwrap();
        forget(&db).await;
        play(&api, film).await;
        started(&db).await;
        assert_eq!(queued(&db).await, jobs, "{state} {days}");
    }
    forget(&db).await;
    sqlx::query("UPDATE on_screen_files SET stamp='another'")
        .execute(&db)
        .await
        .unwrap();
    let old = api.get(&route).await;
    assert_eq!(
        (&old["state"], &old["people"]),
        (&json!("none"), &json!([]))
    );
    server.stop().await;
}

/// A face as 128 numbers that is like no face at another place.
fn face(at: usize) -> Vec<f32> {
    let mut face = vec![0.; 128];
    face[at] = 1.;
    face
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn a_wrong_name_is_corrected_for_the_whole_show_and_the_next_episode_is_looked_at() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let media = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    let season = media.path().join("Clip (2024)/Season 01");
    std::fs::create_dir_all(&season).unwrap();
    let encode = ["-c:v", "libx264", "-pix_fmt", "yuv420p"];
    for (name, color) in [("Clip S01E01.mp4", "blue"), ("Clip S01E02.mp4", "red")] {
        let source = format!("color={color}:size=320x180:rate=24:d=12");
        drawn(&source, &encode, &season.join(name)).await;
    }
    service.cli(&["migrate"]).await;
    let root = media.path().to_str().unwrap();
    service.cli(&["library", "add", "shows", "tv", root]).await;
    service.cli(&["library", "scan", "shows"]).await;
    let episodes: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT e.id,x.file_id FROM entity_specs t JOIN entities e ON t.kind='episode' AND e.id=t.id
         JOIN entity_files x ON x.entity_id=e.id ORDER BY t.episode_number",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    let [(first, first_file), (second, second_file)] = episodes[..] else {
        panic!("two episodes, not {episodes:?}");
    };
    let mut people = Vec::new();
    for name in ["Ada Actor", "Ben Player"] {
        let person: Uuid = sqlx::query_scalar(
            "WITH p AS (INSERT INTO people(name) VALUES($1) RETURNING id)
             INSERT INTO item_credits(credit_type,entity_id,person_id,role,ordinal)
             SELECT 'person',e.id,p.id,'cast',0 FROM p,entities e WHERE e.kind='series'
             RETURNING person_id",
        )
        .bind(name)
        .fetch_one(&db)
        .await
        .unwrap();
        people.push(person);
    }
    let (ada, ben) = (people[0], people[1]);
    // Both episodes were looked at. One face is called Ada, another nobody.
    for file in [first_file, second_file] {
        sqlx::query(
            "INSERT INTO on_screen_files(file_id,stamp,state)
             SELECT id,content_stamp,'ready' FROM library_files WHERE id=$1",
        )
        .bind(file)
        .execute(&db)
        .await
        .unwrap();
        for (number, person) in [(0, Some(ada)), (1, None)] {
            sqlx::query(
                "INSERT INTO on_screen_groups(file_id,face_group,person_id,face)
                 VALUES($1,$2,$3,$4)",
            )
            .bind(file)
            .bind(number)
            .bind(person)
            .bind(face(number as usize))
            .execute(&db)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO face_intervals(interval_type,file_id,observed_group,from_ms,to_ms,x) VALUES('observation',$1,$2,0,4000,250),('observation',$1,$2,6000,9000,300)",
            )
            .bind(file)
            .bind(number)
            .execute(&db)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO face_intervals(interval_type,file_id,person_id,from_ms,to_ms,x,face_group)
             VALUES('display',$1,$2,0,4000,250,0)",
        )
        .bind(file)
        .bind(ada)
        .execute(&db)
        .await
        .unwrap();
    }
    let owner = service.create_account("owner", true).await;
    let guest = service.create_account("guest", false).await;
    for name in ["owner", "guest"] {
        service.cli(&["user", "grant", name, "shows"]).await;
    }
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let other = Api::login(&service, &server, &guest).await;

    let route = format!("/v1/items/{first}/on-screen/name");
    let wrong = |is: Option<Uuid>, person: Uuid, at: i64| json!({"file_id": first_file, "person_id": person, "at_ms": at, "is": is});
    let put = Method::PUT;
    other
        .request(put.clone(), &route, Some(&wrong(Some(ben), ada, 1000)), 403)
        .await;
    // Nobody of that name is there at that time, and a stranger is no cast.
    api.request(put.clone(), &route, Some(&wrong(Some(ben), ada, 5000)), 409)
        .await;
    let stranger = Some(Uuid::now_v7());
    api.request(put.clone(), &route, Some(&wrong(stranger, ada, 1000)), 422)
        .await;
    api.request(put.clone(), &route, Some(&wrong(Some(ben), ada, 1000)), 204)
        .await;
    // The word goes for all times of the face, in both episodes.
    for episode in [first, second] {
        let found = api.get(&format!("/v1/items/{episode}/on-screen")).await;
        let people = found["people"].as_array().unwrap();
        assert_eq!(people.len(), 1, "{found}");
        assert_eq!(people[0]["name"], "Ben Player");
        assert_eq!(
            people[0]["seen"],
            json!([[0, 4000, 250], [6000, 9000, 300]])
        );
    }
    // A second word takes the place of the first.
    api.request(put, &route, Some(&wrong(None, ben, 7000)), 204)
        .await;
    let found = api.get(&format!("/v1/items/{second}/on-screen")).await;
    assert_eq!(found["people"], json!([]));
    let words: Vec<Option<Uuid>> =
        sqlx::query_scalar("SELECT person_id FROM face_examples WHERE example_type='manual'")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(words, [None]);

    // The first is known, so its start asks for the second.
    sqlx::query("DELETE FROM on_screen_files WHERE file_id=$1")
        .bind(second_file)
        .execute(&db)
        .await
        .unwrap();
    forget(&db).await;
    play(&api, first).await;
    started(&db).await;
    let asked: Vec<String> =
        sqlx::query_scalar("SELECT args->>'item_id' FROM river_job WHERE kind='on_screen'")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(asked, [second_file.to_string()]);
    server.stop().await;
}

/// The whole way with a real clip, by hand. The folder holds `clip.mp4` and
/// `cast.json`, a list of `[name, address of the photo]`. It fetches the models
/// and the photos.
#[tokio::test]
#[ignore = "requires Docker, FFmpeg, the internet and a clip in HEYA_TEST_ON_SCREEN"]
async fn a_real_clip_shows_its_cast() {
    let Some(dir) = std::env::var_os("HEYA_TEST_ON_SCREEN").map(std::path::PathBuf::from) else {
        return;
    };
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let media = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    let show = media.path().join("Clip (2024)");
    std::fs::create_dir_all(show.join("Season 01")).unwrap();
    for name in ["Season 01/Clip S01E01.mp4", "Season 01/Clip S01E02.mp4"] {
        std::fs::copy(dir.join("clip.mp4"), show.join(name)).unwrap();
    }
    service.cli(&["migrate"]).await;
    let root = media.path().to_str().unwrap();
    service.cli(&["library", "add", "shows", "tv", root]).await;
    service.cli(&["library", "scan", "shows"]).await;
    let cast: Vec<(String, String)> =
        serde_json::from_slice(&std::fs::read(dir.join("cast.json")).unwrap()).unwrap();
    for (place, (name, photo)) in (0_i32..).zip(cast) {
        sqlx::query(
            "WITH p AS (INSERT INTO people(name,photo) VALUES($1,$2) RETURNING id)
             INSERT INTO item_credits(credit_type,entity_id,person_id,role,ordinal)
             SELECT 'person',e.id,p.id,'cast',$3 FROM p,entities e WHERE e.kind='series'",
        )
        .bind(name)
        .bind(photo)
        .bind(place)
        .execute(&db)
        .await
        .unwrap();
    }
    let owner = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "shows"]).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let worker = service.start("worker").await;
    let episodes: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM entities WHERE kind='episode' ORDER BY sort_title,entity_key",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    for episode in episodes {
        play(&api, episode).await;
        let begun = std::time::Instant::now();
        let route = format!("/v1/items/{episode}/on-screen");
        let found = loop {
            let found: Value = api.get(&route).await;
            if found["state"] == "ready" {
                break found;
            }
            assert!(begun.elapsed() < Duration::from_secs(400), "{found}");
            tokio::time::sleep(Duration::from_millis(500)).await;
        };
        println!("ready after {:?}", begun.elapsed());
        for person in found["people"].as_array().unwrap() {
            let seen = person["seen"].as_array().unwrap();
            println!(
                "{} {} times, {}",
                person["name"],
                seen.len(),
                person["scenes"]
            );
        }
        assert!(!found["people"].as_array().unwrap().is_empty());
        let known: i64 =
            sqlx::query_scalar("SELECT count(*) FROM face_examples WHERE example_type='automatic'")
                .fetch_one(&db)
                .await
                .unwrap();
        println!("{known} learned faces");
    }
    worker.stop().await;
    server.stop().await;
}
