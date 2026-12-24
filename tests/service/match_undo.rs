use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use axum::{Json, Router, routing};
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::support::{Api, Postgres, Service, eventually};

/// A metadata service whose one lookup waits for a choice. With `hold` set, a
/// read of that lookup waits until it is let go.
struct Stub {
    hold: AtomicBool,
    held: AtomicUsize,
    go: Semaphore,
    submitted: AtomicUsize,
}

async fn stub(receipt: Uuid, candidate: Uuid, state: Arc<Stub>) -> String {
    let answer = json!({"request_id":receipt,"state":"needs_selection","candidates":[{
        "id":null,"kind":"release_group","title":"Record","date":"2001","candidate":candidate
    }]});
    let read = answer.clone();
    let app = Router::new()
        .route(
            "/v1/lookups/{id}",
            routing::get(move || async move { Json(read) }),
        )
        // The worker asks in batches.
        .route(
            "/v1/exchange",
            routing::post(move |Json(asked): Json<Value>| async move {
                let count = |key: &str| asked[key].as_array().map_or(0, Vec::len);
                if count("receipts") > 0 && state.hold.load(Ordering::SeqCst) {
                    state.held.fetch_add(1, Ordering::SeqCst);
                    state.go.acquire().await.unwrap().forget();
                }
                state
                    .submitted
                    .fetch_add(count("lookups"), Ordering::SeqCst);
                let pending = json!({"status":202,"result":{
                    "request_id":Uuid::new_v4(),"state":"pending","candidates":[]
                }});
                Json(json!({
                    "receipts":vec![json!({"status":200,"result":answer}); count("receipts")],
                    "lookups":vec![pending; count("lookups")],
                }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

async fn item(db: &PgPool, library: Uuid, kind: &str, parent: Option<Uuid>, title: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO entities(id,library_id,entity_key,kind,parent_id,title,sort_title,display_title)
         VALUES($1,$2,$3,$4,$5,$3,$3,$3)",
    )
    .bind(id)
    .bind(library)
    .bind(title)
    .bind(kind)
    .bind(parent)
    .execute(db)
    .await
    .unwrap();
    id
}

async fn state(db: &PgPool, id: Uuid, state: &str, receipt: Option<Uuid>) {
    sqlx::query(
        "INSERT INTO entity_metadata(entity_id,match_state,lookup_request_key,provider_entity_key,language)
         VALUES($1,$2,$3,CASE WHEN $2='ready' THEN gen_random_uuid() END,'en-US')
         ON CONFLICT(entity_id) DO UPDATE SET match_state=excluded.match_state,
             provider_entity_key=excluded.provider_entity_key",
    )
    .bind(id)
    .bind(state)
    .bind(receipt)
    .execute(db)
    .await
    .unwrap();
}

/// State, choice and lookup of an item.
async fn row(db: &PgPool, id: Uuid) -> Option<(String, Option<String>, Option<Uuid>)> {
    sqlx::query_as(
        "SELECT match_state,review_choice_key,lookup_request_key
         FROM entity_metadata WHERE entity_id=$1",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn accepted_matches_are_taken_back() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let (receipt, candidate) = (Uuid::new_v4(), Uuid::new_v4());
    let stand_in = Arc::new(Stub {
        hold: AtomicBool::new(false),
        held: AtomicUsize::new(0),
        go: Semaphore::new(0),
        submitted: AtomicUsize::new(0),
    });
    let origin = stub(receipt, candidate, stand_in.clone()).await;
    let mut service = Service::new(url);
    service.setting("HEYA_METADATA_URL", &origin);
    service.setting("HEYA_METADATA_TOKEN", "fixture-undo");
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().canonicalize().unwrap();
    service.setting("HEYA_LIBRARY_ROOTS", folder.to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let second = service.create_account("second", true).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let other = Api::login(&service, &server, &second).await;
    let library = api
        .request(
            Method::POST,
            "/v1/admin/libraries",
            Some(&json!({"name":"music","kind":"music",
                "paths":[{"storage":"local","path":folder}]})),
            201,
        )
        .await["id"]
        .take();
    let library = Uuid::parse_str(library.as_str().unwrap()).unwrap();
    let base = format!("/v1/admin/libraries/{library}");
    api.request(Method::PATCH, &base, Some(&json!({"enrich":true})), 204)
        .await;

    let artist = item(&db, library, "artist", None, "Band").await;
    let album = item(&db, library, "album", Some(artist), "Record").await;
    let unknown = item(&db, library, "album", Some(artist), "Demo").await;
    let first = item(&db, library, "track", Some(album), "First").await;
    let second_song = item(&db, library, "track", Some(album), "Second").await;
    let third = item(&db, library, "track", Some(album), "Third").await;
    sqlx::query("INSERT INTO music_artists(id) VALUES($1)")
        .bind(artist)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO music_albums(id,primary_artist_id) SELECT unnest($1::uuid[]),$2")
        .bind(vec![album, unknown])
        .bind(artist)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO music_tracks(id) SELECT unnest($1::uuid[])")
        .bind(vec![first, second_song, third])
        .execute(&db)
        .await
        .unwrap();
    state(&db, artist, "no_match", None).await;
    state(&db, album, "needs_review", Some(receipt)).await;
    state(&db, unknown, "no_match", None).await;
    // A song of an album that no provider knows, and a guest with a choice.
    let lost = item(&db, library, "track", Some(unknown), "Lost").await;
    let guest = item(&db, library, "artist", None, "Guest").await;
    sqlx::query("INSERT INTO music_artists(id) VALUES($1)")
        .bind(guest)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO music_tracks(id) VALUES($1)")
        .bind(lost)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO music_credits(entity_id,artist_id,role) VALUES($1,$2,'artist')")
        .bind(lost)
        .bind(guest)
        .execute(&db)
        .await
        .unwrap();
    state(&db, lost, "no_match", None).await;
    state(&db, guest, "needs_review", Some(Uuid::new_v4())).await;
    state(&db, first, "no_match", None).await;
    state(&db, second_song, "ready", None).await;
    // An album that no provider knows settles nothing for its artist.
    let lone = item(&db, library, "artist", None, "Lone").await;
    let obscure = item(&db, library, "album", Some(lone), "Tape").await;
    sqlx::query("INSERT INTO music_artists(id) VALUES($1)")
        .bind(lone)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO music_albums(id,primary_artist_id) VALUES($1,$2)")
        .bind(obscure)
        .bind(lone)
        .execute(&db)
        .await
        .unwrap();
    state(&db, lone, "needs_review", Some(Uuid::new_v4())).await;
    state(&db, obscure, "no_match", None).await;

    // The counts: the artist and the songs settle themselves, one album was
    // not found, and only the other album is a choice.
    let page = api
        .request(Method::GET, &format!("{base}/review"), None, 200)
        .await;
    assert_eq!(page["counts"]["settles"]["artist"], 1, "{page}");
    assert_eq!(page["counts"]["settles"]["track"], 1, "{page}");
    assert_eq!(page["counts"]["not_found"]["album"], 2, "{page}");
    assert!(
        page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == json!(lone) && row["settles"].is_null()),
        "{page}"
    );
    assert_eq!(page["counts"]["not_found"]["track"], 1, "{page}");
    assert_eq!(page["counts"]["guests"]["artist"], 1, "{page}");
    let listed: Vec<&Value> = page["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| !row["settles"].is_null() || row["id"] == json!(unknown))
        .collect();
    assert!(listed.is_empty(), "{page}");
    let settles = api
        .request(
            Method::GET,
            &format!("{base}/review?group=settles"),
            None,
            200,
        )
        .await;
    assert!(
        settles["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == json!(artist) && row["settles"] == "open_work"),
        "{settles}"
    );

    let select = format!("{base}/review/select");
    let undo = format!("{base}/review/undo");
    let choose = async |batch: Uuid| {
        let answer = api
            .request(
                Method::POST,
                &select,
                Some(&json!({"batch":batch,"choices":[{"id":album,"choice":candidate}]})),
                200,
            )
            .await;
        assert_eq!(answer["results"][0]["result"], "selected", "{answer}");
        assert_eq!(answer["undo"], json!(batch));
    };
    let take_back = async |batch: Uuid| {
        api.request(Method::POST, &undo, Some(&json!({"undo":batch})), 200)
            .await
    };
    let waiting = Some(("needs_review".to_owned(), None, Some(receipt)));

    // While the lookup is queued.
    let batch = Uuid::now_v7();
    choose(batch).await;
    let refused = other
        .request(Method::POST, &undo, Some(&json!({"undo":batch})), 409)
        .await;
    assert_eq!(refused["code"], "undo_taken");
    let report = take_back(batch).await;
    assert_eq!(report["restored"], json!([album]), "{report}");
    assert_eq!(row(&db, album).await, waiting);
    // It is marked for good: it shows in the list, and no bulk approval takes
    // it, however long ago the undo was.
    sqlx::query("DELETE FROM metadata_undo WHERE batch_id=$1 AND entity_id<>root_id")
        .bind(batch)
        .execute(&db)
        .await
        .unwrap();
    let approved = api
        .request(
            Method::POST,
            &format!("{base}/review/approve"),
            Some(&json!({"ids":[album]})),
            200,
        )
        .await;
    assert_eq!(approved["accepted"], json!([]), "{approved}");
    assert_eq!(approved["skipped"], json!([]), "{approved}");
    assert_eq!(row(&db, album).await, waiting);
    let listed = api
        .request(Method::GET, &format!("{base}/review?kind=album"), None, 200)
        .await;
    assert!(
        listed["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == json!(album) && row["status"] == "pending"),
        "{listed}"
    );
    let again = api
        .request(
            Method::POST,
            &undo,
            Some(&json!({"undo":batch,"items":[album]})),
            200,
        )
        .await;
    assert_eq!(again["kept"][0]["reason"], "already_undone", "{again}");

    // After the album was published with its songs and artist.
    let batch = Uuid::now_v7();
    choose(batch).await;
    for id in [album, first, third, artist] {
        state(&db, id, "ready", None).await;
    }
    let report = take_back(batch).await;
    assert_eq!(report["restored"], json!([album]), "{report}");
    assert_eq!(row(&db, album).await, waiting);
    assert_eq!(row(&db, first).await.unwrap().0, "no_match");
    assert_eq!(row(&db, second_song).await.unwrap().0, "ready");
    assert_eq!(row(&db, third).await, None);
    assert_eq!(row(&db, artist).await.unwrap().0, "no_match");
    let titles: Vec<String> =
        sqlx::query_scalar("SELECT display_title FROM entities WHERE id=ANY($1) ORDER BY id")
            .bind(vec![artist, album, first, third])
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(titles, ["Band", "Record", "First", "Third"]);

    // A later choice or edit wins, and the songs stay with their album.
    let batch = Uuid::now_v7();
    choose(batch).await;
    state(&db, first, "ready", None).await;
    sqlx::query("UPDATE entity_metadata SET review_choice_key='select:later' WHERE entity_id=$1")
        .bind(album)
        .execute(&db)
        .await
        .unwrap();
    let report = take_back(batch).await;
    assert_eq!(report["kept"][0]["reason"], "changed_since", "{report}");
    assert_eq!(row(&db, first).await.unwrap().0, "ready");
    state(&db, first, "no_match", None).await;
    state(&db, album, "needs_review", None).await;
    sqlx::query("UPDATE entity_metadata SET review_choice_key=NULL WHERE entity_id=$1")
        .bind(album)
        .execute(&db)
        .await
        .unwrap();
    let batch = Uuid::now_v7();
    choose(batch).await;
    sqlx::query(
        "INSERT INTO audit_log(action,object_type,object_key)
         VALUES('metadata.title_edited','metadata',$1::text)",
    )
    .bind(album)
    .execute(&db)
    .await
    .unwrap();
    let report = take_back(batch).await;
    assert_eq!(report["kept"][0]["reason"], "edited_since", "{report}");

    // A lookup that is under way does not write over the undo.
    sqlx::query(
        "UPDATE entity_metadata SET match_state='needs_review',review_choice_key=NULL
         WHERE entity_id=$1",
    )
    .bind(album)
    .execute(&db)
    .await
    .unwrap();
    let one = api
        .request(
            Method::POST,
            &format!("/v1/admin/metadata/{album}/select"),
            Some(&json!({"choice":candidate})),
            202,
        )
        .await;
    let batch = Uuid::parse_str(one["undo"].as_str().unwrap()).unwrap();
    // Only the lookup of this album is the worker's to do.
    sqlx::query("DELETE FROM river_job")
        .execute(&db)
        .await
        .unwrap();
    stand_in.hold.store(true, Ordering::SeqCst);
    let worker = service.start("worker").await;
    eventually("the lookup is under way", async || {
        (stand_in.held.load(Ordering::SeqCst) > 0).then_some(())
    })
    .await;
    let report = take_back(batch).await;
    assert_eq!(report["restored"], json!([album]), "{report}");
    stand_in.hold.store(false, Ordering::SeqCst);
    stand_in.go.add_permits(8);
    eventually("the lookup is sent", async || {
        (stand_in.submitted.load(Ordering::SeqCst) > 0).then_some(())
    })
    .await;
    // Stopping waits for the job to finish.
    worker.stop().await;
    assert_eq!(row(&db, album).await, waiting);
}
