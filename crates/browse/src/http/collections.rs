//! A film collection against an account's libraries: what it holds, what is
//! watched and which films of the provider's collection it lacks.
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use chrono::{Datelike, NaiveDate, Utc};
use heya_metadata_client::{
    Client, Error, Read,
    api::{LinkQuery, model::Link},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    ApiError, Problem, choose_artwork,
    client::{
        PreviewQuery, Session, hidden, protected, remote_poster, remote_poster_query,
        remote_poster_source,
    },
    openapi::{media_types, request_header, response_header},
    slot_address,
};
use crate::rights::Named;

mod orders;

/// The time that one request may spend on the metadata service.
const DEADLINE: Duration = Duration::from_secs(5);
const FRESH: Duration = Duration::from_secs(3600);
const CACHED: usize = 128;
/// A matched film names its collection. A few cover a film with a stale record.
const SEEDS: usize = 3;
const PAGES: usize = 5;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/collections/{key}/missing",
            get_with(missing, |op| {
                protected(op)
                    .id("missingCollectionFilms")
                    .tag("Library")
                    .summary(
                        "Read how much of a film collection this account has and watched, and the films it lacks",
                    )
                    .response::<200, Json<Missing>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/collections/{key}/orders",
            get_with(orders::orders, |op| {
                protected(op)
                    .id("collectionOrders")
                    .tag("Library")
                    .summary(
                        "Read the orders in which to watch a collection, across all libraries of this account",
                    )
                    .response::<200, Json<orders::Orders>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/collections/{key}/missing/{tmdb_id}/poster",
            get_with(poster, |op| {
                request_header(op, "If-None-Match", "Entity tag from an earlier preview.")
                    .with(protected)
                    .id("missingFilmPoster")
                    .tag("Library")
                    .summary("Read the poster of a collection film that is not in the library")
                    .response_with::<200, Bytes, _>(|r| {
                        response_header(r, "ETag", "Entity tag for the returned preview.")
                            .with(|r| media_types(r, &["image/webp"]))
                            .description("Sized WebP image")
                    })
                    .response_with::<304, (), _>(|r| {
                        response_header(r, "ETag", "Entity tag for the matching preview.")
                            .description("The preview matches If-None-Match")
                    })
                    .response::<404, Json<Problem>>()
            }),
        )
}

#[derive(Deserialize, JsonSchema)]
struct Key {
    /// The collection ID that browsing returns.
    key: String,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "MissingFilmsState")]
enum Availability {
    Ready,
    /// The metadata service is fetching the collection. Ask again.
    Pending,
    Unavailable,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "MissingFilms")]
struct Missing {
    state: Availability,
    overview: Option<String>,
    /// Paths of the collection's own pictures. Null without one, and for an
    /// account whose age limit keeps back a film of the collection.
    poster: Option<String>,
    backdrop: Option<String>,
    /// All films of the collection, including those in the library. Zero while
    /// the state is not `ready`.
    total: usize,
    /// The films of the collection that are in the account's libraries, each
    /// counted once.
    owned: usize,
    /// The films in the libraries that this account has finished.
    watched: usize,
    /// The first film in release order that is in the libraries and not finished.
    next: Option<NextFilm>,
    /// The films that are not in the library, oldest first. Undated films are last.
    parts: Vec<Part>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "NextCollectionFilm")]
struct NextFilm {
    item_id: Uuid,
    title: String,
    date: Option<NaiveDate>,
    year: Option<i32>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "MissingFilm")]
struct Part {
    title: String,
    date: Option<NaiveDate>,
    year: Option<i32>,
    tmdb_id: u64,
    /// The release date is today or earlier.
    released: bool,
    /// Path of the poster preview.
    image: Option<String>,
}

/// What the metadata service knows. It is the same for every account.
struct Collection {
    overview: Option<String>,
    /// Where the provider keeps the pictures. Clients never see it.
    poster: Option<String>,
    backdrop: Option<String>,
    films: Vec<Film>,
}

struct Film {
    tmdb: u64,
    entity: Option<Uuid>,
    title: String,
    date: Option<NaiveDate>,
    /// Where the provider keeps the poster. Clients never see it.
    poster: Option<String>,
}

enum Fetched {
    Ready(Collection),
    Pending,
    Unknown,
}

type Cache = HashMap<(String, Option<String>), (Instant, Arc<Collection>)>;

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

fn cached(key: &(String, Option<String>)) -> Option<Arc<Collection>> {
    let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let (read, collection) = cache.get(key)?;
    (read.elapsed() < FRESH).then(|| collection.clone())
}

/// The last answer, also after it is due to be read again. A poster request
/// follows the list that named it.
fn held(key: &(String, Option<String>)) -> Option<Arc<Collection>> {
    let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.get(key).map(|(_, collection)| collection.clone())
}

fn remember(key: (String, Option<String>), collection: Arc<Collection>) {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|_, (read, _)| read.elapsed() < FRESH);
    if cache.len() >= CACHED
        && !cache.contains_key(&key)
        && let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, (read, _))| *read)
            .map(|(key, _)| key.clone())
    {
        cache.remove(&oldest);
    }
    cache.insert(key, (Instant::now(), collection));
}

fn client() -> Option<Client> {
    crate::metadata::service::client().ok().flatten()
}

/// A film of the collection that the account can see.
#[derive(sqlx::FromRow)]
struct Seed {
    entity: Option<Uuid>,
    language: Option<String>,
    lookups: bool,
}

/// The films of the collection that the account can see. A collection without
/// one does not exist for it.
async fn visible(pool: &PgPool, user: Uuid, key: &str) -> Result<Vec<Seed>, ApiError> {
    if key.len() > 256 {
        return Err(hidden());
    }
    let seeds: Vec<Seed> = sqlx::query_as(concat!(
        "SELECT m.provider_entity_key AS entity,m.language,EXISTS(
            SELECT FROM libraries_config s WHERE s.library_id=l.id AND s.library_path_id IS NULL
              AND s.key='metadata_lookups' AND s.value='true') AS lookups
         FROM lists c JOIN list_items i ON c.origin='saved' AND i.origin='saved' AND i.list_id=c.id
         JOIN entities e ON e.id=i.entity_id AND e.kind='movie' AND e.available
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
         LEFT JOIN entity_metadata m ON m.entity_id=e.id
         WHERE c.type='collection' AND coalesce(c.collection_key,c.id::text)=$2",
        crate::rights::age_open!("e", "$1"),
        "ORDER BY i.position,e.id"
    ))
    .bind(user)
    .bind(key)
    .fetch_all(pool)
    .await?;
    if seeds.is_empty() {
        return Err(hidden());
    }
    Ok(seeds)
}

/// The provider records that may be sent to the service, and their language.
/// Only films from libraries with metadata lookups count.
fn matched(seeds: &[Seed]) -> (Vec<Uuid>, Option<&str>) {
    let mut films = Vec::new();
    let mut language = None;
    for seed in seeds {
        if let (true, Some(film)) = (seed.lookups, seed.entity) {
            if films.is_empty() {
                language = seed.language.as_deref();
            }
            films.push(film);
        }
    }
    films.truncate(SEEDS);
    (films, language.filter(|language| *language != "und"))
}

async fn missing(
    session: Session,
    State(pool): State<PgPool>,
    Path(Key { key }): Path<Key>,
) -> Result<Json<Missing>, ApiError> {
    let seeds = visible(&pool, session.user, &key).await?;
    let (state, collection) = known(&key, &seeds).await;
    let mut answer = answer(&pool, session.user, &key, state, collection.as_deref()).await?;
    if session.rights.age.max_age.is_some() {
        let all = answer.parts.len();
        let films = collection.as_deref().map_or(&[][..], |c| &c.films);
        let titles: Vec<_> = answer
            .parts
            .iter()
            .map(|part| {
                let film = films.iter().find(|film| film.tmdb == part.tmdb_id);
                Named::tmdb(true, part.tmdb_id, film.and_then(|film| film.entity))
            })
            .collect();
        let mut back = session
            .rights
            .age
            .keeps_back(&pool, &titles)
            .await?
            .into_iter();
        answer.parts.retain(|_| back.next() != Some(true));
        let kept_back = all - answer.parts.len();
        answer.total = answer.total.saturating_sub(kept_back);
        if kept_back > 0 {
            answer.poster = None;
            answer.backdrop = None;
        }
    }
    Ok(Json(answer))
}

/// The provider's record of the collection, when it can be had now.
async fn known(key: &str, seeds: &[Seed]) -> (Availability, Option<Arc<Collection>>) {
    let unavailable = (Availability::Unavailable, None);
    let Some(tmdb) = key
        .strip_prefix("tmdb:collection:")
        .filter(|id| id.parse::<u64>().is_ok())
    else {
        return unavailable;
    };
    let (films, language) = matched(seeds);
    if films.is_empty() {
        return unavailable;
    }
    let entry = (key.to_owned(), language.map(str::to_owned));
    if let Some(collection) = cached(&entry) {
        return (Availability::Ready, Some(collection));
    }
    let Some(client) = client() else {
        return unavailable;
    };
    match tokio::time::timeout(DEADLINE, fetch(&client, &films, tmdb, language)).await {
        Ok(Ok(Fetched::Ready(collection))) => {
            let collection = Arc::new(collection);
            remember(entry, collection.clone());
            (Availability::Ready, Some(collection))
        }
        Ok(Ok(Fetched::Pending)) => (Availability::Pending, None),
        Ok(Ok(Fetched::Unknown)) => unavailable,
        Ok(Err(error)) => {
            tracing::warn!(target: "heya::http::collections", collection = %key, %error, "could not read a film collection");
            unavailable
        }
        Err(_) => {
            tracing::warn!(target: "heya::http::collections", collection = %key, "timed out reading a film collection");
            unavailable
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "CollectionPosterPath")]
struct PosterPath {
    /// The collection ID that browsing returns.
    key: String,
    tmdb_id: u64,
}

/// Only a film of an answer that the server holds has a poster here, so the
/// request never chooses what the server downloads.
async fn poster(
    session: Session,
    State(pool): State<PgPool>,
    Path(PosterPath { key, tmdb_id }): Path<PosterPath>,
    Query(query): Query<PreviewQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let seeds = visible(&pool, session.user, &key).await?;
    let (films, language) = matched(&seeds);
    // A film that the age limit keeps back answers as one that is not there.
    let none = || ApiError::new(StatusCode::NOT_FOUND, "artwork_missing");
    // These posters are of films that no library holds.
    if films.is_empty() {
        return Err(hidden());
    }
    let entry = (key, language.map(str::to_owned));
    let (source, record) = held(&entry)
        .and_then(|collection| {
            let film = collection.films.iter().find(|film| film.tmdb == tmdb_id)?;
            Some((film.poster.clone()?, film.entity))
        })
        .ok_or_else(none)?;
    let title = Named::tmdb(true, tmdb_id, record);
    if session.rights.age.keeps_back(&pool, &[title]).await? == [true] {
        return Err(none());
    }
    remote_poster(tmdb_id, &source, query, &headers).await
}

async fn fetch(
    client: &Client,
    films: &[Uuid],
    tmdb: &str,
    language: Option<&str>,
) -> Result<Fetched, Error> {
    let query = |relation: &str, offset| LinkQuery {
        language: language.map(str::to_owned),
        relation: Some(relation.into()),
        limit: Some(100),
        offset,
        ..LinkQuery::default()
    };
    let mut id = None;
    for &film in films {
        let page = match client.links(film, &query("collection", None)).await {
            Ok(page) => page,
            Err(Error::Service { status: 404, .. }) => continue,
            Err(error) => return Err(error),
        };
        id = page.links.into_iter().find_map(|link| {
            let target = link.target?;
            (target.scheme == "tmdb" && target.value == tmdb)
                .then_some(link.entity_id)
                .flatten()
        });
        if id.is_some() {
            break;
        }
    }
    let Some(mut id) = id else {
        return Ok(Fetched::Unknown);
    };
    let mut record = client.record(id, language, None).await?;
    if let Read::Redirect(current) = record {
        id = current;
        record = client.record(id, language, None).await?;
    }
    let edition = match record {
        Read::Found { value, .. } => value,
        Read::Pending(_) => return Ok(Fetched::Pending),
        Read::Unchanged { .. } | Read::Redirect(_) => return Err(Error::Protocol),
    };
    let mut links = Vec::new();
    let mut offset = None;
    for _ in 0..PAGES {
        let page = client.links(id, &query("member", offset)).await?;
        links.extend(page.links);
        offset = page.next;
        if offset.is_none() {
            break;
        }
    }
    let pictures = serde_json::to_value(&edition.record.artwork).unwrap_or_default();
    Ok(Fetched::Ready(Collection {
        poster: choose_artwork(&pictures, "poster"),
        backdrop: choose_artwork(&pictures, "backdrop"),
        overview: edition.record.overview,
        films: films_of(links),
    }))
}

/// The linked films, each once, oldest first and undated last.
fn films_of(links: Vec<Link>) -> Vec<Film> {
    let mut seen = HashSet::new();
    let mut films: Vec<_> = links
        .into_iter()
        .filter_map(|link| {
            let target = link.target?;
            if target.kind != "movie" || target.scheme != "tmdb" {
                return None;
            }
            let tmdb = target.value.parse().ok()?;
            let poster = link.image.as_deref().and_then(|image| {
                let origin = link.image_source.as_deref().or(link.source.as_deref());
                let origin = if image.starts_with('/') {
                    Some("tmdb")
                } else {
                    origin
                };
                remote_poster_source(
                    &json!({"source":origin,"path":image,"thumbnail":link.image_thumbnail}),
                )
            });
            seen.insert(tmdb).then(|| Film {
                poster,
                tmdb,
                entity: link.entity_id,
                title: link.title,
                date: link.date.and_then(|date| date.parse().ok()),
            })
        })
        .collect();
    films.sort_by_cached_key(|film| (film.date.is_none(), film.date, film.title.to_lowercase()));
    films
}

/// A copy of a film that the account's libraries hold.
#[derive(sqlx::FromRow)]
struct Held {
    id: Uuid,
    title: String,
    date: Option<NaiveDate>,
    year: Option<i32>,
    record: Option<Uuid>,
    numbers: Vec<String>,
    finished: bool,
}

/// The granted films of this collection: those the catalog lists in it, and
/// those whose provider record is one of the collection's films.
async fn held_films(
    pool: &PgPool,
    user: Uuid,
    key: &str,
    collection: Option<&Collection>,
) -> sqlx::Result<Vec<Held>> {
    let films = collection.map_or(&[][..], |c| &c.films);
    let tmdb: Vec<_> = films.iter().map(|f| f.tmdb.to_string()).collect();
    let records: Vec<_> = films.iter().filter_map(|f| f.entity).collect();
    sqlx::query_as(concat!(
        "WITH granted AS NOT MATERIALIZED (
            SELECT e.id FROM entities e
            JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
            JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
            WHERE e.kind='movie' AND e.available",
        crate::rights::age_open!("e", "$1"),
        "), found AS (
            SELECT i.entity_id AS id FROM lists c JOIN list_items i ON c.origin='saved' AND i.origin='saved' AND i.list_id=c.id
            WHERE c.type='collection' AND coalesce(c.collection_key,c.id::text)=$2
            UNION SELECT entity_id FROM entity_fields WHERE field_type='detail' AND key='tmdb' AND value=ANY($3)
            UNION SELECT entity_id FROM entity_metadata WHERE provider_entity_key=ANY($4)
         )
         SELECT e.id,e.display_title AS title,e.release_date AS date,e.year,
                m.provider_entity_key AS record,
                ARRAY(SELECT d.value FROM entity_fields d
                      WHERE d.field_type='detail' AND d.entity_id=e.id AND d.key='tmdb') AS numbers,
                coalesce(p.finished,false) AS finished
         FROM found f JOIN granted g ON g.id=f.id JOIN entities e ON e.id=g.id
         LEFT JOIN entity_metadata m ON m.entity_id=e.id
         LEFT JOIN account_items p ON p.position_unit IS NOT NULL AND p.account_id=$1 AND p.entity_id=e.id
         ORDER BY e.id",
    ))
    .bind(user)
    .bind(key)
    .bind(tmdb)
    .bind(records)
    .fetch_all(pool)
    .await
}

/// One film of the collection as the libraries have it.
struct Owned {
    next: NextFilm,
    watched: bool,
}

/// The library's films and what is missing. With the provider's record the films
/// are its films; without it they are the ones the catalog lists, and nothing
/// can be said to be missing.
async fn answer(
    pool: &PgPool,
    user: Uuid,
    key: &str,
    state: Availability,
    collection: Option<&Collection>,
) -> sqlx::Result<Missing> {
    let held = held_films(pool, user, key, collection).await?;
    let films = collection.map_or(&[][..], |c| &c.films);
    // Copies of one film share the provider's number, or else its record.
    let mut owned = HashMap::<String, Owned>::new();
    for copy in held {
        let film = films.iter().find(|film| {
            copy.numbers.iter().any(|n| n.parse() == Ok(film.tmdb))
                || film.entity.is_some_and(|id| copy.record == Some(id))
        });
        if collection.is_some() && film.is_none() {
            continue;
        }
        let identity = match film {
            Some(film) => film.tmdb.to_string(),
            None => copy.record.unwrap_or(copy.id).to_string(),
        };
        let date = film.and_then(|f| f.date).or(copy.date);
        let entry = owned.entry(identity).or_insert_with(|| Owned {
            next: NextFilm {
                item_id: copy.id,
                title: copy.title,
                date,
                year: date.map(|date| date.year()).or(copy.year),
            },
            watched: false,
        });
        entry.watched |= copy.finished;
    }
    let today = Utc::now().date_naive();
    let parts = films
        .iter()
        .filter(|film| !owned.contains_key(&film.tmdb.to_string()))
        .map(|film| Part {
            title: film.title.clone(),
            date: film.date,
            year: film.date.map(|date| date.year()),
            tmdb_id: film.tmdb,
            released: film.date.is_some_and(|date| date <= today),
            image: film.poster.as_deref().map(|source| {
                format!(
                    "/v1/collections/{key}/missing/{}/poster?{}",
                    film.tmdb,
                    remote_poster_query(source)
                )
            }),
        })
        .collect();
    let count = owned.len();
    let watched = owned.values().filter(|film| film.watched).count();
    let next = owned
        .into_values()
        .filter(|film| !film.watched)
        .map(|film| film.next)
        .min_by_key(|film| {
            (
                film.year.unwrap_or(i32::MAX),
                film.date.unwrap_or(NaiveDate::MAX),
                film.title.to_lowercase(),
                film.item_id,
            )
        });
    Ok(Missing {
        state,
        overview: collection.and_then(|c| c.overview.clone()),
        poster: collection.and_then(|c| slot_address("poster", c.poster.as_deref()?)),
        backdrop: collection.and_then(|c| slot_address("backdrop", c.backdrop.as_deref()?)),
        total: films.len(),
        owned: count,
        watched,
        next,
        parts,
    })
}
