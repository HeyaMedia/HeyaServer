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
    sqlx::query("INSERT INTO entity_specs(kind,id) VALUES('artist',$1)")
        .bind(artist)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO entity_specs(kind,id,primary_artist_id) SELECT 'album',unnest($1::uuid[]),$2",
    )
    .bind(vec![album, unknown])
    .bind(artist)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO entity_specs(kind,disc_number,id) SELECT 'track',1,unnest($1::uuid[])",
    )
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
    sqlx::query("INSERT INTO entity_specs(kind,id) VALUES('artist',$1)")
        .bind(guest)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO entity_specs(kind,disc_number,id) VALUES('track',1,$1)")
        .bind(lost)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO item_credits(credit_type,entity_id,artist_id,role) VALUES('artist',$1,$2,'artist')")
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
    sqlx::query("INSERT INTO entity_specs(kind,id) VALUES('artist',$1)")
        .bind(lone)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO entity_specs(kind,id,primary_artist_id) VALUES('album',$1,$2)")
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

    // A rule that chooses from an album's list leaves no key: the record says
    // whether its choice still stands. A later edit by hand keeps the song.
    let song = item(&db, library, "track", Some(album), "Placed").await;
    for edited in [false, true] {
        let batch = Uuid::now_v7();
        sqlx::query("DELETE FROM entity_metadata WHERE entity_id=$1")
            .bind(song)
            .execute(&db)
            .await
            .unwrap();
        state(&db, song, "ready", None).await;
        sqlx::query(
            "INSERT INTO metadata_undo(batch_id,root_id,entity_id,choice_key,had_row,no_year)
             SELECT $1,$2,$2,'rule:'||provider_entity_key,false,false
             FROM entity_metadata WHERE entity_id=$2",
        )
        .bind(batch)
        .bind(song)
        .execute(&db)
        .await
        .unwrap();
        if edited {
            sqlx::query(
                "INSERT INTO audit_log(action,object_type,object_key)
                 VALUES('metadata.title_edited','metadata',$1::text)",
            )
            .bind(song)
            .execute(&db)
            .await
            .unwrap();
        }
        let report = take_back(batch).await;
        if edited {
            assert_eq!(report["kept"][0]["reason"], "edited_since", "{report}");
            assert_eq!(row(&db, song).await.unwrap().0, "ready");
        } else {
            assert_eq!(report["restored"], json!([song]), "{report}");
        }
    }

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

/// A metadata service that waits for a choice between releases, and then has
/// the chosen release with three songs.
async fn publishing_stub(receipt: Uuid, album: Uuid, songs: [Uuid; 3]) -> String {
    let ids = json!({});
    let edition = move |id: Uuid, title: &str, kind: &str, data: Value| {
        json!({"revision":1,"record":{
            "id":id,"title":title,"language":"en-US","detail":{"kind":kind,"data":data},
            "ids":ids.clone(),"aliases":[],"genres":["pop"],"ratings":[],"artwork":[],
            "counts":{},"evidence":{},"policy":1,"date":"2001-02-03"
        }})
    };
    let mut records = vec![(
        album,
        edition(album, "Record (Deluxe)", "release", json!({"media":[]})),
    )];
    let mut links = Vec::new();
    for (n, id) in songs.into_iter().enumerate() {
        let title = format!("Song {}", n + 1);
        records.push((id, edition(id, &title, "recording", json!({"isrcs":[]}))));
        links.push(json!({"entity_id":id,"title":title,"relation":"track",
            "target":{"kind":"recording","scheme":"fixture","value":id},
            "medium":1,"position":n + 1,
            "credits":[{"name":"Band","join_phrase":"","id":null}]}));
    }
    let records = Arc::new(records);
    let asked = json!({"request_id":receipt,"state":"needs_selection","candidates":[{
        "id":album,"kind":"release","title":"Record (Deluxe)","date":"2001"
    }]});
    let waiting = asked.clone();
    let app = Router::new()
        .route(
            "/v1/lookups/{id}",
            routing::get(move || async move { Json(waiting) }),
        )
        .route(
            "/v1/exchange",
            routing::post(move |Json(sent): Json<Value>| async move {
                let count = |key: &str| sent[key].as_array().map_or(0, Vec::len);
                // Only the album is known. A song or an artist that is asked
                // for by itself is not found.
                let found = |lookup: &Value| {
                    let release = lookup["evidence"]["kind"]
                        .as_str()
                        .is_some_and(|kind| kind.starts_with("release"));
                    let state = if release { "ready" } else { "no_match" };
                    json!({"status":200,"result":{
                        "request_id":Uuid::new_v4(),"state":state,
                        "entity_id":release.then_some(album),"candidates":[]
                    }})
                };
                let lookups = sent["lookups"].as_array().cloned().unwrap_or_default();
                let ready: Vec<Value> = lookups.iter().map(found).collect();
                Json(json!({
                    "receipts":vec![json!({"status":200,"result":asked}); count("receipts")],
                    "lookups":ready,
                    // Too large for a document: each is read by itself.
                    "records":vec![json!({"status":413}); count("records")],
                }))
            }),
        )
        .route(
            "/v1/catalog/{id}",
            routing::get(
                move |axum::extract::Path(id): axum::extract::Path<Uuid>| async move {
                    let found = records.iter().find(|r| r.0 == id).map(|r| r.1.clone());
                    match found {
                        Some(record) => Ok((
                            [("etag", "\"fixture\""), ("x-heya-freshness", "fresh")],
                            Json(record),
                        )),
                        None => Err(axum::http::StatusCode::NOT_FOUND),
                    }
                },
            ),
        )
        .route(
            "/v1/catalog/{id}/links",
            routing::get(
                move |axum::extract::RawQuery(query): axum::extract::RawQuery| async move {
                    let tracks = query.is_some_and(|q| q.contains("relation=track"));
                    let rows = if tracks { links } else { Vec::new() };
                    Json(json!({"revision":1,"links":rows,"next":null}))
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

/// What a choice and its publication are about: the items with their match
/// rows. A retry key and the mark of the undo are new, and so are the sort and
/// search forms that publication builds.
async fn chosen(db: &PgPool, ids: &[Uuid]) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('match',
             to_jsonb(m)-'{lookup_retry_key,dismissed_fingerprint}'::text[],
             'title',e.title,'shown',e.display_title,'year',e.year,'date',e.release_date,
             'parent',e.parent_id)
         FROM entities e JOIN entity_metadata m ON m.entity_id=e.id
         WHERE e.id=ANY($1) ORDER BY e.id",
    )
    .bind(ids)
    .fetch_all(db)
    .await
    .unwrap()
}

/// Wait for a publication, which takes longer than most things do.
async fn published(db: &PgPool, ids: &[Uuid]) {
    for _ in 0..240 {
        let ready: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM entity_metadata WHERE entity_id=ANY($1) AND match_state='ready'",
        )
        .bind(ids)
        .fetch_one(db)
        .await
        .unwrap();
        if ready == ids.len() as i64 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT e.kind||' '||e.title||' '||m.match_state||' '||coalesce(m.last_error,'-')||' '||coalesce(m.review_choice_key,'-')
         FROM entity_metadata m JOIN entities e ON e.id=m.entity_id ORDER BY 1",
    )
    .fetch_all(db)
    .await
    .unwrap();
    panic!("{} of them not published: {rows:?}", ids.len());
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_accepted_album_comes_back_whole() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let receipt = Uuid::new_v4();
    let release = Uuid::new_v4();
    let records = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    let origin = publishing_stub(receipt, release, records).await;
    let mut service = Service::new(url);
    service.setting("HEYA_METADATA_URL", &origin);
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().canonicalize().unwrap();
    service.setting("HEYA_LIBRARY_ROOTS", folder.to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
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
    sqlx::query("INSERT INTO entity_specs(kind,id) VALUES('artist',$1)")
        .bind(artist)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO entity_specs(kind,id,primary_artist_id) VALUES('album',$1,$2)")
        .bind(album)
        .bind(artist)
        .execute(&db)
        .await
        .unwrap();
    let mut songs = Vec::new();
    for n in 1..=3 {
        let song = item(&db, library, "track", Some(album), &format!("Song {n}")).await;
        sqlx::query(
            "INSERT INTO entity_specs(kind,id,disc_number,track_number) VALUES('track',$1,1,$2)",
        )
        .bind(song)
        .bind(n)
        .execute(&db)
        .await
        .unwrap();
        state(&db, song, "no_match", None).await;
        songs.push(song);
    }
    state(&db, artist, "no_match", None).await;
    state(&db, album, "needs_review", Some(receipt)).await;
    sqlx::query("DELETE FROM river_job")
        .execute(&db)
        .await
        .unwrap();

    let ids = [&songs[..], &[album]].concat();
    // The folder names a later edition than the first release of 2001. One
    // song has no year.
    sqlx::query("UPDATE entities SET year=2005 WHERE id=ANY($1) AND id<>$2")
        .bind(&ids)
        .bind(songs[0])
        .execute(&db)
        .await
        .unwrap();
    let before = chosen(&db, &ids).await;
    let batch = Uuid::now_v7();
    let answer = api
        .request(
            Method::POST,
            &format!("{base}/review/select"),
            Some(&json!({"batch":batch,"choices":[{"id":album,"choice":release}]})),
            200,
        )
        .await;
    assert_eq!(answer["results"][0]["result"], "selected", "{answer}");
    let worker = service.start("worker").await;
    published(&db, &ids).await;
    worker.stop().await;
    let accepted: Option<i32> = sqlx::query_scalar("SELECT year FROM entities WHERE id=$1")
        .bind(album)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(accepted, Some(2001));
    let report = api
        .request(
            Method::POST,
            &format!("{base}/review/undo"),
            Some(&json!({"undo":batch})),
            200,
        )
        .await;
    assert_eq!(report["restored"], json!([album]), "{report}");
    assert_eq!(chosen(&db, &ids).await, before);

    // A year that a person typed after accepting stays, and so does the match.
    let batch = Uuid::now_v7();
    api.request(
        Method::POST,
        &format!("{base}/review/select"),
        Some(&json!({"batch":batch,"choices":[{"id":album,"choice":release}]})),
        200,
    )
    .await;
    let worker = service.start("worker").await;
    published(&db, &[album]).await;
    worker.stop().await;
    let edit = format!("/v1/admin/metadata/{album}/review");
    let version = api.request(Method::GET, &edit, None, 200).await["version"].take();
    api.request(
        Method::POST,
        &edit,
        Some(&json!({"library_id":library,"version":version,"action":"edit_year","value":"1999"})),
        204,
    )
    .await;
    let report = api
        .request(
            Method::POST,
            &format!("{base}/review/undo"),
            Some(&json!({"undo":batch})),
            200,
        )
        .await;
    assert_eq!(report["kept"][0]["reason"], "edited_since", "{report}");
    let year: i32 = sqlx::query_scalar("SELECT year FROM entities WHERE id=$1")
        .bind(album)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(year, 1999);
}

/// Three films on disk. The scanner notes the first two, because their NFO has
/// another title. Only the ID says which of them is a question.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_nfo_with_the_id_of_the_record_asks_nothing() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    service.setting("HEYA_LIBRARY_ROOTS", root.to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    for (name, imdb) in [
        ("Same (2001)", Some("tt0000001")),
        ("Differs (2002)", Some("tt0000009")),
        ("Loose (2003)", None),
    ] {
        let folder = root.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::File::create(folder.join(format!("{name}.mkv"))).unwrap();
        if let Some(imdb) = imdb {
            let year = &name[name.len() - 5..name.len() - 1];
            let nfo = format!(
                "<movie><title>Another Name</title><year>{year}</year>\
                 <uniqueid type='imdb'>{imdb}</uniqueid></movie>"
            );
            std::fs::write(folder.join("movie.nfo"), nfo).unwrap();
        }
    }
    let path = root.to_str().unwrap();
    service
        .cli(&["library", "add", "films", "movies", path])
        .await;
    service.cli(&["library", "scan", "films"]).await;
    // The files are empty, so the note is set here whatever the probe said.
    sqlx::query(
        "UPDATE library_files SET last_error=CASE WHEN path LIKE 'Loose%' THEN NULL ELSE 'sidecar_conflict' END,
             inspection_pending=false,rescan_needed=false,verification_needed=false
         WHERE class='primary'",
    )
    .execute(&db)
    .await
    .unwrap();
    let films: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT id,library_id,left(title,4) FROM entities WHERE kind='movie' ORDER BY year",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(films.len(), 3, "{films:?}");
    let library = films[0].1;
    for (film, imdb) in [(films[0].0, "tt0000001"), (films[1].0, "tt0000002")] {
        state(&db, film, "ready", None).await;
        sqlx::query(
            "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value) VALUES('detail',$1,'imdb',10000,$2)",
        )
        .bind(film)
        .bind(imdb)
        .execute(&db)
        .await
        .unwrap();
    }

    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let review = async |scope: &str| {
        let path = format!("/v1/admin/libraries/{library}/review?scope={scope}");
        api.request(Method::GET, &path, None, 200).await
    };
    let decide = async |film: Uuid, row: &Value, action: &str, status: u16| {
        let input = json!({"library_id":library,"version":row["version"],"action":action});
        let path = format!("/v1/admin/metadata/{film}/review");
        api.request(Method::POST, &path, Some(&input), status).await
    };
    let of = |page: &Value, film: Uuid| {
        let rows = page["rows"].as_array().unwrap();
        rows.iter().find(|row| row["id"] == json!(film)).cloned()
    };

    let page = review("attention").await;
    // A full page can come before its counts. One that is not full has them.
    let first = review("attention&limit=1&later=true").await;
    assert_eq!(first["counts_pending"], true, "{first}");
    assert_eq!(first["counts"], Value::Null);
    assert_eq!(first["rows"][0]["id"], page["rows"][0]["id"]);
    let second = review("attention&limit=1&offset=1&later=true").await;
    assert_eq!(second["rows"][0]["id"], page["rows"][1]["id"]);
    let whole = review("attention&later=true").await;
    assert_eq!(whole["counts_pending"], Value::Null);
    assert_eq!(whole["counts"], page["counts"]);
    let counted = review("attention&part=counts").await;
    assert_eq!(counted["counts"], page["counts"]);
    assert_eq!(counted["rows"], json!([]));
    // The second film, and the third one, which waits for its lookup.
    assert_eq!(page["counts"]["pending"], 2, "{page}");
    assert_eq!(page["counts"]["matched"], 1, "{page}");
    assert!(of(&page, films[0].0).is_none(), "{page}");
    let row = of(&page, films[1].0).unwrap();
    assert_eq!(row["reason"], "sidecar_conflict");
    assert_eq!(row["conflict"]["about"], "movie");
    let sides = row["conflict"]["sides"].as_array().unwrap();
    let from: Vec<_> = sides.iter().map(|side| &side["from"]).collect();
    assert_eq!(from, ["file", "nfo", "heya"], "{row}");
    assert_eq!(sides[0]["year"], 2002);
    assert_eq!(sides[1]["title"], "Another Name");
    let id = |value: &str| json!([{"scheme":"imdb","value":value}]);
    assert_eq!(sides[1]["ids"], id("tt0000009"));
    assert_eq!(sides[2]["ids"], id("tt0000002"));

    // Nothing to keep without a record.
    let loose = of(&page, films[2].0).unwrap();
    decide(films[2].0, &loose, "keep", 409).await;

    decide(films[1].0, &row, "keep", 204).await;
    let page = review("all").await;
    let row = of(&page, films[1].0).unwrap();
    assert_eq!(row["status"], "matched", "{row}");
    assert_eq!(row["kept"], true);
    assert_eq!(row["latest"], "metadata.kept");
    assert_eq!(page["counts"]["rejected"], 0, "{page}");
    assert_eq!(of(&page, films[0].0).unwrap()["kept"], false);

    decide(films[1].0, &row, "reopen", 204).await;
    let row = of(&review("attention").await, films[1].0).unwrap();
    assert_eq!(
        (&row["status"], &row["kept"]),
        (&json!("pending"), &json!(false))
    );
}

/// A song that nobody could match is heard, and nothing remembers it.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_sample_is_heard_without_a_title() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    service.setting("HEYA_LIBRARY_ROOTS", root.to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let made = tokio::process::Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i", "sine=440", "-t", "90"])
        .arg(root.join("unknown.flac"))
        .status()
        .await
        .unwrap();
    assert!(made.success());
    let path = root.to_str().unwrap();
    service
        .cli(&["library", "add", "songs", "music", path])
        .await;
    service.cli(&["library", "scan", "songs"]).await;
    sqlx::query("DELETE FROM entities")
        .execute(&db)
        .await
        .unwrap();
    let file: Uuid = sqlx::query_scalar(
        "UPDATE library_files SET duration_ms=90000 WHERE class='primary' RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();

    let viewer = service.account("viewer", "songs").await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let other = Api::login(&service, &server, &viewer).await;
    let path = format!("/v1/admin/files/{file}/sample");
    other.request(Method::POST, &path, None, 403).await;
    let sample = api.request(Method::POST, &path, None, 200).await;
    assert_eq!(sample["start_ms"], 30_000, "{sample}");
    let url = sample["url"].as_str().unwrap();

    let open = Api::public(&service, &server);
    let bytes = open.media(url).await;
    // The sync word of AAC in ADTS.
    assert_eq!((bytes[0], bytes[1] & 0xf0), (0xff, 0xf0));
    assert!(bytes.len() > 100_000, "{} bytes", bytes.len());
    assert_eq!(open.range(url, "bytes=0-9").await, bytes[..10]);
    let wrong = format!("/v1/files/{file}/sample?ticket=none");
    assert_eq!(open.answer(Method::GET, &wrong).await.0, 404);
    let plays: i64 = sqlx::query_scalar("SELECT count(*) FROM playbacks")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(plays, 0);

    sqlx::query("UPDATE account_sessions SET revoked_at=now()")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(open.answer(Method::GET, url).await.0, 401);
}

/// A metadata service with two albums "Record" by "Band". Only the second has
/// the songs that the files are, but it is of another year.
async fn two_records(receipt: Uuid, artist: Uuid, records: [Uuid; 2]) -> String {
    let record = |id: Uuid, title: &str, kind: &str, data: Value, date: &str| {
        json!({"revision":1,"record":{
            "id":id,"title":title,"language":"en-US","detail":{"kind":kind,"data":data},
            "ids":{},"aliases":[],"genres":[],"ratings":[],"artwork":[],
            "counts":{},"evidence":{},"policy":1,"date":date
        }})
    };
    let group = json!({"secondary_types":[]});
    let known = Arc::new([
        (
            records[0],
            record(records[0], "Record", "release_group", group.clone(), "2001"),
        ),
        (
            records[1],
            record(records[1], "Record", "release_group", group, "2010"),
        ),
        (artist, record(artist, "Band", "artist", json!({}), "1990")),
    ]);
    let hit =
        |id: Uuid, date: &str| json!({"id":id,"kind":"release_group","title":"Record","date":date});
    let waiting = json!({"request_id":receipt,"state":"needs_selection",
        "candidates":[hit(records[0], "2001"), hit(records[1], "2010")]});
    let asked = waiting.clone();
    let song = |n: i64, title: &str| json!({"title":title,"disc":1,"position":n,"duration_ms":n * 100_000});
    let editions = move |id: Uuid| {
        let titles = if id == records[1] {
            ["One", "Two"]
        } else {
            ["Other", "Else"]
        };
        json!({"more":false,"editions":[{"id":Uuid::new_v4(),"group":id,"title":"Record",
            "songs":[song(1, titles[0]), song(2, titles[1])]}]})
    };
    use axum::extract::Path;
    let app = Router::new()
        .route(
            "/v1/exchange",
            routing::post(move |Json(sent): Json<Value>| async move {
                let count = |key: &str| sent[key].as_array().map_or(0, Vec::len);
                // What is chosen is looked up later than this test looks.
                let chosen = records[1].to_string();
                let matcher = sent["records"]
                    .as_array()
                    .is_some_and(|asked| asked.iter().any(|record| record["language"].is_string()));
                if matcher || sent["lookups"].to_string().contains(&chosen) {
                    std::future::pending::<()>().await;
                }
                let lookups = sent["lookups"].as_array().cloned().unwrap_or_default();
                let answers = lookups.iter().map(|lookup| {
                    let album = lookup["evidence"]["kind"]
                        .as_str()
                        .is_some_and(|kind| kind.starts_with("release"));
                    let nothing =
                        json!({"request_id":Uuid::new_v4(),"state":"no_match","candidates":[]});
                    json!({"status":200,"result":if album { asked.clone() } else { nothing }})
                });
                Json(json!({
                    "receipts":vec![json!({"status":200,"result":asked}); count("receipts")],
                    "lookups":answers.collect::<Vec<_>>(),
                    // Too large: the client reads these one by one.
                    "records":vec![json!({"status":413}); count("records")],
                }))
            }),
        )
        .route(
            "/v1/lookups/{id}",
            routing::get(move || async move { Json(waiting) }),
        )
        .route(
            "/v1/catalog/{id}",
            routing::get(move |Path(id): Path<Uuid>| async move {
                match known.iter().find(|known| known.0 == id) {
                    Some((_, record)) => Ok((
                        [("etag", "\"fixture\""), ("x-heya-freshness", "fresh")],
                        Json(record.clone()),
                    )),
                    None => Err(axum::http::StatusCode::NOT_FOUND),
                }
            }),
        )
        .route(
            "/v1/catalog/{id}/links",
            routing::get(move || async move {
                Json(
                    json!({"revision":1,"next":null,"links":[{"entity_id":artist,"title":"Band",
                    "relation":"artist_credit","credits":[]}]}),
                )
            }),
        )
        .route(
            "/v1/catalog/{id}/editions",
            routing::get(move |Path(id): Path<Uuid>| async move { Json(editions(id)) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_run_fixes_what_the_songs_prove_and_is_taken_back_whole() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let receipt = Uuid::new_v4();
    let records = [Uuid::new_v4(), Uuid::new_v4()];
    let origin = two_records(receipt, Uuid::new_v4(), records).await;
    let mut service = Service::new(url);
    service.setting("HEYA_METADATA_URL", &origin);
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().canonicalize().unwrap();
    service.setting("HEYA_LIBRARY_ROOTS", folder.to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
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
    sqlx::query("INSERT INTO entity_specs(kind,id) VALUES('artist',$1)")
        .bind(artist)
        .execute(&db)
        .await
        .unwrap();
    // The title of an item is its key here, and the last two stand for others.
    let mut albums = Vec::new();
    for title in ["Record", "Refused", "Matched", "Renamed"] {
        let album = item(&db, library, "album", Some(artist), title).await;
        sqlx::query("INSERT INTO entity_specs(kind,id,primary_artist_id) VALUES('album',$1,$2)")
            .bind(album)
            .bind(artist)
            .execute(&db)
            .await
            .unwrap();
        albums.push(album);
    }
    let [record, refused, matched, renamed] = albums[..] else {
        unreachable!()
    };
    for (n, title) in [(1, "One"), (2, "Two")] {
        let song = item(&db, library, "track", Some(record), title).await;
        sqlx::query("UPDATE entities SET duration_ms=$2 WHERE id=$1")
            .bind(song)
            .bind(i64::from(n) * 100_000)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO entity_specs(kind,id,disc_number,track_number) VALUES('track',$1,1,$2)",
        )
        .bind(song)
        .bind(n)
        .execute(&db)
        .await
        .unwrap();
    }
    // The matcher searches unmatched music once more by itself. Not now.
    sqlx::query(
        "INSERT INTO steps(family,step,entity_id,input_state,due_at,waited)
         SELECT 'check','second_try:1',id,'',now()+interval '1 day',1 FROM entities",
    )
    .execute(&db)
    .await
    .unwrap();
    // The worker brings every album to the choice between the two records.
    let _worker = service.start("worker").await;
    for album in &albums {
        sqlx::query("INSERT INTO entity_metadata(entity_id,match_state,next_retry_at) VALUES($1,'queued',now())
                     ON CONFLICT DO NOTHING")
            .bind(album)
            .execute(&db)
            .await
            .unwrap();
    }
    eventually("albums wait for a choice", async || {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM entity_metadata
             WHERE entity_id=ANY($1) AND match_state='needs_review' AND lookup_request_key=$2",
        )
        .bind(&albums)
        .bind(receipt)
        .fetch_one(&db)
        .await
        .unwrap();
        (waiting == 4).then_some(())
    })
    .await;
    sqlx::query("UPDATE entity_metadata SET dismissed_fingerprint='no' WHERE entity_id=$1")
        .bind(refused)
        .execute(&db)
        .await
        .unwrap();
    for (album, title) in [(matched, "Matched"), (renamed, "Something Else")] {
        sqlx::query(
            "UPDATE entity_metadata SET match_state='ready',provider_entity_key=gen_random_uuid(),
                 lookup_request_key=NULL,refreshed_at=now() WHERE entity_id=$1",
        )
        .bind(album)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO album_editions(album_id,record_title,songs,fitting,state,files_version)
             VALUES($1,$2,3,1,'none_fits','x')",
        )
        .bind(album)
        .bind(title)
        .execute(&db)
        .await
        .unwrap();
    }
    let edition = async |album: Uuid| -> String {
        sqlx::query_scalar("SELECT state FROM album_editions WHERE album_id=$1")
            .bind(album)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let path = format!("{base}/review/fix");
    let until = async |state: &str| -> Value {
        for _ in 0..240 {
            let mut answer = api.request(Method::GET, &path, None, 200).await;
            if answer["fix"]["state"] == state {
                return answer["fix"].take();
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        panic!(
            "{state}: {}",
            api.request(Method::GET, &path, None, 200).await
        );
    };

    let before = row(&db, record).await;
    api.request(Method::POST, &path, Some(&json!({"dry_run":false})), 400)
        .await;
    api.request(Method::POST, &path, Some(&json!({"dry_run":true})), 202)
        .await;
    let found = until("found").await;
    // What a person refused is no part of it.
    assert_eq!(
        (&found["total"], &found["fixable"]),
        (&json!(3), &json!(2)),
        "{found}"
    );
    let codes = |part: &str| -> Vec<Value> {
        let parts = found[part].as_array().unwrap();
        parts.iter().map(|part| part["code"].clone()).collect()
    };
    assert_eq!(codes("rules"), ["songs", "edition"], "{found}");
    assert_eq!(codes("left"), ["title_differs"], "{found}");
    let example = &found["rules"][0]["examples"][0];
    assert_eq!(example["id"], json!(record));
    assert_eq!(example["record_year"], 2010, "{found}");
    assert_eq!(row(&db, record).await, before);
    assert_eq!(edition(matched).await, "none_fits");

    let run = &found["run"];
    let go = json!({"dry_run":false,"run":run});
    api.request(Method::POST, &path, Some(&go), 202).await;
    let done = until("done").await;
    assert_eq!(done["fixed"], 2, "{done}");
    api.request(Method::POST, &path, Some(&go), 409).await;
    let choice = row(&db, record).await.unwrap().1;
    assert_eq!(choice, Some(format!("select:{}", records[1])));
    assert_eq!(edition(matched).await, "kept");
    assert_eq!(edition(renamed).await, "none_fits");

    let undo = format!("{base}/review/undo");
    let report = api
        .request(Method::POST, &undo, Some(&json!({"undo":run})), 200)
        .await;
    assert_eq!(report["restored"].as_array().unwrap().len(), 2, "{report}");
    assert_eq!(row(&db, record).await, before);
    assert_eq!(edition(matched).await, "none_fits");

    // What was taken back is not proposed again.
    api.request(Method::POST, &path, Some(&json!({"dry_run":true})), 202)
        .await;
    assert_eq!(until("found").await["fixable"], 0);

    // A model may look at a title that the rules left. It only suggests.
    sqlx::query(
        "UPDATE entity_metadata SET match_state='needs_review',provider_entity_key=NULL,
             lookup_request_key=$2 WHERE entity_id=$1",
    )
    .bind(renamed)
    .bind(receipt)
    .execute(&db)
    .await
    .unwrap();
    api.request(Method::POST, &path, Some(&json!({"dry_run":true})), 202)
        .await;
    let left = until("found").await;
    assert_eq!(
        (&left["to_ask"], &left["asked"]),
        (&json!(1), &json!(0)),
        "{left}"
    );
    let run = &left["run"];
    let ask = json!({"run":run,"action":"ask"});
    let refused = api.request(Method::PATCH, &path, Some(&ask), 409).await;
    assert_eq!(refused["code"], "off", "{refused}");
    let (told, address, _provider) = crate::ai::stand_in().await;
    let on = json!({"on":true,"address":address,"cents_per_month":100});
    api.request(Method::PUT, "/v1/admin/ai", Some(&on), 200)
        .await;
    let key = json!({"key": crate::ai::KEY});
    api.request(Method::PUT, "/v1/admin/ai/key", Some(&key), 200)
        .await;
    let answered = async || {
        eventually("the model has answered", async || {
            let now = api.request(Method::GET, &path, None, 200).await;
            (now["fix"]["asking"] == false).then(|| now["fix"].clone())
        })
        .await
    };
    // An answer that is none: the title can be asked about again.
    let started = api.request(Method::PATCH, &path, Some(&ask), 200).await;
    assert_eq!(started["fix"]["asking"], true, "{started}");
    let failed = answered().await;
    assert_eq!(
        (&failed["ai_trouble"], &failed["asked"], &failed["to_ask"]),
        (&json!("failed"), &json!(0), &json!(1)),
        "{failed}"
    );
    // The administrator turns AI off while the run asks: nothing more is sent.
    let sent = told.lock().unwrap().asked.len();
    sqlx::raw_sql(
        "UPDATE accounts SET ai_off=true; UPDATE review_fixes SET asking=(state='found')",
    )
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(answered().await["ai_trouble"], "off_for_account");
    assert_eq!(told.lock().unwrap().asked.len(), sent);
    sqlx::raw_sql("UPDATE accounts SET ai_off=false")
        .execute(&db)
        .await
        .unwrap();
    told.lock().unwrap().says = Some(
        json!({"titles":[
            {"n":1,"candidate":1,"sure":"sure","why":"The same artist and songs."},
            {"n":7,"candidate":1,"sure":"sure","why":"No such title."}]})
        .to_string(),
    );
    api.request(Method::PATCH, &path, Some(&ask), 200).await;
    let suggested = answered().await;
    assert_eq!(suggested["asked"], 1, "{suggested}");
    assert_eq!(suggested["ai_trouble"], Value::Null, "{suggested}");
    let part = &suggested["rules"][0];
    assert_eq!(part["code"], "model", "{suggested}");
    assert_eq!(part["examples"][0]["why"], "The same artist and songs.");
    // Folders stay at home.
    let sent = told.lock().unwrap().asked[0].1.to_string();
    assert!(sent.contains("Renamed") && !sent.contains(folder.to_str().unwrap()));
    // Approving the rest does not take what a model said.
    let waiting = row(&db, renamed).await;
    let go = json!({"dry_run":false,"run":run});
    api.request(Method::POST, &path, Some(&go), 202).await;
    assert_eq!(until("found").await["fixed"], 0);
    assert_eq!(row(&db, renamed).await, waiting);
    let go = json!({"dry_run":false,"run":run,"items":[renamed]});
    api.request(Method::POST, &path, Some(&go), 202).await;
    assert_eq!(until("done").await["fixed"], 1);
    assert!(row(&db, renamed).await.unwrap().1.is_some());
    api.request(Method::POST, &undo, Some(&json!({"undo":run})), 200)
        .await;
    assert_eq!(row(&db, renamed).await, waiting);
    api.request(Method::PATCH, &path, Some(&ask), 409).await;
    sqlx::query(
        "UPDATE entity_metadata SET match_state='ready',provider_entity_key=gen_random_uuid(),
             lookup_request_key=NULL,
             review_choice_key=NULL,dismissed_fingerprint=NULL WHERE entity_id=$1",
    )
    .bind(renamed)
    .execute(&db)
    .await
    .unwrap();

    // The title of its record and no more songs: that is no question.
    let asked = async || -> Vec<Value> {
        let page = format!("{base}/review?kind=album");
        let page = api.request(Method::GET, &page, None, 200).await;
        let rows = page["rows"].as_array().unwrap();
        rows.iter().map(|row| row["id"].clone()).collect()
    };
    sqlx::query("UPDATE album_editions SET record_songs=2")
        .execute(&db)
        .await
        .unwrap();
    let page = api
        .request(Method::GET, &format!("{base}/review?kind=album"), None, 200)
        .await;
    let rows = page["rows"].as_array().unwrap();
    let row = rows.iter().find(|row| row["id"] == json!(matched)).unwrap();
    assert_eq!(
        row["reason_text"],
        "3 songs here, 2 on the record: probably several singles in one album."
    );
    assert_eq!(
        row["reason_say"],
        json!([{"code":"album_of_singles","values":{"ours":3,"theirs":2}}])
    );
    sqlx::query("UPDATE album_editions SET record_songs=3")
        .execute(&db)
        .await
        .unwrap();
    let left = asked().await;
    assert!(!left.contains(&json!(matched)));
    assert!(left.contains(&json!(renamed)));
    // Guests in the title are no other title. One in another script cannot be
    // compared, and the only song of this album has its match.
    let song = item(&db, library, "track", Some(renamed), "Three").await;
    sqlx::query(
        "INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key,refreshed_at)
         VALUES($1,'ready',gen_random_uuid(),now())
         ON CONFLICT (entity_id) DO UPDATE SET match_state='ready',
             provider_entity_key=excluded.provider_entity_key,refreshed_at=now()",
    )
    .bind(song)
    .execute(&db)
    .await
    .unwrap();
    for title in ["Renamed (feat. Guest) - Single", "革命前線"] {
        sqlx::query("UPDATE album_editions SET record_title=$2 WHERE album_id=$1")
            .bind(renamed)
            .bind(title)
            .execute(&db)
            .await
            .unwrap();
        assert!(!asked().await.contains(&json!(renamed)), "{title}");
    }
}
