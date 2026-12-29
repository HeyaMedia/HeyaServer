//! What a person typed into an item stays, for every kind: through a scan that
//! writes the item anew, a changed reading of its file, a refresh of its record
//! and another match. One test for each kind.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{Catalogue, Metadata, music, scan};
use crate::support::eventually;

use super::super::{Postgres, Service};

/// The key that holds a field in the item's details.
fn detail_key(name: &str) -> Option<&str> {
    match name {
        "genres" => Some("genre"),
        "keywords" => Some("keyword"),
        "original_language" => Some("language"),
        "tagline" | "content_rating" | "original_title" | "label" => Some(name),
        _ => None,
    }
}

/// The values that lists, search and pages read, not the saved edits: only
/// those that the kind has a field for. An overview is read from the edit.
async fn stored(db: &PgPool, id: Uuid, fields: &[String]) -> Value {
    let row: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object('title',e.display_title,'sort_title',e.sort_title,
             'year',e.year,'release_date',e.release_date,'album_type',a.release_type,
             'details',(SELECT jsonb_agg(jsonb_build_array(d.key,d.value) ORDER BY d.key,d.ordinal)
                 FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=e.id))
         FROM entities e LEFT JOIN entity_specs a ON a.kind='album' AND a.id=e.id WHERE e.id=$1",
    )
    .bind(id)
    .fetch_one(db)
    .await
    .unwrap();
    fields
        .iter()
        .filter_map(|name| {
            let value = match detail_key(name) {
                Some(key) => row["details"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|pair| pair[0] == *key)
                    .map(|pair| pair[1].clone())
                    .collect(),
                None if name == "overview" => return None,
                None => row[name.as_str()].clone(),
            };
            Some((name.clone(), value))
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn typed(name: &str) -> Value {
    match name {
        "title" => json!("Hand Title"),
        "sort_title" => json!("hand order"),
        "original_title" => json!("Hand Original"),
        "original_language" => json!("da"),
        "year" => json!(1987),
        "release_date" => json!("1987-05-04"),
        "overview" => json!("Hand overview"),
        "tagline" => json!("Hand line"),
        "content_rating" => json!("15"),
        "genres" => json!(["Hand Genre"]),
        "keywords" => json!(["hand word"]),
        "album_type" => json!("EP"),
        "label" => json!("Hand Label"),
        other => panic!("a field without a test value: {other}"),
    }
}

/// One video or music library with a published hierarchy, and the item of
/// `kind` in it.
/// A film with its record at the service, published.
struct Film {
    _pg: Postgres,
    _cache: tempfile::TempDir,
    _roots: tempfile::TempDir,
    db: PgPool,
    service: Service,
    metadata: Metadata,
    owner: Value,
    record: Uuid,
    id: Uuid,
}

impl Film {
    async fn published(index: Catalogue, record: Uuid) -> Self {
        let pg = Postgres::start().await;
        let (url, db) = pg.database("backend").await;
        let mut service = Service::new(url);
        let cache = tempfile::tempdir().unwrap();
        let roots = tempfile::tempdir().unwrap();
        let root = roots.path().canonicalize().unwrap();
        let metadata = Metadata::start(index).await;
        metadata.configure(&mut service, cache.path());
        service.setting("HEYA_LIBRARY_ROOTS", root.to_str().unwrap());
        service.cli(&["migrate"]).await;
        let owner = service.create_account("owner", true).await;
        let folder = root.join("movies");
        fs::create_dir_all(&folder).unwrap();
        fs::File::create(folder.join("Quiet Film (2020).mkv")).unwrap();
        let path = folder.to_str().unwrap();
        service
            .cli(&["library", "add", "movies", "movies", path])
            .await;
        service
            .cli(&["library", "configure", "movies", "--enrich", "true"])
            .await;
        scan(&service, "movies").await;
        let id: Uuid = eventually("the film is published", async || {
            service.cli(&["metadata", "sync"]).await;
            sqlx::query_scalar(
                "SELECT entity_id FROM entity_metadata WHERE provider_entity_key=$1
                     AND document_key IS NOT NULL",
            )
            .bind(record)
            .fetch_optional(&db)
            .await
            .unwrap()
        })
        .await;
        Self {
            _pg: pg,
            _cache: cache,
            _roots: roots,
            db,
            service,
            metadata,
            owner,
            record,
            id,
        }
    }

    /// Change the record at the service, ask for it again and wait until the
    /// item has it.
    async fn refresh(
        &self,
        api: &crate::support::Api<'_>,
        revision: i64,
        change: impl FnOnce(&mut Catalogue),
    ) {
        {
            let mut index = self.metadata.index.lock().unwrap();
            change(&mut index);
            let edition = index.records.get_mut(&self.record).unwrap();
            edition["revision"] = json!(revision);
            edition["record"]["overview"] = json!(format!("Revision {revision}"));
        }
        let route = format!("/v1/admin/metadata/{}/refresh", self.id);
        api.request(Method::POST, &route, None, 202).await;
        eventually("refreshed", async || {
            self.service.cli(&["metadata", "sync"]).await;
            let overview: Option<String> = sqlx::query_scalar(
                "SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id=$1 AND key='overview'",
            )
            .bind(self.id)
            .fetch_optional(&self.db)
            .await
            .unwrap();
            (overview == Some(format!("Revision {revision}"))).then_some(())
        })
        .await;
    }
}

/// The trigger that spells genres deletes rows of the item while a refresh
/// writes them, which no statement that deletes rows itself may meet.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_genre_that_changes_its_spelling_survives_refreshes() {
    let mut index = Catalogue::default();
    let film = index.root("movie", "Quiet Film", json!({}));
    index.records.get_mut(&film).unwrap()["record"]["genres"] = json!(["Served;Again"]);
    let film = Film::published(index, film).await;
    let genres = async || {
        sqlx::query_scalar::<_, String>(
            "SELECT coalesce(string_agg(value,',' ORDER BY ordinal),'') FROM entity_fields
             WHERE field_type='detail' AND key='genre'",
        )
        .fetch_one(&film.db)
        .await
        .unwrap()
    };
    assert_eq!(genres().await, "Served,Again");
    let server = film.service.start("serve").await;
    let api = crate::support::Api::login(&film.service, &server, &film.owner).await;
    for (revision, sent) in [(2, "served;More"), (3, "SERVED;More")] {
        film.refresh(&api, revision, |index| {
            index.records.get_mut(&film.record).unwrap()["record"]["genres"] = json!([sent]);
        })
        .await;
        let genres = genres().await;
        assert!(
            genres.ends_with("More") && genres.matches(',').count() == 1,
            "{genres}"
        );
    }
}

/// A refresh writes the credits that changed, and nothing when none did.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn refreshes_keep_the_cast_of_the_record() {
    let mut index = Catalogue::default();
    let film = index.root("movie", "Quiet Film", json!({}));
    let [anna, ben, cleo, dora, emil] = ["Anna", "Ben", "Cleo", "Dora", "Emil"]
        .map(|name| index.edition("person", name, json!({})));
    let cast = |index: &mut Catalogue, people: &[(Uuid, &str)]| {
        index.links.remove(&(film, "cast".to_owned()));
        for (position, &(person, part)) in people.iter().enumerate() {
            let data = json!({"position":position + 1,"character":part});
            index.link(film, "cast", person, data);
        }
        index.records.get_mut(&film).unwrap()["record"]["counts"] =
            json!({"cast":people.len(),"crew":1});
    };
    cast(
        &mut index,
        &[(anna, "Host"), (ben, "Guest"), (cleo, "Cook")],
    );
    index.link(film, "crew", dora, json!({"role":"Director"}));
    let film = Film::published(index, film).await;
    let credits = async || {
        sqlx::query_as::<_, (String, String)>(
            "SELECT string_agg(p.name||' '||coalesce(c.character,c.job,''),', '
                 ORDER BY c.role,c.ordinal), string_agg(c.xmin::text,',' ORDER BY c.role,c.ordinal)
             FROM item_credits c JOIN people p ON c.credit_type='person' AND p.id=c.person_id",
        )
        .fetch_one(&film.db)
        .await
        .unwrap()
    };
    let first = credits().await;
    assert_eq!(first.0, "Anna Host, Ben Guest, Cleo Cook, Dora Director");
    let server = film.service.start("serve").await;
    let api = crate::support::Api::login(&film.service, &server, &film.owner).await;
    film.refresh(&api, 2, |_| {}).await;
    assert_eq!(credits().await, first, "the same cast is not written again");
    // Ben leaves, Emil is new, Cleo comes first and Anna has a new name.
    film.refresh(&api, 3, |index| {
        cast(index, &[(cleo, "Cook"), (anna, "Host"), (emil, "Driver")]);
        let links = index.links.get_mut(&(film.record, "cast".to_owned()));
        links.unwrap()[1]["title"] = json!("Anne");
    })
    .await;
    assert_eq!(
        credits().await.0,
        "Cleo Cook, Anne Host, Emil Driver, Dora Director"
    );
    let people: i64 =
        sqlx::query_scalar("SELECT count(*) FROM people WHERE name IN ('Anna','Anne')")
            .fetch_one(&film.db)
            .await
            .unwrap();
    assert_eq!(people, 1, "a renamed person stays one person");
}

async fn proof(kind: &str) {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let cache = tempfile::tempdir().unwrap();
    let roots = tempfile::tempdir().unwrap();
    let root = roots.path().canonicalize().unwrap();
    let mut index = Catalogue::default();
    let (library, record, other, files): (&str, Uuid, Uuid, Vec<PathBuf>) = match kind {
        "movie" => {
            let film = index.root("movie", "Quiet Film", json!({}));
            let other = index.edition("movie", "Loud Film", json!({}));
            (
                "movies",
                film,
                other,
                vec!["movies/Quiet Film (2020).mkv".into()],
            )
        }
        "series" | "season" | "episode" => {
            let series = index.root("tv", "Blue Harbor", json!({}));
            let season = index.edition("season", "Season 1", json!({"series_id":"100","number":1}));
            let episode = index.edition(
                "episode",
                "The Quay",
                json!({"series_id":"100","season":1,"episode":1}),
            );
            index.link(series, "season", season, json!({"position":1}));
            index.link(season, "episode", episode, json!({"position":1}));
            let (record, other) = match kind {
                "series" => (series, index.edition("tv", "Red Harbor", json!({}))),
                "season" => (
                    season,
                    index.edition(
                        "season",
                        "Other Season",
                        json!({"series_id":"100","number":1}),
                    ),
                ),
                _ => (
                    episode,
                    index.edition(
                        "episode",
                        "The Pier",
                        json!({"series_id":"100","season":1,"episode":1}),
                    ),
                ),
            };
            (
                "tv",
                record,
                other,
                vec!["tv/Blue Harbor - S01E01.mkv".into()],
            )
        }
        _ => {
            let (artist, album, _, tracks) = music(&mut index);
            // The service also knows the album by its title.
            if kind == "album" {
                index.roots.insert("release_group".into(), album);
            }
            let (record, other) = match kind {
                "artist" => (artist, index.edition("artist", "Alex Trio", json!({}))),
                "album" => (
                    album,
                    index.edition("release_group", "Inland", json!({"secondary_types":[]})),
                ),
                _ => (
                    tracks[0],
                    index.edition("recording", "Song 1 Again", json!({"isrcs":[]})),
                ),
            };
            let files = (1..=7)
                .map(|n| {
                    format!("music/Alex Duo/2024 - Offshore/Disc 2/{n:02} - Song {n}.flac").into()
                })
                .collect();
            ("music", record, other, files)
        }
    };
    for id in [record, other] {
        let record = &mut index.records.get_mut(&id).unwrap()["record"];
        record["overview"] = json!("From the service");
        record["genres"] = json!(["Served"]);
        // Music keeps the fixture's own dates, which its folder names.
        if !matches!(kind, "artist" | "album" | "track") {
            record["date"] = json!("2020-02-03");
        }
    }
    let metadata = Metadata::start(index).await;
    metadata.configure(&mut service, cache.path());
    service.setting("HEYA_LIBRARY_ROOTS", root.to_str().unwrap());
    service.cli(&["migrate"]).await;
    let owner = service.create_account("owner", true).await;
    service.cli(&["metadata", "sync"]).await;
    let files: Vec<PathBuf> = files.iter().map(|file| root.join(file)).collect();
    for file in &files {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::File::create(file).unwrap();
    }
    let folder = root.join(library);
    service
        .cli(&["library", "add", library, library, folder.to_str().unwrap()])
        .await;
    service
        .cli(&["library", "configure", library, "--enrich", "true"])
        .await;
    scan(&service, library).await;
    let id: Uuid = eventually("the item is published", async || {
        service.cli(&["metadata", "sync"]).await;
        sqlx::query_scalar(
            "SELECT m.entity_id FROM entity_metadata m JOIN entities e ON e.id=m.entity_id
             WHERE m.provider_entity_key=$1 AND m.match_state='ready' AND e.kind=$2
                 AND m.document_key IS NOT NULL",
        )
        .bind(record)
        .bind(kind)
        .fetch_optional(&db)
        .await
        .unwrap()
    })
    .await;

    let server = service.start("serve").await;
    let api = crate::support::Api::login(&service, &server, &owner).await;
    let fields = format!("/v1/admin/metadata/{id}/fields");
    let read = api.request(Method::GET, &fields, None, 200).await;
    let edit: serde_json::Map<String, Value> = read["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|field| {
            let name = field["name"].as_str().unwrap();
            (name.to_owned(), typed(name))
        })
        .collect();
    let names: Vec<String> = edit.keys().cloned().collect();
    api.request(Method::PATCH, &fields, Some(&json!({"fields":edit})), 200)
        .await;
    let before = stored(&db, id, &names).await;
    let kept = async |stage: &str| {
        assert_eq!(
            stored(&db, id, &names).await,
            before,
            "{kind} after {stage}"
        );
        let read = api.request(Method::GET, &fields, None, 200).await;
        for field in read["fields"].as_array().unwrap() {
            let name = field["name"].as_str().unwrap();
            assert_eq!(field["value"], typed(name), "{kind} {name} after {stage}");
        }
        read
    };
    kept("the edit").await;

    // The scan writes the item anew from its files.
    let touch = || {
        for file in &files {
            let mut file = OpenOptions::new().append(true).open(file).unwrap();
            file.write_all(b"more").unwrap();
        }
    };
    let mark = || {
        sqlx::query("UPDATE entities SET title='not scanned' WHERE id=$1")
            .bind(id)
            .execute(&db)
    };
    let scanned = async || {
        let title: String = sqlx::query_scalar("SELECT title FROM entities WHERE id=$1")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_ne!(title, "not scanned", "the scan did not reach the {kind}");
    };
    mark().await.unwrap();
    touch();
    scan(&service, library).await;
    scanned().await;
    kept("a scan").await;

    // Changed tags or names: the item is looked up again from what the file says.
    sqlx::query("UPDATE entity_metadata SET evidence_fingerprint='stale' WHERE entity_id=$1")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    touch();
    scan(&service, library).await;
    kept("a changed reading").await;
    eventually("published again", async || {
        service.cli(&["metadata", "sync"]).await;
        sqlx::query_scalar::<_, Uuid>(
            "SELECT entity_id FROM entity_metadata WHERE entity_id=$1 AND match_state='ready'
                 AND document_key IS NOT NULL",
        )
        .bind(id)
        .fetch_optional(&db)
        .await
        .unwrap()
    })
    .await;
    kept("the lookup of a changed reading").await;

    // The record changed at the service.
    let bound: Uuid =
        sqlx::query_scalar("SELECT provider_entity_key FROM entity_metadata WHERE entity_id=$1")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
    {
        let mut index = metadata.index.lock().unwrap();
        let edition = index.records.get_mut(&bound).unwrap();
        edition["revision"] = json!(2);
        edition["record"]["overview"] = json!("Rewritten by the service");
        edition["record"]["genres"] = json!(["Served Again"]);
        edition["record"]["date"] = json!("2021-06-07");
    }
    api.request(
        Method::POST,
        &format!("/v1/admin/metadata/{id}/refresh"),
        None,
        202,
    )
    .await;
    let overview_reset = |read: &Value| {
        read["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|field| field["name"] == "overview")
            .map(|field| field["reset_value"].clone())
    };
    eventually("refreshed", async || {
        service.cli(&["metadata", "sync"]).await;
        let read = api.request(Method::GET, &fields, None, 200).await;
        overview_reset(&read)
            .is_none_or(|value| value == "Rewritten by the service")
            .then_some(())
    })
    .await;
    kept("a refresh").await;

    // A person chooses another record.
    let review = format!("/v1/admin/metadata/{id}/review");
    let current = api.request(Method::GET, &review, None, 200).await;
    api.request(
        Method::POST,
        &review,
        Some(
            &json!({"library_id":read["library_id"],"version":current["version"],
            "action":"match","entity_id":other}),
        ),
        204,
    )
    .await;
    eventually("matched with the other record", async || {
        service.cli(&["metadata", "sync"]).await;
        sqlx::query_scalar::<_, Uuid>(
            "SELECT entity_id FROM entity_metadata WHERE entity_id=$1 AND match_state='ready'
                 AND provider_entity_key=$2 AND document_key IS NOT NULL",
        )
        .bind(id)
        .bind(other)
        .fetch_optional(&db)
        .await
        .unwrap()
    })
    .await;
    kept("another match").await;
}

macro_rules! proofs {
    ($($name:ident: $kind:literal),+) => {$(
        #[tokio::test]
        #[ignore = "requires Docker and disposable PostgreSQL"]
        async fn $name() {
            proof($kind).await;
        }
    )+};
}

proofs!(
    film_edits_survive: "movie",
    series_edits_survive: "series",
    season_edits_survive: "season",
    episode_edits_survive: "episode",
    artist_edits_survive: "artist",
    album_edits_survive: "album",
    song_edits_survive: "track"
);
