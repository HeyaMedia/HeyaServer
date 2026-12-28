//! Automatic fingerprint matching against stubs of AcoustID and the metadata
//! service.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::{
    Form, Json, Router,
    extract::{Path as Segment, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::{Api, Postgres, Service, eventually};

/// What AcoustID answers for one fingerprint, chosen by its length in seconds.
#[derive(Clone)]
enum Answer {
    Candidates(Vec<Value>),
    /// An error with this code.
    Failed(i64),
    Busy,
}

#[derive(Default)]
struct Catalogue {
    records: BTreeMap<Uuid, Value>,
    links: BTreeMap<(Uuid, String), Vec<Value>>,
    roots: BTreeMap<String, Uuid>,
    discographies: BTreeMap<Uuid, Value>,
    answers: BTreeMap<i64, Answer>,
    /// The length of each fingerprint that was asked for.
    sent: Vec<i64>,
    /// What AcoustID says about the key of the owner.
    approval: &'static str,
}

impl Catalogue {
    fn edition(&mut self, kind: &str, title: &str, data: Value) -> Uuid {
        let id = Uuid::new_v4();
        self.records.insert(id, json!({"revision":1,"record":{
            "id":id,"title":title,"language":"en-US","detail":{"kind":kind,"data":data},
            "ids":{},"aliases":[],"genres":[],"ratings":[],"artwork":[],"counts":{},"evidence":{},"policy":1
        }}));
        id
    }

    fn link(&mut self, parent: Uuid, relation: &str, target: Uuid, fields: Value) {
        let record = &self.records[&target]["record"];
        let mut link = json!({"entity_id":target,"title":record["title"],"relation":relation,
            "target":{"kind":record["detail"]["kind"],"scheme":"fixture","value":target}});
        link.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        self.links
            .entry((parent, relation.to_owned()))
            .or_default()
            .push(link);
    }

    /// A catalog recording and how AcoustID names it.
    fn candidate(
        &mut self,
        title: &str,
        seconds: i64,
        score: f64,
        groups: &[(Uuid, &str)],
    ) -> Value {
        let id = self.edition("recording", title, json!({"isrcs":[]}));
        self.records.get_mut(&id).unwrap()["record"]["ids"] = json!({"musicbrainz":id});
        let groups: Vec<_> = groups
            .iter()
            .map(|(id, title)| json!({"id":id,"title":title,"type":"Album"}))
            .collect();
        json!({"score":score,"recordings":[{"id":id,"title":title,"duration":seconds,
            "artists":[{"name":"Alex Duo"}],"releasegroups":groups}]})
    }

    /// The record behind a candidate.
    fn target(&self, candidate: &Value) -> Uuid {
        let id = candidate["recordings"][0]["id"].as_str().unwrap();
        id.parse().unwrap()
    }
}

type Index = Arc<Mutex<Catalogue>>;

struct Metadata {
    origin: String,
    index: Index,
    task: tokio::task::JoinHandle<()>,
}

impl Metadata {
    async fn start(index: Catalogue) -> Self {
        let index = Arc::new(Mutex::new(index));
        let (changes, completions) = (Uuid::new_v4(), Uuid::new_v4());
        let app = Router::new()
            .route(
                "/v1/changes",
                get(move || async move {
                    Json(json!({"stream_id":changes,"head":0,"next":0,"changes":[]}))
                }),
            )
            .route(
                "/v1/completions",
                get(move || async move {
                    Json(json!({"stream_id":completions,"head":0,"next":0,"completions":[]}))
                }),
            )
            .route("/v1/lookups", post(lookup))
            .route("/v2/lookup", post(fingerprint))
            .route("/v2/user/request_link", get(link_request))
            .route("/v2/user/link_status", get(link_status))
            .route("/v1/catalog/{id}", get(record))
            .route("/v1/catalog/{id}/links", get(links))
            .route("/v1/catalog/{id}/discography", get(discography))
            .with_state(index.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            origin,
            index,
            task,
        }
    }

    fn configure(&self, service: &mut Service, cache: &Path) {
        service.setting("HEYA_METADATA_URL", &self.origin);
        service.setting("HEYA_METADATA_TOKEN", "acoustic-fixture");
        service.setting("HEYA_TEST_ACOUSTID_URL", &self.origin);
        service.setting("HEYA_DATA_DIR", cache.to_str().unwrap());
    }

    fn answer(&self, seconds: i64, answer: Answer) {
        self.index.lock().unwrap().answers.insert(seconds, answer);
    }

    /// How often this song was asked for.
    fn times(&self, seconds: i64) -> usize {
        let index = self.index.lock().unwrap();
        index.sent.iter().filter(|sent| **sent == seconds).count()
    }

    fn submissions(&self) -> usize {
        self.index.lock().unwrap().sent.len()
    }
}

impl Drop for Metadata {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn lookup(State(index): State<Index>, Json(payload): Json<Value>) -> Json<Value> {
    let index = index.lock().unwrap();
    let target = match payload["entity_id"].as_str() {
        Some(id) => Some(id.parse::<Uuid>().unwrap()),
        None => index
            .roots
            .get(payload["evidence"]["kind"].as_str().unwrap())
            .copied(),
    };
    Json(match target {
        Some(id) => json!({"request_id":Uuid::new_v4(),"state":"ready","entity_id":id}),
        None => json!({"request_id":Uuid::new_v4(),"state":"no_match"}),
    })
}

/// The key of the application is ours. The one of the owner counts only once
/// AcoustID has their approval.
fn refuses(headers: &HeaderMap, code: i64) -> Response {
    assert!(headers.contains_key("acoustid-app-key"));
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"status":"error","error":{"code":code,"message":"refused"}})),
    )
        .into_response()
}

async fn link_request(headers: HeaderMap) -> Json<Value> {
    assert!(headers.contains_key("acoustid-app-key"));
    let expires = chrono::Utc::now() + chrono::Duration::minutes(15);
    Json(
        json!({"status":"ok","user":{"apikey":"owner-key","link":{"code":"AB12-CD34",
        "url":"https://acoustid.org/link?code=AB12-CD34","expires":expires.to_rfc3339()}}}),
    )
}

async fn link_status(State(index): State<Index>, headers: HeaderMap) -> Json<Value> {
    assert_eq!(headers["acoustid-user-key"], "owner-key");
    let state = index.lock().unwrap().approval;
    Json(json!({"status":"ok","key":{"state":state}}))
}

async fn fingerprint(
    State(index): State<Index>,
    headers: HeaderMap,
    Form(form): Form<BTreeMap<String, String>>,
) -> Response {
    let mut index = index.lock().unwrap();
    if headers["acoustid-user-key"] != "owner-key" || index.approval != "approved" {
        return refuses(&headers, 6);
    }
    assert!(form["fingerprint"].len() >= 16 && form["meta"] == "recordings releasegroups");
    let seconds = form["duration"].parse().unwrap();
    index.sent.push(seconds);
    match index.answers.get(&seconds) {
        None => Json(json!({"status":"ok","results":[]})).into_response(),
        Some(Answer::Candidates(results)) => {
            Json(json!({"status":"ok","results":results})).into_response()
        }
        Some(Answer::Failed(code)) => refuses(&headers, *code),
        Some(Answer::Busy) => StatusCode::TOO_MANY_REQUESTS.into_response(),
    }
}

async fn record(State(index): State<Index>, Segment(id): Segment<Uuid>) -> Response {
    let index = index.lock().unwrap();
    let Some(edition) = index.records.get(&id) else {
        return (StatusCode::NOT_FOUND, Json(json!({"code":"not_found"}))).into_response();
    };
    (
        [("etag", "\"fixture\""), ("x-heya-freshness", "fresh")],
        Json(edition.clone()),
    )
        .into_response()
}

async fn links(
    State(index): State<Index>,
    Segment(id): Segment<Uuid>,
    Query(page): Query<BTreeMap<String, String>>,
) -> Json<Value> {
    let index = index.lock().unwrap();
    let key = (id, page.get("relation").cloned().unwrap_or_default());
    let rows = index.links.get(&key).cloned().unwrap_or_default();
    Json(json!({"revision":1,"links":rows,"next":null}))
}

async fn discography(State(index): State<Index>, Segment(id): Segment<Uuid>) -> Json<Value> {
    let index = index.lock().unwrap();
    let items = index
        .discographies
        .get(&id)
        .cloned()
        .unwrap_or_else(|| json!([]));
    Json(json!({"artist_id":id,"items":items}))
}

/// One music library with a disc of files and a stub service.
struct Fixture {
    service: Service,
    db: PgPool,
    metadata: Metadata,
    disc: PathBuf,
    _pg: Postgres,
    _cache: tempfile::TempDir,
    _root: tempfile::TempDir,
}

impl Fixture {
    async fn start(index: Catalogue, files: &[String]) -> Self {
        let pg = Postgres::start().await;
        let (url, db) = pg.database("backend").await;
        let mut service = Service::new(url);
        service.cli(&["migrate"]).await;
        let cache = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let disc = root.path().join("Alex Duo/2024 - Offshore/Disc 1");
        fs::create_dir_all(&disc).unwrap();
        for name in files {
            fs::write(disc.join(name), name).unwrap();
        }
        let metadata = Metadata::start(index).await;
        metadata.configure(&mut service, cache.path());
        service
            .cli(&[
                "library",
                "add",
                "music",
                "music",
                root.path().to_str().unwrap(),
            ])
            .await;
        service
            .cli(&["library", "configure", "music", "--enrich", "true"])
            .await;
        let fixture = Self {
            service,
            db,
            metadata,
            disc,
            _pg: pg,
            _cache: cache,
            _root: root,
        };
        fixture.scan().await;
        fixture
    }

    /// Connect AcoustID as an administrator does.
    async fn connect(&self, name: &str) {
        let path = "/v1/admin/metadata/acoustid";
        let admin = self.service.create_account(name, true).await;
        let server = self.service.start("serve").await;
        let api = Api::login(&self.service, &server, &admin).await;
        assert_eq!(api.get(path).await["state"], "none");
        let waiting = api.request(reqwest::Method::POST, path, None, 200).await;
        assert_eq!(waiting["state"], "waiting");
        assert_eq!(waiting["code"], "AB12-CD34");
        assert_eq!(waiting["link"], "https://acoustid.org/link?code=AB12-CD34");
        self.metadata.index.lock().unwrap().approval = "pending";
        assert_eq!(api.get(path).await["state"], "waiting");
        self.metadata.index.lock().unwrap().approval = "approved";
        eventually("the approval", async || {
            let now = api.get(path).await;
            assert!(!now.to_string().contains("owner-key"));
            (now["state"] == "connected" && now["link"].is_null()).then_some(())
        })
        .await;
        server.stop().await;
    }

    async fn scan(&self) {
        self.service
            .cli(&["library", "scan", "music", "--probe-limit", "0"])
            .await;
    }

    async fn sync(&self) {
        self.service.cli(&["metadata", "sync"]).await;
    }

    async fn track(&self, number: i64) -> Uuid {
        sqlx::query_scalar(
            "SELECT e.id FROM entities e JOIN music_tracks t ON t.id=e.id
             WHERE t.track_number=$1::int AND e.available",
        )
        .bind(number as i32)
        .fetch_one(&self.db)
        .await
        .unwrap()
    }

    /// Give a track a length and a stored fingerprint, as analysis would.
    async fn analyze(&self, number: i64, seconds: i64) {
        let track = self.track(number).await;
        sqlx::query("UPDATE entities SET duration_ms=$2 WHERE id=$1")
            .bind(track)
            .bind(seconds * 1000)
            .execute(&self.db)
            .await
            .unwrap();
        sqlx::query(
            "WITH printed AS (INSERT INTO sonic_analysis(file_id,fingerprint)
                 SELECT file_id,$2 FROM entity_files WHERE entity_id=$1
                 ON CONFLICT(file_id) DO UPDATE SET fingerprint=excluded.fingerprint
                 RETURNING file_id)
             INSERT INTO file_steps(file_id,step,version,stamp,state)
             SELECT f.id,'fingerprint','1',f.content_stamp,'done'
             FROM printed p JOIN library_files f ON f.id=p.file_id
             ON CONFLICT(file_id,step) DO UPDATE SET state='done'",
        )
        .bind(track)
        .bind(vec![number as u8; 128])
        .execute(&self.db)
        .await
        .unwrap();
    }

    async fn state(&self, number: i64) -> Option<(String, Option<Uuid>)> {
        sqlx::query_as(
            "SELECT match_state,provider_entity_key FROM entity_metadata WHERE entity_id=$1",
        )
        .bind(self.track(number).await)
        .fetch_optional(&self.db)
        .await
        .unwrap()
    }

    async fn outcome(&self, number: i64) -> (Option<String>, Option<String>) {
        sqlx::query_as(
            "SELECT CASE WHEN s.state IN ('done','nothing') THEN a.acoustid_outcome END,s.reason
             FROM sonic_analysis a JOIN entity_files f ON f.file_id=a.file_id
             LEFT JOIN file_steps s ON s.file_id=a.file_id AND s.step='acoustid'
             WHERE f.entity_id=$1",
        )
        .bind(self.track(number).await)
        .fetch_one(&self.db)
        .await
        .unwrap()
    }

    /// Run passes until the given tracks have a final answer.
    async fn finish(&self, numbers: &[i64]) {
        eventually("fingerprint outcomes", async || {
            self.sync().await;
            for number in numbers {
                self.outcome(*number).await.0.as_ref()?;
            }
            Some(())
        })
        .await;
    }

    /// Let the next pass retry at once.
    async fn elapse(&self) {
        sqlx::query(
            "UPDATE file_steps SET retry_at=now() WHERE step='acoustid' AND retry_at IS NOT NULL",
        )
        .execute(&self.db)
        .await
        .unwrap();
    }
}

/// An artist whose album holds tracks 1 to 6 of the local disc.
fn album(index: &mut Catalogue, group: Uuid) -> Vec<Uuid> {
    let artist = index.edition("artist", "Alex Duo", json!({}));
    index.records.get_mut(&artist).unwrap()["record"]["ids"] =
        json!({"musicbrainz":Uuid::new_v4()});
    index.roots.insert("artist".into(), artist);
    let album = index.edition("release_group", "Offshore", json!({"secondary_types":[]}));
    index.records.get_mut(&album).unwrap()["record"]["ids"] = json!({"musicbrainz":group});
    index.link(artist, "release_group", album, json!({"date":"2024-01-01"}));
    let release = index.edition("release", "Offshore", json!({"media":[]}));
    index.link(album, "release", release, json!({}));
    index.discographies.insert(
        artist,
        json!([{"title":"Offshore","category":"album","aliases":[],"track_lists":[release],
            "versions":[{"entity_id":album,"relation":"release_group"}]}]),
    );
    (1..=6)
        .map(|n| {
            let id = index.edition("recording", &format!("Song {n}"), json!({"isrcs":[]}));
            index.link(
                release,
                "track",
                id,
                json!({"medium":1,"position":n,
                "credits":[{"name":"Alex Duo","join_phrase":"","id":null}]}),
            );
            id
        })
        .collect()
}

const CASES: &[(i64, &str)] = &[
    (11, "11 - Accepted.flac"),
    (12, "12 - Quiet.flac"),
    (13, "13 - Long.flac"),
    (14, "14 - Remixed.flac"),
    (15, "15 - Stage.flac"),
    (16, "16 - Track 16.flac"),
    (17, "17 - Twin.flac"),
    (18, "18 - Track 18.flac"),
    (19, "19 - Tagged.flac"),
    (20, "20 - Elsewhere.flac"),
];

fn length(number: i64) -> i64 {
    100 + 20 * number
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn fingerprint_evidence_decides_unmatched_tracks() {
    let mut index = Catalogue::default();
    let group = Uuid::new_v4();
    let tracks = album(&mut index, group);
    let home = [(group, "Offshore")];
    let other = [(Uuid::new_v4(), "Another Album")];
    let single = |index: &mut Catalogue, number: i64, title: &str| {
        let hit = index.candidate(title, length(number), 0.98, &home);
        index
            .answers
            .insert(length(number), Answer::Candidates(vec![hit.clone()]));
        index.target(&hit)
    };
    let accepted = single(&mut index, 11, "Accepted");
    let quiet = index.candidate("Quiet", length(12), 0.5, &home);
    index
        .answers
        .insert(length(12), Answer::Candidates(vec![quiet]));
    let long = index.candidate("Long", length(13) + 10, 0.98, &home);
    index
        .answers
        .insert(length(13), Answer::Candidates(vec![long]));
    single(&mut index, 14, "Remixed (Remix)");
    single(&mut index, 15, "Stage (Live)");
    let junk = single(&mut index, 16, "A Real Name");
    // Two recordings of one song. The closer one has no known album.
    let near = index.candidate("Twin", length(17), 0.98, &[]);
    let owned = index.candidate("Twin", length(17) + 2, 0.98, &home);
    let chosen = index.target(&owned);
    index
        .answers
        .insert(length(17), Answer::Candidates(vec![near, owned]));
    let one = index.candidate("First Name", length(18), 0.98, &home);
    let two = index.candidate("Second Name", length(18), 0.98, &home);
    index
        .answers
        .insert(length(18), Answer::Candidates(vec![one, two]));
    single(&mut index, 19, "Tagged");
    let away = index.candidate("Elsewhere", length(20), 0.98, &other);
    index
        .answers
        .insert(length(20), Answer::Candidates(vec![away]));

    let files: Vec<String> = (1..=6)
        .map(|n| format!("{n:02} - Song {n}.flac"))
        .chain(CASES.iter().map(|case| case.1.to_owned()))
        .collect();
    let fixture = Fixture::start(index, &files).await;
    eventually("album tracks bound", async || {
        fixture.sync().await;
        (fixture.state(6).await? == ("ready".into(), Some(tracks[5]))).then_some(())
    })
    .await;
    fixture.analyze(1, length(1)).await;
    for (number, _) in CASES {
        fixture.analyze(*number, length(*number)).await;
    }
    sqlx::query(
        "INSERT INTO entities_details(entity_id,key,ordinal,value) VALUES($1,'musicbrainz',0,$2)",
    )
    .bind(fixture.track(19).await)
    .bind(Uuid::new_v4().to_string())
    .execute(&fixture.db)
    .await
    .unwrap();
    // Nobody is asked without the owner's key.
    fixture.sync().await;
    assert_eq!(fixture.metadata.submissions(), 0);
    fixture.connect("owner").await;
    let before = fixture.state(1).await;
    let numbers: Vec<_> = CASES.iter().map(|case| case.0).collect();
    fixture.finish(&numbers).await;

    for (number, target) in [(11, accepted), (16, junk), (17, chosen)] {
        assert_eq!(
            fixture.state(number).await,
            Some(("ready".into(), Some(target))),
            "track {number}"
        );
        assert_eq!(fixture.outcome(number).await.0.as_deref(), Some("matched"));
    }
    for number in [12, 13] {
        assert_eq!(fixture.outcome(number).await.0.as_deref(), Some("no_match"));
        assert!(
            fixture
                .state(number)
                .await
                .is_none_or(|s| s.0 == "no_match" && s.1.is_none()),
            "track {number}"
        );
    }
    for number in [14, 15, 18, 19, 20] {
        assert_eq!(
            fixture.state(number).await,
            Some(("needs_review".into(), None)),
            "track {number}"
        );
    }
    assert_eq!(fixture.state(1).await, before);
    assert_eq!(fixture.metadata.times(length(1)), 0);
    let (choice, alternatives): (Option<String>, Option<i32>) = sqlx::query_as(
        "SELECT review_choice_key,acoustid_alternatives FROM entity_metadata WHERE entity_id=$1",
    )
    .bind(fixture.track(17).await)
    .fetch_one(&fixture.db)
    .await
    .unwrap();
    assert_eq!((choice, alternatives), (None, Some(1)));

    // A rescan repeats nothing. A changed file gets one more lookup.
    let sent = fixture.metadata.submissions();
    assert_eq!(sent, CASES.len());
    fixture.scan().await;
    fixture.sync().await;
    fixture.sync().await;
    assert_eq!(fixture.metadata.submissions(), sent);
    fs::write(
        fixture.disc.join("12 - Quiet.flac"),
        "a different recording",
    )
    .unwrap();
    fixture.scan().await;
    fixture.analyze(12, length(12)).await;
    fixture.finish(&[12]).await;
    assert_eq!(fixture.metadata.times(length(12)), 2);
    assert_eq!(fixture.metadata.submissions(), sent + 1);

    // The admin responses carry the evidence. Without a probe, a rescan does
    // not keep the lengths that analyze() set.
    fixture.analyze(15, length(15)).await;
    let admin = fixture.service.create_account("admin", true).await;
    let server = fixture.service.start("serve").await;
    let api = Api::login(&fixture.service, &server, &admin).await;
    let matched = api
        .get(&format!(
            "/v1/admin/metadata/{}/match",
            fixture.track(11).await
        ))
        .await;
    assert_eq!(matched["fingerprint"]["duration_difference_ms"], 0);
    assert_eq!(
        matched["fingerprint"]["agreed"],
        json!(["duration", "title", "artist", "album"])
    );
    assert!(
        matched["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("acoustic_fingerprint"))
    );
    let review = api
        .get(&format!("/v1/admin/metadata/{}", fixture.track(15).await))
        .await;
    assert_eq!(review["state"], "needs_selection");
    assert_eq!(
        review["fingerprint_candidates"][0]["held"],
        json!(["title", "version"])
    );
    let overview = api.get("/v1/admin/overview").await;
    assert_eq!(
        overview["metadata"]["fingerprints"],
        json!({"status":"working","waiting":0,"tried":10,"matched":3})
    );
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn fingerprint_failures_are_not_misses() {
    // The artist does not match, so the tracks have no lookup rows.
    let mut index = Catalogue::default();
    let hit = index.candidate("Lonely", 300, 0.98, &[(Uuid::new_v4(), "Offshore")]);
    let target = index.target(&hit);
    let manual = index.candidate("Chosen", 400, 0.98, &[]);
    index.answers.insert(400, Answer::Candidates(vec![manual]));
    index.answers.insert(300, Answer::Failed(4));
    let files = ["01 - Lonely.flac".to_owned(), "02 - Chosen.flac".to_owned()];
    let fixture = Fixture::start(index, &files).await;
    eventually("artist finished", async || {
        fixture.sync().await;
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM entity_metadata m JOIN entities e ON e.id=m.entity_id
                WHERE e.kind='artist' AND m.match_state='no_match')",
        )
        .fetch_one(&fixture.db)
        .await
        .unwrap()
        .then_some(())
    })
    .await;
    fixture.connect("owner").await;
    // An administrator asked for this one.
    fixture.analyze(2, 400).await;
    let chosen = fixture.track(2).await;
    sqlx::query(
        "INSERT INTO entity_metadata(entity_id,match_state,review_choice_key,lookup_retry_key,next_retry_at)
         SELECT entity_id,'queued','fingerprint:'||file_id,$2,now() FROM entity_files WHERE entity_id=$1
         ON CONFLICT (entity_id) DO UPDATE SET match_state=excluded.match_state,
             review_choice_key=excluded.review_choice_key,
             lookup_retry_key=excluded.lookup_retry_key,next_retry_at=excluded.next_retry_at",
    )
    .bind(chosen)
    .bind(Uuid::now_v7())
    .execute(&fixture.db)
    .await
    .unwrap();
    fixture.sync().await;
    let manual_row = || async {
        sqlx::query_as::<_, (String, Option<String>, Option<Uuid>)>(
            "SELECT match_state,review_choice_key,lookup_request_key FROM entity_metadata WHERE entity_id=$1",
        )
        .bind(chosen)
        .fetch_one(&fixture.db)
        .await
        .unwrap()
    };
    let asked = manual_row().await;
    assert_eq!(asked.0, "needs_review");
    fixture.analyze(1, 300).await;
    let status = || async {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT reason FROM file_steps WHERE step='acoustid' AND done_at IS NOT NULL
             ORDER BY done_at DESC LIMIT 1",
        )
        .fetch_optional(&fixture.db)
        .await
        .unwrap()
        .flatten()
    };

    let cases = [
        (Answer::Failed(4), Some("provider_disabled")),
        // Neither says anything about the key.
        (Answer::Failed(5), Some("acoustid_unavailable")),
        (Answer::Busy, Some("lookup_rate_limited")),
        (Answer::Failed(6), Some("credentials_rejected")),
    ];
    for (count, (answer, expected)) in cases.into_iter().enumerate() {
        fixture.metadata.answer(300, answer);
        fixture.elapse().await;
        fixture.sync().await;
        assert_eq!(status().await.as_deref(), expected, "{count}");
        assert_eq!(fixture.outcome(1).await.0, None);
        // The sync may have looked the song up by name; nothing identified it.
        assert_eq!(fixture.state(1).await.and_then(|state| state.1), None);
        // The server backs off instead of asking again.
        fixture.sync().await;
        assert_eq!(fixture.metadata.times(300), count + 1);
    }

    // AcoustID does not take the key any more, so nobody is asked with it.
    fixture.elapse().await;
    fixture.sync().await;
    assert_eq!(fixture.metadata.times(300), 4);
    let (state, key): (String, Option<String>) =
        sqlx::query_as("SELECT state,sealed_key FROM acoustid_connection")
            .fetch_one(&fixture.db)
            .await
            .unwrap();
    assert_eq!((state.as_str(), key), ("refused", None));
    // The owner disconnects and connects again. What was refused is asked at once.
    sqlx::query("DELETE FROM acoustid_connection")
        .execute(&fixture.db)
        .await
        .unwrap();
    fixture.metadata.answer(300, Answer::Candidates(vec![hit]));
    fixture.connect("second").await;
    fixture.finish(&[1]).await;
    assert_eq!(fixture.state(1).await, Some(("ready".into(), Some(target))));
    assert_eq!(manual_row().await, asked);
    assert_eq!(fixture.metadata.times(400), 1);
}
