use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{Postgres, Service};
use crate::receipts::{Exchange, Receipts};
use crate::support::eventually;

#[path = "metadata_edits.rs"]
mod metadata_edits;
#[path = "show_order.rs"]
mod show_order;

type Index = Arc<Mutex<Catalogue>>;

#[derive(Default)]
struct Catalogue {
    records: BTreeMap<Uuid, Value>,
    links: BTreeMap<(Uuid, String), Vec<Value>>,
    roots: BTreeMap<String, Uuid>,
    requests: BTreeMap<(Uuid, String), usize>,
    submissions: Vec<Value>,
    rejected: BTreeSet<String>,
    throttled: BTreeSet<Uuid>,
    gone: BTreeSet<Uuid>,
    pending: BTreeMap<Uuid, Uuid>,
    refreshes: BTreeMap<Uuid, String>,
    receipts: Receipts,
    discographies: BTreeMap<Uuid, Value>,
}

impl Catalogue {
    fn edition(&mut self, kind: &str, title: &str, data: Value) -> Uuid {
        let id = Uuid::new_v4();
        self.records.insert(id,json!({"revision":1,"record":{
            "id":id,"title":title,"language":"en-US","detail":{"kind":kind,"data":data},
            "ids":{},"aliases":[],"genres":[],"ratings":[],"artwork":[],"counts":{},"evidence":{},"policy":1
        }}));
        id
    }

    fn root(&mut self, kind: &str, title: &str, data: Value) -> Uuid {
        let id = self.edition(kind, title, data);
        assert!(self.roots.insert(kind.to_owned(), id).is_none());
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
}

struct Metadata {
    origin: String,
    index: Index,
    task: tokio::task::JoinHandle<()>,
}

impl Metadata {
    async fn start(index: Catalogue) -> Self {
        let index = Arc::new(Mutex::new(index));
        let stream = Uuid::new_v4();
        let app = Router::new()
            .route(
                "/v1/changes",
                get(move || async move {
                    Json(json!({"stream_id":stream,"head":0,"next":0,"changes":[]}))
                }),
            )
            .route("/v1/lookups", post(lookup))
            .route("/v1/exchange", post(exchange))
            .route("/v1/catalog/{id}", get(record))
            .route("/v1/catalog/{id}/links", get(links))
            .route("/v1/catalog/{id}/discography", get(discography))
            .route("/v1/requests/{id}", get(status))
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

    fn configure(&self, service: &mut Service, cache: &std::path::Path) {
        service.setting("HEYA_METADATA_URL", &self.origin);
        service.setting("HEYA_DATA_DIR", cache.to_str().unwrap());
    }

    fn calls(&self, id: Uuid, relation: &str) -> usize {
        self.index
            .lock()
            .unwrap()
            .requests
            .get(&(id, relation.to_owned()))
            .copied()
            .unwrap_or(0)
    }
}

impl Drop for Metadata {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn lookup(State(index): State<Index>, Json(payload): Json<Value>) -> Json<Value> {
    let mut index = index.lock().unwrap();
    let kind = payload["evidence"]["kind"].as_str().unwrap();
    index.submissions.push(payload.clone());
    // A record that a person chose is the answer.
    if let Some(id) = payload["entity_id"].as_str() {
        return index.receipts.save(json!({"state":"ready","entity_id":id}));
    }
    if payload["evidence"]["ids"]["tmdb"]
        .as_str()
        .is_some_and(|id| index.rejected.contains(id))
    {
        return index
            .receipts
            .save(json!({"state":"failed","error_code":"identity_conflict"}));
    }
    let result = match index.roots.get(kind) {
        Some(id) => json!({"state":"ready","entity_id":id}),
        None => json!({"state":"no_match"}),
    };
    index.receipts.save(result)
}

async fn exchange(State(index): State<Index>, Json(batch): Json<Exchange>) -> Json<Value> {
    index.lock().unwrap().receipts.answer(batch)
}

async fn record(State(index): State<Index>, Path(id): Path<Uuid>, request: HeaderMap) -> Response {
    let mut index = index.lock().unwrap();
    *index.requests.entry((id, "record".to_owned())).or_default() += 1;
    if index.gone.contains(&id) {
        return (StatusCode::GONE, Json(json!({"code":"deleted"}))).into_response();
    }
    if index.throttled.contains(&id) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"code":"queue_full"})),
        )
            .into_response();
    }
    if let Some(receipt) = index.pending.get(&id) {
        return (
            StatusCode::ACCEPTED,
            [("retry-after", "30")],
            Json(json!({"request_id":receipt})),
        )
            .into_response();
    }
    let Some(edition) = index.records.get(&id) else {
        return (StatusCode::NOT_FOUND, Json(json!({"code":"not_found"}))).into_response();
    };
    let tag = format!("\"r{}\"", edition["revision"]);
    let headers = [
        ("etag", tag.clone()),
        ("x-heya-freshness", "fresh".to_owned()),
    ];
    if request
        .get("if-none-match")
        .is_some_and(|known| known == tag.as_str())
    {
        (StatusCode::NOT_MODIFIED, headers).into_response()
    } else {
        (headers, Json(edition.clone())).into_response()
    }
}

#[derive(Deserialize)]
struct LinkPage {
    relation: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

async fn links(
    State(index): State<Index>,
    Path(id): Path<Uuid>,
    Query(page): Query<LinkPage>,
) -> Json<Value> {
    let mut index = index.lock().unwrap();
    let key = (id, page.relation.unwrap_or_default());
    *index.requests.entry(key.clone()).or_default() += 1;
    let rows = index.links.get(&key).map(Vec::as_slice).unwrap_or_default();
    let first = page.offset.unwrap_or_default().min(rows.len());
    let last = (first + page.limit.unwrap_or(100)).min(rows.len());
    let revision = index
        .records
        .get(&id)
        .map_or(json!(1), |edition| edition["revision"].clone());
    Json(
        json!({"revision":revision,"links":&rows[first..last],"next":(last < rows.len()).then_some(last)}),
    )
}

async fn discography(State(index): State<Index>, Path(id): Path<Uuid>) -> Json<Value> {
    let index = index.lock().unwrap();
    Json(
        json!({"artist_id":id,"items":index.discographies.get(&id).cloned().unwrap_or_else(||json!([]))}),
    )
}

async fn status(State(index): State<Index>, Path(id): Path<Uuid>) -> Response {
    let mut index = index.lock().unwrap();
    *index.requests.entry((id, "status".to_owned())).or_default() += 1;
    match index.refreshes.get(&id) {
        Some(state) => Json(json!({"state":state,"attempts":0,"revision":0})).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"code":"not_found"}))).into_response(),
    }
}

fn specials(index: &mut Catalogue) -> (Uuid, Uuid, Uuid) {
    let tv = index.root("tv", "Blue Harbor", json!({}));
    let season = index.edition("season", "Specials", json!({"series_id":"100","number":0}));
    index.link(tv, "season", season, json!({"position":0}));
    let episodes: Vec<_> = (1..=101)
        .map(|episode| {
            let id = index.edition(
                "episode",
                &format!("Special {episode}"),
                json!({"series_id":"100","season":0,"episode":episode}),
            );
            index.link(season, "episode", id, json!({"position":episode}));
            id
        })
        .collect();
    (season, episodes[0], episodes[100])
}

fn anime(index: &mut Catalogue) -> (Uuid, Uuid) {
    let anime = index.root("anime", "Star Circuit", json!({}));
    let season = index.edition(
        "anime_season",
        "Season 2",
        json!({"series_id":"200","number":2}),
    );
    let episode = index.edition(
        "anime_episode",
        "The Crossing",
        json!({"series_id":"200","season":2,"episode":1}),
    );
    let other = index.edition(
        "anime_episode",
        "Conflicting Order",
        json!({"series_id":"200","season":2,"episode":2}),
    );
    let placement = json!([{"scheme":"thexem","season":2,"episode":"1","absolute":"13"}]);
    index.link(anime, "season", season, json!({"position":2}));
    index.link(
        season,
        "episode",
        episode,
        json!({"position":1,"placements":placement}),
    );
    index.link(
        anime,
        "episode",
        episode,
        json!({"position":13,"placements":placement}),
    );
    index.link(season,"episode",other,json!({"position":2,"placements":[{"scheme":"thexem","season":2,"episode":"2","absolute":"15"}]}));
    (anime, episode)
}

fn music(index: &mut Catalogue) -> (Uuid, Uuid, [Uuid; 2], Vec<Uuid>) {
    let artist = index.root("artist", "Alex Duo", json!({}));
    let mbid = Uuid::new_v4();
    index.records.get_mut(&artist).unwrap()["record"]["ids"] = json!({"musicbrainz":mbid});
    let album = index.edition("release_group", "Offshore", json!({"secondary_types":[]}));
    let older = index.edition("release_group", "Offshore", json!({"secondary_types":[]}));
    index.link(artist, "release_group", album, json!({"date":"2024-01-01"}));
    index.link(artist, "release_group", older, json!({"date":"2016"}));
    let editions = [
        index.edition("release", "Offshore", json!({"media":[]})),
        index.edition("release", "Offshore Alternate", json!({"media":[]})),
    ];
    for id in editions {
        index.link(album, "release", id, json!({}));
    }
    for n in 0..10 {
        let id = index.edition(
            "release",
            &format!("Other Pressing {n}"),
            json!({"media":[]}),
        );
        index.link(album, "release", id, json!({}));
    }
    index.discographies.insert(
        artist,
        json!([{"title":"Offshore","category":"album","aliases":[],"track_lists":editions,
        "versions":[{"entity_id":album,"relation":"release_group"}]}]),
    );
    let mut tracks = Vec::new();
    for n in 1..=7 {
        let title = if n == 3 {
            "Song 3 (Live)".to_owned()
        } else {
            format!("Song {n}")
        };
        let id = index.edition("recording", &title, json!({"isrcs":[]}));
        let alternate = if n == 2 {
            index.edition("recording", &title, json!({"isrcs":[]}))
        } else {
            id
        };
        let credit = if n == 4 { "Another Artist" } else { "Alex Duo" };
        let credit_id = if n == 5 { Some(Uuid::new_v4()) } else { None };
        for (edition, track) in [(editions[0], id), (editions[1], alternate)] {
            index.link(edition,"track",track,json!({"medium":2,"position":n,"credits":[{"name":credit,"join_phrase":"","id":credit_id}]}));
        }
        tracks.push(id);
    }
    (artist, album, editions, tracks)
}

async fn scan(service: &Service, library: &str) {
    service
        .cli(&["library", "scan", library, "--probe-limit", "0"])
        .await;
}

async fn bindings(db: &PgPool, library: &str, kind: &str) -> BTreeMap<String, Uuid> {
    sqlx::query_as::<_, (String,Uuid)>("SELECT e.title,m.provider_entity_key FROM entities e JOIN libraries l ON l.id=e.library_id
        JOIN entity_metadata m ON m.entity_id=e.id WHERE l.name=$1 AND e.kind=$2 AND m.match_state='ready'")
        .bind(library).bind(kind).fetch_all(db).await.unwrap().into_iter().collect()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn nested_video_and_music_hierarchy() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let cache = tempfile::tempdir().unwrap();
    let roots = tempfile::tempdir().unwrap();
    let mut index = Catalogue::default();
    let (specials, first, later) = specials(&mut index);
    let (anime_root, crossing) = anime(&mut index);
    let (artist, album, editions, tracks) = music(&mut index);
    let metadata = Metadata::start(index).await;
    metadata.configure(&mut service, cache.path());
    service.cli(&["metadata", "sync"]).await;
    let tv = roots.path().join("tv");
    let anime = roots.path().join("anime");
    let music = roots.path().join("music/Alex Duo/2024 - Offshore/Disc 2");
    for directory in [&tv, &anime, &music] {
        fs::create_dir_all(directory).unwrap();
    }
    for number in [101, 103, 104] {
        File::create(tv.join(format!("Blue Harbor - S00E{number}.mkv"))).unwrap();
    }
    for name in [
        "Star Circuit - S02E01 - 013.mkv",
        "Star Circuit - S02E02 - 014.mkv",
    ] {
        File::create(anime.join(name)).unwrap();
    }
    for number in 1..=7 {
        File::create(music.join(format!("{number:02} - Song {number}.flac"))).unwrap();
    }
    for name in ["tv", "anime", "music"] {
        service
            .cli(&[
                "library",
                "add",
                name,
                name,
                roots.path().join(name).to_str().unwrap(),
            ])
            .await;
        service
            .cli(&["library", "configure", name, "--enrich", "true"])
            .await;
        scan(&service, name).await;
    }
    let handpicked = Uuid::new_v4();
    let manual: Uuid = sqlx::query_scalar("INSERT INTO entity_metadata(entity_id,provider_entity_key,match_state,language)
        SELECT id,$1,'ready','en-US' FROM entity_specs WHERE kind='episode' AND episode_number=104
        ON CONFLICT(entity_id) DO UPDATE SET provider_entity_key=excluded.provider_entity_key,match_state='ready',next_retry_at=NULL RETURNING entity_id")
        .bind(handpicked).fetch_one(&db).await.unwrap();
    service
        .cli(&[
            "metadata",
            "edit",
            &manual.to_string(),
            r#"{"title":"My title"}"#,
        ])
        .await;
    eventually("published hierarchy",async || {
        sqlx::query("UPDATE entity_metadata SET next_retry_at=now() WHERE match_state='queued'").execute(&db).await.unwrap();
        service.cli(&["metadata","sync"]).await;
        let published: i64 = sqlx::query_scalar("SELECT count(*) FROM entity_metadata WHERE match_state='ready' AND document_key IS NOT NULL AND provider_entity_key=ANY($1)")
            .bind([later,crossing,tracks[0]].as_slice()).fetch_one(&db).await.unwrap();
        (published==3).then_some(())
    }).await;
    // Songs that were asked for by themselves wait for their next turn. The
    // album's track list then answers them.
    eventually("the album's songs", async || {
        sqlx::query("UPDATE entity_metadata SET next_retry_at=now() WHERE match_state='queued'")
            .execute(&db)
            .await
            .unwrap();
        service.cli(&["metadata", "sync"]).await;
        let bound = bindings(&db, "music", "track").await;
        ["Song 1", "Song 6", "Song 7"]
            .iter()
            .all(|song| bound.contains_key(*song))
            .then_some(())
    })
    .await;
    let submissions = metadata.index.lock().unwrap().submissions.clone();
    // Each series and the artist are asked for once. An album with a title and
    // an artist is also asked for by itself, and its songs when that finds nothing.
    let mut roots: Vec<_> = submissions
        .iter()
        .map(|row| row["evidence"]["kind"].as_str().unwrap())
        .filter(|kind| !matches!(*kind, "release_group" | "recording"))
        .collect();
    roots.sort_unstable();
    assert_eq!(roots, ["anime", "artist", "tv"]);
    assert_eq!(
        bindings(&db, "tv", "season")
            .await
            .values()
            .copied()
            .collect::<Vec<_>>(),
        [specials]
    );
    let episodes = bindings(&db, "tv", "episode").await;
    assert_eq!(
        episodes.values().copied().collect::<BTreeSet<_>>(),
        BTreeSet::from([later, handpicked])
    );
    assert_eq!(
        bindings(&db, "anime", "episode")
            .await
            .values()
            .copied()
            .collect::<Vec<_>>(),
        [crossing]
    );
    assert_eq!(
        bindings(&db, "music", "album")
            .await
            .values()
            .copied()
            .collect::<Vec<_>>(),
        [album]
    );
    // Songs 1, 6 and 7 are placed by the edition. The album's track list can
    // also take Song 4 or 5 by title, whatever their credit says. Song 2 names
    // two recordings and Song 3 another version, so both stay open.
    let actual = bindings(&db, "music", "track").await;
    for n in [1, 6, 7] {
        assert_eq!(actual.get(&format!("Song {n}")), Some(&tracks[n - 1]));
    }
    for (title, id) in &actual {
        let n = [1, 4, 5, 6, 7]
            .into_iter()
            .find(|n| *title == format!("Song {n}"));
        assert_eq!(n.map(|n| tracks[n - 1]), Some(*id), "{title}");
    }
    assert!(metadata.calls(specials, "episode") >= 2);
    assert!(editions.iter().all(|id| metadata.calls(*id, "track") >= 1));
    assert_eq!(
        service
            .json(&["metadata", "cached", &manual.to_string()])
            .await["local_edits"],
        json!({"title":"My title"})
    );

    let before = metadata.calls(specials, "episode");
    service.cli(&["metadata", "sync"]).await;
    assert_eq!(metadata.calls(specials, "episode"), before);
    File::create(tv.join("Blue Harbor - S00E01.mkv")).unwrap();
    scan(&service, "tv").await;
    service
        .cli(&["library", "configure", "tv", "--enrich", "false"])
        .await;
    service.cli(&["metadata", "sync"]).await;
    assert_eq!(metadata.calls(specials, "episode"), before);
    service
        .cli(&["library", "configure", "tv", "--enrich", "true"])
        .await;
    eventually("new special bound", async || {
        service.cli(&["metadata", "sync"]).await;
        bindings(&db, "tv", "episode")
            .await
            .values()
            .any(|id| *id == first)
            .then_some(())
    })
    .await;
    assert!(metadata.calls(anime_root, "season") >= 1);
    absolute_order(&service, &db, &metadata, anime_root, crossing).await;
    receipts(&service, &db, &metadata, artist).await;
}

async fn absolute_order(
    service: &Service,
    db: &PgPool,
    metadata: &Metadata,
    root: Uuid,
    crossing: Uuid,
) {
    let season: Uuid = sqlx::query_scalar(
        "UPDATE entity_metadata m SET season_order='absolute',next_retry_at=now()
        FROM entities s JOIN libraries l ON l.id=s.library_id
        WHERE m.entity_id=s.id AND s.kind='season' AND l.name='anime' RETURNING s.id",
    )
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query("WITH episodes AS (
        INSERT INTO entities(library_id,entity_key,kind,parent_id,title,sort_title,display_title)
        SELECT s.library_id,'absolute-'||n,'episode',s.id,'Episode '||n,'episode '||n,'Episode '||n
        FROM entities s CROSS JOIN (VALUES(13),(99)) p(n) WHERE s.id=$1 RETURNING id,entity_key
      ) INSERT INTO entity_specs(kind,id,episode_number,absolute_number)
        SELECT 'episode',id,split_part(entity_key,'-',2)::integer,split_part(entity_key,'-',2)::integer FROM episodes")
        .bind(season).execute(db).await.unwrap();
    eventually("published absolute placement", async || {
        service.cli(&["metadata", "sync"]).await;
        let resolved = bindings(db, "anime", "episode").await;
        (resolved.get("Episode 13") == Some(&crossing)).then_some(())
    })
    .await;
    assert!(
        !bindings(db, "anime", "episode")
            .await
            .contains_key("Episode 99")
    );
    assert!(metadata.calls(root, "episode") >= 1);
}

async fn receipts(service: &Service, db: &PgPool, metadata: &Metadata, entity: Uuid) {
    let receipt = Uuid::new_v4();
    metadata
        .index
        .lock()
        .unwrap()
        .pending
        .insert(entity, receipt);
    let due = || {
        sqlx::query("UPDATE entity_metadata SET next_retry_at=now() WHERE provider_entity_key=$1")
            .bind(entity)
            .execute(db)
    };
    due().await.unwrap();
    service.cli(&["metadata", "sync"]).await;
    let deferred = || {
        sqlx::query_scalar::<_, bool>("SELECT coalesce(refresh_request_key=$2 AND next_retry_at>now() AND document_key IS NOT NULL,false) FROM entity_metadata WHERE provider_entity_key=$1").bind(entity).bind(receipt).fetch_one(db)
    };
    assert!(deferred().await.unwrap());
    let reads = metadata.calls(entity, "record");
    for state in ["queued", "running"] {
        metadata
            .index
            .lock()
            .unwrap()
            .refreshes
            .insert(receipt, state.to_owned());
        due().await.unwrap();
        service.cli(&["metadata", "sync"]).await;
        assert_eq!(metadata.calls(entity, "record"), reads);
        assert!(deferred().await.unwrap());
    }
    assert_eq!(metadata.calls(receipt, "status"), 2);
    {
        let mut index = metadata.index.lock().unwrap();
        index.pending.remove(&entity);
        index.refreshes.insert(receipt, "ready".to_owned());
    }
    due().await.unwrap();
    service.cli(&["metadata", "sync"]).await;
    assert_eq!(metadata.calls(entity, "record"), reads + 1);
    let ready: bool = sqlx::query_scalar("SELECT refresh_request_key IS NULL AND next_retry_at IS NULL AND attempts=0 AND document_key IS NOT NULL FROM entity_metadata WHERE provider_entity_key=$1")
        .bind(entity).fetch_one(db).await.unwrap();
    assert!(ready);

    for state in ["missing", "failed"] {
        metadata
            .index
            .lock()
            .unwrap()
            .pending
            .insert(entity, receipt);
        due().await.unwrap();
        service.cli(&["metadata", "sync"]).await;
        assert!(deferred().await.unwrap());
        let reads = metadata.calls(entity, "record");
        metadata
            .index
            .lock()
            .unwrap()
            .refreshes
            .insert(receipt, state.to_owned());
        due().await.unwrap();
        service.cli(&["metadata", "sync"]).await;
        assert_eq!(metadata.calls(entity, "record"), reads);
        let persisted: bool = sqlx::query_scalar("SELECT next_retry_at IS NULL AND refresh_request_key IS NULL AND match_state='ready' AND last_error='request_failed' AND document_key IS NOT NULL FROM entity_metadata WHERE provider_entity_key=$1")
            .bind(entity).fetch_one(db).await.unwrap();
        assert!(persisted);
    }
    metadata
        .index
        .lock()
        .unwrap()
        .pending
        .insert(entity, receipt);
    due().await.unwrap();
    service.cli(&["metadata", "sync"]).await;
    {
        let mut index = metadata.index.lock().unwrap();
        index.pending.remove(&entity);
        index.refreshes.remove(&receipt);
    }
    due().await.unwrap();
    service.cli(&["metadata", "sync"]).await;
    let restarted: bool = sqlx::query_scalar("SELECT next_retry_at>now() AND refresh_request_key IS NULL AND document_key IS NOT NULL FROM entity_metadata WHERE provider_entity_key=$1")
        .bind(entity).fetch_one(db).await.unwrap();
    assert!(restarted);
    metadata.index.lock().unwrap().throttled.insert(entity);
    due().await.unwrap();
    service.cli(&["metadata", "sync"]).await;
    let backed_off: bool = sqlx::query_scalar("SELECT next_retry_at>now()+interval '4 minutes' AND last_error='queue_full' AND document_key IS NOT NULL FROM entity_metadata WHERE provider_entity_key=$1")
        .bind(entity).fetch_one(db).await.unwrap();
    assert!(backed_off);
    let reads = metadata.calls(entity, "record");
    service.cli(&["metadata", "sync"]).await;
    assert_eq!(metadata.calls(entity, "record"), reads);
    metadata.index.lock().unwrap().throttled.remove(&entity);
    due().await.unwrap();
    service.cli(&["metadata", "sync"]).await;
    let clear: bool = sqlx::query_scalar("SELECT next_retry_at IS NULL AND last_error IS NULL AND document_key IS NOT NULL FROM entity_metadata WHERE provider_entity_key=$1")
        .bind(entity).fetch_one(db).await.unwrap();
    assert!(clear);
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn identity_conflict_backoff_and_rescan_stability() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let cache = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut index = Catalogue::default();
    let entity = index.root("anime", "Series 761", json!({}));
    index.records.get_mut(&entity).unwrap()["record"]["ids"] =
        json!({"tmdb":"761","tvdb":"9761","tvmaze":"8761","anidb":"7761"});
    for id in ["761", "762"] {
        index.rejected.insert(id.to_owned());
        let directory = root.path().join(format!("Series {id}"));
        fs::create_dir(&directory).unwrap();
        File::create(directory.join(format!("Series {id} - S01E01.mkv"))).unwrap();
        fs::write(directory.join("tvshow.nfo"),format!("<tvshow><title>Series {id}</title><tmdbid>{id}</tmdbid><tvdbid>9{id}</tvdbid><tvmazeid>8{id}</tvmazeid><anidbid>7{id}</anidbid></tvshow>")).unwrap();
    }
    let metadata = Metadata::start(index).await;
    metadata.configure(&mut service, cache.path());
    service
        .cli(&[
            "library",
            "add",
            "identity",
            "anime",
            root.path().to_str().unwrap(),
        ])
        .await;
    service
        .cli(&["library", "configure", "identity", "--enrich", "true"])
        .await;
    scan(&service, "identity").await;
    service.cli(&["metadata", "sync"]).await;
    let waiting: i64 = sqlx::query_scalar("SELECT count(*) FROM entity_metadata WHERE match_state='queued' AND last_error='identity_conflict' AND attempts=1 AND next_retry_at>now()")
        .fetch_one(&db).await.unwrap();
    assert_eq!(waiting, 2);
    assert_eq!(service.json(&["metadata", "sync"]).await["submitted"], 0);
    metadata.index.lock().unwrap().rejected.remove("761");
    sqlx::query(
        "UPDATE entity_metadata SET next_retry_at=now() WHERE last_error='identity_conflict'",
    )
    .execute(&db)
    .await
    .unwrap();
    service.cli(&["metadata", "sync"]).await;
    assert_eq!(
        bindings(&db, "identity", "series").await,
        BTreeMap::from([("Series 761".to_owned(), entity)])
    );
    let waiting: i64 = sqlx::query_scalar("SELECT count(*) FROM entity_metadata WHERE last_error='identity_conflict' AND attempts=2 AND next_retry_at>now()")
        .fetch_one(&db).await.unwrap();
    assert_eq!(waiting, 1);
    sqlx::query("UPDATE entity_metadata SET next_retry_at=now(),attempts=6 WHERE last_error='identity_conflict'").execute(&db).await.unwrap();
    service.cli(&["metadata", "sync"]).await;
    let exhausted: i64 = sqlx::query_scalar("SELECT count(*) FROM entity_metadata WHERE last_error='identity_conflict' AND match_state='failed' AND next_retry_at IS NULL AND provider_entity_key IS NULL")
        .fetch_one(&db).await.unwrap();
    assert_eq!(exhausted, 1);
    scan(&service, "identity").await;
    assert_eq!(service.json(&["metadata", "sync"]).await["submitted"], 0);
    let submissions = metadata.index.lock().unwrap().submissions.clone();
    let conflicts: Vec<_> = submissions
        .iter()
        .filter(|row| row["evidence"]["ids"]["tmdb"] == "762")
        .collect();
    assert_eq!(conflicts.len(), 3);
    assert_eq!(
        conflicts
            .iter()
            .map(|row| row["key"].as_str().unwrap())
            .collect::<BTreeSet<_>>()
            .len(),
        3
    );
    assert!(
        conflicts
            .iter()
            .all(|row| row["evidence"] == conflicts[0]["evidence"])
    );
    let claims = &conflicts[0]["evidence"]["ids"];
    assert_eq!(claims["tvdb"], "9762");
    assert_eq!(claims["tvmaze"], "8762");
}

/// A record that is removed frees its item for the one that takes its place.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_item_whose_record_is_gone_is_looked_for_again() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let cache = tempfile::tempdir().unwrap();
    let roots = tempfile::tempdir().unwrap();
    let mut index = Catalogue::default();
    let film = index.root("movie", "The Long Tide", json!({}));
    let tv = index.root("tv", "Blue Harbor", json!({}));
    let season = index.edition("season", "Season 1", json!({"series_id":"100","number":1}));
    index.link(tv, "season", season, json!({"position":1}));
    let episode = |index: &mut Catalogue, title: &str| {
        let id = index.edition(
            "episode",
            title,
            json!({"series_id":"100","season":1,"episode":1}),
        );
        index.links.remove(&(season, "episode".to_owned()));
        index.link(season, "episode", id, json!({"position":1}));
        id
    };
    let wrong = episode(&mut index, "Trailer");
    let metadata = Metadata::start(index).await;
    metadata.configure(&mut service, cache.path());
    for (name, kind, file) in [
        ("films", "movies", "The Long Tide (2020).mkv"),
        ("shows", "tv", "Blue Harbor - S01E01.mkv"),
    ] {
        let folder = roots.path().join(name);
        fs::create_dir(&folder).unwrap();
        File::create(folder.join(file)).unwrap();
        let folder = folder.to_str().unwrap();
        service.cli(&["library", "add", name, kind, folder]).await;
        service
            .cli(&["library", "configure", name, "--enrich", "true"])
            .await;
        scan(&service, name).await;
    }
    let bound = async |kind: &str, record: Uuid| {
        eventually("the item has its record", async || {
            service.cli(&["metadata", "sync"]).await;
            let held: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM entity_metadata m JOIN entities e ON e.id=m.entity_id
                 WHERE e.kind=$1 AND m.provider_entity_key=$2 AND m.match_state='ready'
                   AND m.document_key IS NOT NULL)",
            )
            .bind(kind)
            .bind(record)
            .fetch_one(&db)
            .await
            .unwrap();
            held.then_some(())
        })
        .await;
    };
    bound("movie", film).await;
    bound("episode", wrong).await;
    let mine: Uuid = sqlx::query_scalar("SELECT id FROM entities WHERE kind='movie'")
        .fetch_one(&db)
        .await
        .unwrap();
    let edit = r#"{"title":"My title"}"#;
    service
        .cli(&["metadata", "edit", &mine.to_string(), edit])
        .await;

    // Both records are removed, and others stand in their places.
    let (again, right) = {
        let mut index = metadata.index.lock().unwrap();
        index.gone.extend([film, wrong]);
        let again = index.edition("movie", "The Long Tide", json!({}));
        index.roots.insert("movie".to_owned(), again);
        (again, episode(&mut index, "The Crossing"))
    };
    let due = async |record: Uuid| {
        sqlx::query("UPDATE entity_metadata SET next_retry_at=now() WHERE provider_entity_key=$1")
            .bind(record)
            .execute(&db)
            .await
            .unwrap()
    };
    due(film).await;
    due(wrong).await;
    bound("movie", again).await;
    bound("episode", right).await;
    let title: String = sqlx::query_scalar("SELECT display_title FROM entities WHERE id=$1")
        .bind(mine)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(title, "My title");

    // A search that still finds a removed record does not go round.
    let last = {
        let mut index = metadata.index.lock().unwrap();
        let last = index.edition("movie", "The Long Tide", json!({}));
        index.roots.insert("movie".to_owned(), last);
        index.gone.extend([again, last]);
        last
    };
    due(again).await;
    // How many runs it takes to get there depends on the speed of the computer.
    eventually("the item waits for hours", async || {
        service.cli(&["metadata", "sync"]).await;
        let waits: bool = sqlx::query_scalar(
            "SELECT match_state='queued' AND next_retry_at>now()+interval '5 hours'
             FROM entity_metadata WHERE entity_id=$1",
        )
        .bind(mine)
        .fetch_one(&db)
        .await
        .unwrap();
        waits.then_some(())
    })
    .await;
    for _ in 0..2 {
        service.cli(&["metadata", "sync"]).await;
    }
    assert_eq!(metadata.calls(last, "record"), 1);
}

/// A file matched by its number moves to the episode its sidecar states.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_stated_episode_id_beats_a_match_by_number() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let cache = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut index = Catalogue::default();
    let tv = index.root("tv", "Blue Harbor", json!({}));
    // The TVDB places of a series are read only when TVDB knows it.
    index.records.get_mut(&tv).unwrap()["record"]["ids"] = json!({"tvdb":"1"});
    let season = index.edition("season", "Season 1", json!({"series_id":"100","number":1}));
    index.link(tv, "season", season, json!({"position":1}));
    let records: Vec<_> = ["Alpha", "Beta", "Gamma"]
        .into_iter()
        .zip(1..)
        .map(|(title, number)| {
            let id = index.edition(
                "episode",
                title,
                json!({"series_id":"100","season":1,"episode":number}),
            );
            index.link(season, "episode", id, json!({"position":number}));
            id
        })
        .collect();
    // TVDB counts Beta first and Gamma second.
    for (number, record, tvdb) in [(1, records[1], "12"), (2, records[2], "13")] {
        index.link(
            tv,
            "placement",
            record,
            // As published: no source, the target by TMDb, TVDB's ID beside it.
            json!({"target":{"kind":"episode","scheme":"tmdb","value":format!("9{tvdb}")},
                "external_ids":{"tvdb":tvdb},
                "placements":[{"scheme":"tvdb","season":1,"episode":number.to_string()}]}),
        );
    }
    // Its place for a fourth episode, which its own list does not have.
    index.link(
        tv,
        "placement",
        records[0],
        json!({"target":{"kind":"episode","scheme":"tmdb","value":"914"},
            "external_ids":{"tvdb":"14"},
            "placements":[{"scheme":"tvdb","season":1,"episode":"4"}]}),
    );
    let metadata = Metadata::start(index).await;
    metadata.configure(&mut service, cache.path());
    let folder = root.path().join("Blue Harbor/Season 01");
    fs::create_dir_all(&folder).unwrap();
    for number in 1..=4 {
        File::create(folder.join(format!("Blue Harbor - S01E0{number}.mkv"))).unwrap();
    }
    service
        .cli(&[
            "library",
            "add",
            "shows",
            "tv",
            root.path().to_str().unwrap(),
        ])
        .await;
    service
        .cli(&["library", "configure", "shows", "--enrich", "true"])
        .await;
    scan(&service, "shows").await;
    let held = async || {
        sqlx::query_as::<_, (i32, String, Option<Uuid>)>(
            "SELECT t.episode_number,e.display_title,m.provider_entity_key
             FROM entity_specs t JOIN entities e ON t.kind='episode' AND e.id=t.id
             LEFT JOIN entity_metadata m ON m.entity_id=e.id ORDER BY 1",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    eventually("the files are matched by number", async || {
        service.cli(&["metadata", "sync"]).await;
        let rows = held().await;
        (rows.iter().map(|row| row.2).collect::<Vec<_>>()
            == records
                .iter()
                .copied()
                .map(Some)
                .chain([None])
                .collect::<Vec<_>>())
        .then_some(())
    })
    .await;

    // The matches came from searches, which keep their keys when they are done.
    sqlx::query("UPDATE entity_metadata SET lookup_request_key=uuidv7() WHERE match_state='ready'")
        .execute(&db)
        .await
        .unwrap();

    // The sidecars arrive: the third states an episode that nothing knows.
    for (number, title, tvdb) in [
        (1, "Beta", "12"),
        (2, "Gamma", "13"),
        (3, "Delta", "99"),
        (4, "Beta", "14"),
    ] {
        fs::write(
            folder.join(format!("Blue Harbor - S01E0{number}.nfo")),
            format!(
                "<episodedetails><title>{title}</title><season>1</season>\
                 <episode>{number}</episode><uniqueid type=\"tvdb\">{tvdb}</uniqueid></episodedetails>"
            ),
        )
        .unwrap();
    }
    scan(&service, "shows").await;
    // Nothing probes these empty files, and only inspected ones count.
    sqlx::query("UPDATE library_files SET inspection_pending=false,rescan_needed=false")
        .execute(&db)
        .await
        .unwrap();
    metadata.index.lock().unwrap().records.get_mut(&tv).unwrap()["revision"] = json!(2);
    let expected = [
        (1, "Beta".to_owned(), Some(records[1])),
        (2, "Gamma".to_owned(), Some(records[2])),
        (3, "Delta".to_owned(), None),
        // Its ID is Alpha's, its title Beta's: the two contradict each other.
        (4, "Beta".to_owned(), None),
    ];
    let mut rows = Vec::new();
    for _ in 0..40 {
        sqlx::query("UPDATE entity_metadata SET next_retry_at=now() WHERE provider_entity_key=$1")
            .bind(tv)
            .execute(&db)
            .await
            .unwrap();
        service.cli(&["metadata", "sync"]).await;
        rows = held().await;
        if rows == expected {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    type Seen = (String, String, String, Option<String>, Option<String>);
    let files: Vec<Seen> = sqlx::query_as(
        "SELECT f.path,f.class,f.status,f.last_error,
                (SELECT string_agg(d.key||'='||d.value,' ') FROM file_details d
                 WHERE d.file_id=f.id AND d.key LIKE 'nfo_%')
         FROM library_files f ORDER BY 1",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(rows, expected, "{files:#?}");
}

/// Files without an ID that have the titles of one another's numbers change
/// places together. A file whose episode another one rightly holds stays. One
/// whose ID and title both contradict its episode gives it to the file that
/// names it, and has no match then.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn titles_move_a_ring_of_files_as_a_whole() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let cache = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut index = Catalogue::default();
    let tv = index.root("tv", "Red Harbor", json!({}));
    index.records.get_mut(&tv).unwrap()["record"]["ids"] = json!({"tvdb":"1"});
    let season = index.edition("season", "Season 1", json!({"series_id":"100","number":1}));
    index.link(tv, "season", season, json!({"position":1}));
    let names = ["Alpha", "Beta", "Gamma", "Delta", "Epsilon", "Zeta", "Eta"];
    let records: Vec<_> = names
        .into_iter()
        .zip(1..)
        .map(|(title, number)| {
            let id = index.edition(
                "episode",
                title,
                json!({"series_id":"100","season":1,"episode":number}),
            );
            index.link(season, "episode", id, json!({"position":number}));
            index.link(
                tv,
                "placement",
                id,
                json!({"target":{"kind":"episode","scheme":"tmdb","value":format!("9{number}")},
                    "external_ids":{"tvdb":format!("{number}")},
                    "placements":[{"scheme":"tvdb","season":1,"episode":number.to_string()}]}),
            );
            id
        })
        .collect();
    let metadata = Metadata::start(index).await;
    metadata.configure(&mut service, cache.path());
    let folder = root.path().join("Red Harbor/Season 01");
    fs::create_dir_all(&folder).unwrap();
    for number in 1..=7 {
        File::create(folder.join(format!("Red Harbor - S01E0{number}.mkv"))).unwrap();
    }
    service
        .cli(&[
            "library",
            "add",
            "shows",
            "tv",
            root.path().to_str().unwrap(),
        ])
        .await;
    service
        .cli(&["library", "configure", "shows", "--enrich", "true"])
        .await;
    scan(&service, "shows").await;
    let held = async || {
        sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT m.provider_entity_key FROM (SELECT * FROM entity_specs WHERE kind='episode') t
             LEFT JOIN entity_metadata m ON m.entity_id=t.id ORDER BY t.episode_number",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    let by_number: Vec<_> = records.iter().copied().map(Some).collect();
    eventually("the files are matched by number", async || {
        service.cli(&["metadata", "sync"]).await;
        (held().await == by_number).then_some(())
    })
    .await;

    // The first three are a ring. The fourth has the fifth's title, and the
    // fifth is what it says. The seventh is the sixth's episode, and the sixth
    // is none that the series has.
    let other = "<uniqueid type=\"tvdb\">999</uniqueid>";
    for (number, title, id) in [
        (1, "Beta", ""),
        (2, "Gamma", ""),
        (3, "Alpha", ""),
        (4, "Epsilon", ""),
        (5, "Epsilon", ""),
        (6, "Nothing Of The Kind", other),
        (7, "Zeta", ""),
    ] {
        fs::write(
            folder.join(format!("Red Harbor - S01E0{number}.nfo")),
            format!(
                "<episodedetails><title>{title}</title><season>1</season>\
                 <episode>{number}</episode>{id}</episodedetails>"
            ),
        )
        .unwrap();
    }
    scan(&service, "shows").await;
    sqlx::query("UPDATE library_files SET inspection_pending=false,rescan_needed=false")
        .execute(&db)
        .await
        .unwrap();
    let expected = vec![
        by_number[1],
        by_number[2],
        by_number[0],
        by_number[3],
        by_number[4],
        None,
        by_number[5],
    ];
    let mut rows = Vec::new();
    for round in 0..40 {
        sqlx::query("UPDATE entity_metadata SET next_retry_at=now() WHERE provider_entity_key=$1")
            .bind(tv)
            .execute(&db)
            .await
            .unwrap();
        service.cli(&["metadata", "sync"]).await;
        rows = held().await;
        if rows == expected && round > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    assert_eq!(rows, expected);
    // Another scan does not turn it back.
    scan(&service, "shows").await;
    service.cli(&["metadata", "sync"]).await;
    assert_eq!(held().await, expected);
}

/// A show whose own sidecar disagrees with its folder marks every file. The
/// episode ID still binds the file whose place in this show it is, and no
/// other, and a match made by hand stays.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_episode_id_binds_under_a_show_whose_year_disagrees() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let cache = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut index = Catalogue::default();
    let tv = index.root("tv", "Red Harbor", json!({}));
    index.records.get_mut(&tv).unwrap()["record"]["ids"] = json!({"tvdb":"1"});
    let season = index.edition("season", "Season 1", json!({"series_id":"100","number":1}));
    index.link(tv, "season", season, json!({"position":1}));
    // TVDB places all of them; the season lists only the first three.
    let records: Vec<_> = [
        ("Alpha", 1),
        ("Beta", 2),
        ("Gamma", 3),
        ("Delta", 4),
        ("Eta", 7),
    ]
    .into_iter()
    .map(|(title, number)| {
        let id = index.edition(
            "episode",
            title,
            json!({"series_id":"100","season":1,"episode":number}),
        );
        if number <= 3 {
            index.link(season, "episode", id, json!({"position":number}));
        }
        index.link(
            tv,
            "placement",
            id,
            json!({"target":{"kind":"episode","scheme":"tmdb","value":format!("9{number}")},
                "external_ids":{"tvdb":format!("{number}")},
                "placements":[{"scheme":"tvdb","season":1,"episode":number.to_string()}]}),
        );
        id
    })
    .collect();
    let metadata = Metadata::start(index).await;
    metadata.configure(&mut service, cache.path());
    let show = root.path().join("Red Harbor (1992)");
    let folder = show.join("Season 01");
    fs::create_dir_all(&folder).unwrap();
    fs::write(
        show.join("tvshow.nfo"),
        "<tvshow><title>Red Harbor</title><year>1993</year></tvshow>",
    )
    .unwrap();
    for number in 1..=6 {
        File::create(folder.join(format!("Red Harbor - S01E0{number}.mkv"))).unwrap();
    }
    service
        .cli(&[
            "library",
            "add",
            "shows",
            "tv",
            root.path().to_str().unwrap(),
        ])
        .await;
    service
        .cli(&["library", "configure", "shows", "--enrich", "true"])
        .await;
    scan(&service, "shows").await;
    let held = async || {
        sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT m.provider_entity_key FROM (SELECT * FROM entity_specs WHERE kind='episode') t
             LEFT JOIN entity_metadata m ON m.entity_id=t.id ORDER BY t.episode_number",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    let [alpha, beta, gamma, delta, _] = records[..] else {
        unreachable!()
    };
    let by_number = vec![Some(alpha), Some(beta), Some(gamma), None, None, None];
    eventually("the first three are matched by number", async || {
        service.cli(&["metadata", "sync"]).await;
        (held().await == by_number).then_some(())
    })
    .await;
    // The second is matched by hand to the third record.
    sqlx::query(
        "UPDATE entity_metadata SET provider_entity_key=$1,review_choice_key='by hand'
         WHERE entity_id=(SELECT id FROM entity_specs WHERE kind='episode' AND episode_number=2)",
    )
    .bind(gamma)
    .execute(&db)
    .await
    .unwrap();
    // The fourth states its own ID, the fifth that of another place and the
    // sixth that of another show.
    for (number, id) in [(1, 1), (2, 2), (4, 4), (5, 7), (6, 999)] {
        fs::write(
            folder.join(format!("Red Harbor - S01E0{number}.nfo")),
            format!(
                "<episodedetails><title>Special {number}</title><season>1</season>\
                 <episode>{number}</episode>\
                 <uniqueid type=\"tvdb\">{id}</uniqueid></episodedetails>"
            ),
        )
        .unwrap();
    }
    scan(&service, "shows").await;
    sqlx::query("UPDATE library_files SET inspection_pending=false,rescan_needed=false")
        .execute(&db)
        .await
        .unwrap();
    let marked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM library_files WHERE class='primary' AND last_error='sidecar_conflict'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(marked, 6, "the show's sidecar marks every file");
    let expected = vec![
        Some(alpha),
        Some(gamma),
        Some(gamma),
        Some(delta),
        None,
        None,
    ];
    let mut rows = Vec::new();
    for round in 0..40 {
        sqlx::query("UPDATE entity_metadata SET next_retry_at=now() WHERE provider_entity_key=$1")
            .bind(tv)
            .execute(&db)
            .await
            .unwrap();
        service.cli(&["metadata", "sync"]).await;
        rows = held().await;
        if rows == expected && round > 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    assert_eq!(rows, expected);
}

/// TMDB counts a place of its own. The ID that the file's NFO states says
/// which episode the file is, where it names the record.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_episode_id_outweighs_a_tmdb_slot() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let cache = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut index = Catalogue::default();
    let tv = index.root("tv", "Red Harbor", json!({}));
    index.records.get_mut(&tv).unwrap()["record"]["ids"] = json!({"tmdb":"777"});
    let season = index.edition("season", "Season 1", json!({"series_id":"100","number":1}));
    index.link(tv, "season", season, json!({"position":1}));
    for (title, number) in [
        "Alpha",
        "Beta",
        "Gamma",
        "Delta",
        "Echo (1)",
        "Foxtrot Harbor",
    ]
    .into_iter()
    .zip(1..)
    {
        let id = index.edition(
            "episode",
            title,
            json!({"series_id":"100","season":1,"episode":number}),
        );
        // All but the first are counted two places further by TMDB.
        let slot = if number == 1 { 1 } else { number + 2 };
        index.records.get_mut(&id).unwrap()["record"]["ids"] =
            json!({"tvdb":format!("2{number}"),"tmdb_order":format!("777/1/{slot}")});
        index.link(season, "episode", id, json!({"position":number}));
        // As the real service answers: a show has places, not episodes.
        index.link(tv, "placement", id, json!({}));
    }
    // A special without a number: only its season lists it.
    let unplaced = index.edition(
        "episode",
        "Golf Unplaced",
        json!({"series_id":"100","season":1,"episode":40}),
    );
    index.link(season, "episode", unplaced, json!({"position":40}));
    let metadata = Metadata::start(index).await;
    metadata.configure(&mut service, cache.path());
    let folder = root.path().join("Red Harbor/Season 01");
    fs::create_dir_all(&folder).unwrap();
    for number in 1..=6 {
        File::create(folder.join(format!("Red Harbor - S01E0{number}.mkv"))).unwrap();
    }
    // The show's own TMDB ID, which the slot of an episode is made from.
    fs::write(
        root.path().join("Red Harbor/tvshow.nfo"),
        "<tvshow><title>Red Harbor</title><uniqueid type=\"tmdb\">777</uniqueid></tvshow>",
    )
    .unwrap();
    // The second states its own ID, the third that of another record, the
    // fourth has no NFO.
    // The fifth and sixth state their own IDs. The title of the fifth is its
    // own, that of the sixth is another episode's, so its ID was given by
    // position.
    for (number, id, title) in [(2, 22, ""), (3, 99, ""), (5, 99, ""), (6, 99, "")] {
        fs::write(
            folder.join(format!("Red Harbor - S01E0{number}.nfo")),
            format!(
                "<episodedetails><title>{title}</title><season>1</season>\
                 <episode>{number}</episode>\
                 <uniqueid type=\"tvdb\">{id}</uniqueid></episodedetails>"
            ),
        )
        .unwrap();
    }
    service
        .cli(&[
            "library",
            "add",
            "shows",
            "tv",
            root.path().to_str().unwrap(),
        ])
        .await;
    service
        .cli(&["library", "configure", "shows", "--enrich", "true"])
        .await;
    scan(&service, "shows").await;
    let episodes = async || {
        sqlx::query_as::<_, (i32, Option<String>, bool)>(
            "SELECT t.episode_number,m.last_error,m.document_key IS NOT NULL
             FROM entity_specs t JOIN entity_metadata m ON t.kind='episode' AND m.entity_id=t.id ORDER BY 1",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    let refused = Some("binding_conflict".to_owned());
    let expected = vec![
        (1, None, true),
        (2, None, true),
        (3, refused.clone(), false),
        (4, refused.clone(), false),
        (5, refused.clone(), false),
        (6, refused.clone(), false),
    ];
    for _ in 0..60 {
        service.cli(&["metadata", "sync"]).await;
        if episodes().await == expected {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    assert_eq!(episodes().await, expected);

    // Their own IDs and titles arrive, and they are read again. The fifth's
    // title is its own, with its part. The others name another episode, a
    // placed one and one that only the season lists, so their IDs were given
    // by position: they stay refused.
    for (number, id, title) in [
        (4, 24, "Alpha"),
        (5, 25, "Echo: Part 1"),
        (6, 26, "Golf Unplaced"),
    ] {
        fs::write(
            folder.join(format!("Red Harbor - S01E0{number}.nfo")),
            format!(
                "<episodedetails><title>{title}</title><season>1</season>\
                 <episode>{number}</episode>\
                 <uniqueid type=\"tvdb\">{id}</uniqueid></episodedetails>"
            ),
        )
        .unwrap();
    }
    scan(&service, "shows").await;
    sqlx::query(
        "UPDATE entity_metadata m SET next_retry_at=now(),attempts=0 FROM entity_specs t
         WHERE t.kind='episode' AND t.id=m.entity_id AND t.episode_number IN (4,5,6)",
    )
    .execute(&db)
    .await
    .unwrap();
    let after = vec![
        (1, None, true),
        (2, None, true),
        (3, refused.clone(), false),
        (4, refused.clone(), false),
        (5, None, true),
        (6, refused, false),
    ];
    for _ in 0..60 {
        service.cli(&["metadata", "sync"]).await;
        if episodes().await == after {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    assert_eq!(episodes().await, after);
}

/// A refused episode gets one more try each time its season or its show is
/// read. Its own failure reads neither.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_refused_episode_is_tried_again_when_its_parent_is_read() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let cache = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut index = Catalogue::default();
    let tv = index.root("tv", "Red Harbor", json!({}));
    let season = index.edition("season", "Season 1", json!({"series_id":"100","number":1}));
    index.link(tv, "season", season, json!({"position":1}));
    index.records.get_mut(&tv).unwrap()["record"]["ids"] = json!({"tmdb":"777"});
    for (title, number) in ["Alpha", "Beta"].into_iter().zip(1..) {
        let id = index.edition(
            "episode",
            title,
            json!({"series_id":"100","season":1,"episode":number}),
        );
        // TMDB counts the second one two places further.
        let slot = if number == 1 { 1 } else { 4 };
        index.records.get_mut(&id).unwrap()["record"]["ids"] =
            json!({"tvdb":format!("2{number}"),"tmdb_order":format!("777/1/{slot}")});
        index.link(season, "episode", id, json!({"position":number}));
    }
    let metadata = Metadata::start(index).await;
    metadata.configure(&mut service, cache.path());
    let folder = root.path().join("Red Harbor/Season 01");
    fs::create_dir_all(&folder).unwrap();
    for number in 1..=2 {
        File::create(folder.join(format!("Red Harbor - S01E0{number}.mkv"))).unwrap();
    }
    fs::write(
        root.path().join("Red Harbor/tvshow.nfo"),
        "<tvshow><title>Red Harbor</title><uniqueid type=\"tmdb\">777</uniqueid></tvshow>",
    )
    .unwrap();
    service
        .cli(&[
            "library",
            "add",
            "shows",
            "tv",
            root.path().to_str().unwrap(),
        ])
        .await;
    service
        .cli(&["library", "configure", "shows", "--enrich", "true"])
        .await;
    scan(&service, "shows").await;
    let second = async || {
        sqlx::query_as::<_, (Option<String>, bool, bool)>(
            "SELECT m.last_error,m.document_key IS NULL,m.next_retry_at IS NULL
             FROM entity_specs t JOIN entity_metadata m ON t.kind='episode' AND m.entity_id=t.id
             WHERE t.episode_number=2",
        )
        .fetch_optional(&db)
        .await
        .unwrap()
    };
    let refused = Some((Some("binding_conflict".to_owned()), true, true));
    eventually("the second episode is refused", async || {
        service.cli(&["metadata", "sync"]).await;
        (second().await == refused).then_some(())
    })
    .await;
    // Every try that ends in a refusal is counted.
    for statement in [
        "CREATE TABLE tries(at timestamptz DEFAULT now())",
        "CREATE FUNCTION tried() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           IF NEW.last_error='binding_conflict' AND NEW.next_retry_at IS NULL
              AND OLD.next_retry_at IS NOT NULL THEN INSERT INTO tries DEFAULT VALUES; END IF;
           RETURN NEW; END $$",
        "CREATE TRIGGER tried AFTER UPDATE ON entity_metadata
           FOR EACH ROW EXECUTE FUNCTION tried()",
    ] {
        sqlx::query(statement).execute(&db).await.unwrap();
    }
    // First a reading of the show, then one of the season.
    for (read, expected) in [(tv, 1_i64), (season, 2)] {
        sqlx::query("UPDATE entity_metadata SET next_retry_at=now() WHERE provider_entity_key=$1")
            .bind(read)
            .execute(&db)
            .await
            .unwrap();
        for _ in 0..12 {
            service.cli(&["metadata", "sync"]).await;
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        let tries: i64 = sqlx::query_scalar("SELECT count(*) FROM tries")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!((tries, second().await), (expected, refused.clone()));
    }
    // The reason goes away: the file now states the ID of its record.
    fs::write(
        folder.join("Red Harbor - S01E02.nfo"),
        "<episodedetails><season>1</season><episode>2</episode>\
         <uniqueid type=\"tvdb\">22</uniqueid></episodedetails>",
    )
    .unwrap();
    scan(&service, "shows").await;
    sqlx::query("UPDATE entity_metadata SET next_retry_at=now() WHERE provider_entity_key=$1")
        .bind(season)
        .execute(&db)
        .await
        .unwrap();
    eventually("the second episode gets its details", async || {
        service.cli(&["metadata", "sync"]).await;
        (second().await == Some((None, false, true))).then_some(())
    })
    .await;
}
