//! Automatic fingerprint matching against a stub metadata service.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::{Path as Segment, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::{Api, Postgres, Service, eventually};

/// What the stub answers for one fingerprint, chosen by its length in seconds.
#[derive(Clone)]
enum Answer {
    Candidates(Vec<Value>),
    Failed(&'static str),
    Paused,
}

#[derive(Default)]
struct Catalogue {
    records: BTreeMap<Uuid, Value>,
    links: BTreeMap<(Uuid, String), Vec<Value>>,
    roots: BTreeMap<String, Uuid>,
    discographies: BTreeMap<Uuid, Value>,
    answers: BTreeMap<i64, Answer>,
    /// Candidate token to catalog record.
    tokens: BTreeMap<Uuid, Uuid>,
    results: BTreeMap<Uuid, Value>,
    /// Length and idempotency key of each fingerprint submission.
    sent: Vec<(i64, String)>,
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

    /// A catalog recording and the fingerprint candidate that points at it.
    fn candidate(
        &mut self,
        title: &str,
        seconds: i64,
        score: f64,
        groups: &[(Uuid, &str)],
    ) -> Value {
        let id = self.edition("recording", title, json!({"isrcs":[]}));
        let mbid = Uuid::new_v4();
        self.records.get_mut(&id).unwrap()["record"]["ids"] = json!({"musicbrainz":mbid});
        let token = Uuid::new_v4();
        self.tokens.insert(token, id);
        let groups: Vec<_> = groups
            .iter()
            .map(|(id, title)| json!({"id":id,"title":title,"primary_type":"Album","secondary_types":[]}))
            .collect();
        json!({"id":null,"musicbrainz":mbid,"kind":"recording","title":title,"date":null,"candidate":token,
            "recording":{"score":score,"duration_ms":seconds*1000,"title":title,
                "artists":["Alex Duo"],"release_groups":groups}})
    }

    /// The record behind a candidate.
    fn target(&self, candidate: &Value) -> Uuid {
        self.tokens[&candidate["candidate"].as_str().unwrap().parse().unwrap()]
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
            .route("/v1/lookups/fingerprint", post(fingerprint))
            .route("/v1/lookups/{id}", get(result))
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
        service.setting("HEYA_DATA_DIR", cache.to_str().unwrap());
    }

    fn answer(&self, seconds: i64, answer: Answer) {
        self.index.lock().unwrap().answers.insert(seconds, answer);
    }

    fn keys(&self, seconds: i64) -> Vec<String> {
        let index = self.index.lock().unwrap();
        index
            .sent
            .iter()
            .filter(|row| row.0 == seconds)
            .map(|row| row.1.clone())
            .collect()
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
    let target = match payload["candidate"].as_str() {
        Some(token) => index.tokens.get(&token.parse().unwrap()),
        None => index
            .roots
            .get(payload["evidence"]["kind"].as_str().unwrap()),
    };
    Json(match target {
        Some(id) => json!({"request_id":Uuid::new_v4(),"state":"ready","entity_id":id}),
        None => json!({"request_id":Uuid::new_v4(),"state":"no_match"}),
    })
}

async fn fingerprint(State(index): State<Index>, Json(payload): Json<Value>) -> Response {
    let mut index = index.lock().unwrap();
    let seconds = payload["input"]["duration"].as_i64().unwrap();
    let key = payload["key"].as_str().unwrap().to_owned();
    index.sent.push((seconds, key));
    let request = Uuid::new_v4();
    let body = match index.answers.get(&seconds) {
        None => json!({"request_id":request,"state":"no_match"}),
        Some(Answer::Candidates(candidates)) => {
            json!({"request_id":request,"state":"needs_selection","candidates":candidates})
        }
        Some(Answer::Failed(code)) => {
            json!({"request_id":request,"state":"failed","error_code":code})
        }
        Some(Answer::Paused) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"code":"provider_paused"})),
            )
                .into_response();
        }
    };
    index.results.insert(request, body.clone());
    Json(body).into_response()
}

async fn result(State(index): State<Index>, Segment(id): Segment<Uuid>) -> Response {
    match index.lock().unwrap().results.get(&id) {
        Some(body) => Json(body.clone()).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"code":"not_found"}))).into_response(),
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
            "INSERT INTO sonic_analysis(file_id,model_version,fingerprint)
             SELECT file_id,'fixture',$2 FROM entity_files WHERE entity_id=$1
             ON CONFLICT(file_id) DO UPDATE SET fingerprint=excluded.fingerprint",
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
            "SELECT a.acoustid_outcome,a.acoustid_error FROM sonic_analysis a
             JOIN entity_files f ON f.file_id=a.file_id WHERE f.entity_id=$1",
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
            "UPDATE sonic_analysis SET acoustid_retry_at=now() WHERE acoustid_retry_at IS NOT NULL",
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
    assert_eq!(fixture.metadata.submissions(), 0, "no fingerprints yet");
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
    assert!(fixture.metadata.keys(length(1)).is_empty());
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
    assert_eq!(fixture.metadata.keys(length(12)).len(), 2);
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
    let mut old = hit.clone();
    old.as_object_mut().unwrap().remove("recording");
    let manual = index.candidate("Chosen", 400, 0.98, &[]);
    index.answers.insert(400, Answer::Candidates(vec![manual]));
    index
        .answers
        .insert(300, Answer::Failed("provider_disabled"));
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
            "SELECT acoustid_error FROM sonic_analysis WHERE acoustid_checked_at IS NOT NULL
             ORDER BY acoustid_checked_at DESC LIMIT 1",
        )
        .fetch_optional(&fixture.db)
        .await
        .unwrap()
        .flatten()
    };

    let cases = [
        (Answer::Failed("provider_disabled"), "provider_disabled"),
        (
            Answer::Failed("credentials_rejected"),
            "credentials_rejected",
        ),
        (Answer::Paused, "credentials_rejected"),
        (Answer::Candidates(vec![old]), "outdated_server"),
    ];
    for (count, (answer, expected)) in cases.into_iter().enumerate() {
        fixture.metadata.answer(300, answer);
        fixture.elapse().await;
        fixture.sync().await;
        assert_eq!(status().await.as_deref(), Some(expected));
        assert_eq!(fixture.outcome(1).await.0, None);
        // The sync may have looked the song up by name; nothing identified it.
        assert_eq!(fixture.state(1).await.and_then(|state| state.1), None);
        // The service backs off instead of asking again.
        fixture.sync().await;
        let keys = fixture.metadata.keys(300);
        assert_eq!(keys.len(), count + 1);
        assert!(!keys[..count].contains(&keys[count]), "a new key each time");
    }
    let hours: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM acoustid_retry_at-now())::float8/3600 FROM sonic_analysis
         WHERE acoustid_error='outdated_server'",
    )
    .fetch_one(&fixture.db)
    .await
    .unwrap();
    // It may be a service that is being replaced: asked again within the hour.
    assert!((0.9..=1.0).contains(&hours), "{hours}");

    fixture.metadata.answer(300, Answer::Candidates(vec![hit]));
    fixture.elapse().await;
    fixture.finish(&[1]).await;
    assert_eq!(fixture.state(1).await, Some(("ready".into(), Some(target))));
    assert_eq!(manual_row().await, asked);
    assert_eq!(fixture.metadata.keys(400).len(), 1);
}
