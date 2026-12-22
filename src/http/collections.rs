//! The films of a provider collection that an account cannot see in its libraries.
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
    ApiError, Problem,
    client::{
        PreviewQuery, Session, hidden, protected, remote_poster, remote_poster_query,
        remote_poster_source,
    },
    openapi::{media_types, request_header, response_header},
};

/// The time that one request may spend on the metadata service.
const DEADLINE: Duration = Duration::from_secs(5);
const FRESH: Duration = Duration::from_secs(3600);
const CACHED: usize = 128;
/// A matched film names its collection. A few cover a film with a stale record.
const SEEDS: usize = 3;
const PAGES: usize = 5;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/collections/{key}/missing",
            get_with(missing, |op| {
                protected(op)
                    .id("missingCollectionFilms")
                    .tag("Library")
                    .summary(
                        "List the films of a collection that are not in this account’s libraries",
                    )
                    .response::<200, Json<Missing>>()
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
    /// All films of the collection, including those in the library.
    total: usize,
    /// The films that are not in the library, oldest first. Undated films are last.
    parts: Vec<Part>,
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

impl Missing {
    fn without_films(state: Availability) -> Json<Self> {
        Json(Self {
            state,
            overview: None,
            total: 0,
            parts: Vec::new(),
        })
    }
}

/// What the metadata service knows. It is the same for every account.
struct Collection {
    overview: Option<String>,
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
    let token = std::env::var("HEYA_METADATA_TOKEN").ok()?;
    let root =
        std::env::var("HEYA_METADATA_URL").unwrap_or_else(|_| "http://127.0.0.1:3071".into());
    Client::new(&root, &token).ok()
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
    let seeds: Vec<Seed> = sqlx::query_as(
        "SELECT m.provider_entity_key AS entity,m.language,EXISTS(
            SELECT FROM libraries_config s WHERE s.library_id=l.id AND s.library_path_id IS NULL
              AND s.key='metadata_lookups' AND s.value='true') AS lookups
         FROM lists c JOIN list_items i ON i.list_id=c.id
         JOIN entities e ON e.id=i.entity_id AND e.kind='movie' AND e.available
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
         LEFT JOIN entity_metadata m ON m.entity_id=e.id
         WHERE c.type='collection' AND coalesce(c.collection_key,c.id::text)=$2
         ORDER BY i.position,e.id",
    )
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
    let unavailable = || Ok(Missing::without_films(Availability::Unavailable));
    let Some(tmdb) = key
        .strip_prefix("tmdb:collection:")
        .filter(|id| id.parse::<u64>().is_ok())
    else {
        return unavailable();
    };
    let (films, language) = matched(&seeds);
    if films.is_empty() {
        return unavailable();
    }
    let entry = (key.clone(), language.map(str::to_owned));
    let collection = match cached(&entry) {
        Some(collection) => collection,
        None => {
            let Some(client) = client() else {
                return unavailable();
            };
            match tokio::time::timeout(DEADLINE, fetch(&client, &films, tmdb, language)).await {
                Ok(Ok(Fetched::Ready(collection))) => {
                    let collection = Arc::new(collection);
                    remember(entry, collection.clone());
                    collection
                }
                Ok(Ok(Fetched::Pending)) => {
                    return Ok(Missing::without_films(Availability::Pending));
                }
                Ok(Ok(Fetched::Unknown)) => return unavailable(),
                Ok(Err(error)) => {
                    tracing::warn!(collection = %key, %error, "could not read a film collection");
                    return unavailable();
                }
                Err(_) => {
                    tracing::warn!(collection = %key, "timed out reading a film collection");
                    return unavailable();
                }
            }
        }
    };
    Ok(Json(absent(&pool, session.user, &key, &collection).await?))
}

#[derive(Deserialize, JsonSchema)]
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
    if films.is_empty() {
        return Err(hidden());
    }
    let entry = (key, language.map(str::to_owned));
    let source = held(&entry)
        .and_then(|collection| {
            let film = collection.films.iter().find(|film| film.tmdb == tmdb_id)?;
            film.poster.clone()
        })
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "artwork_missing"))?;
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
    Ok(Fetched::Ready(Collection {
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

/// Remove the films in any library that the account can open now.
async fn absent(
    pool: &PgPool,
    user: Uuid,
    key: &str,
    collection: &Collection,
) -> sqlx::Result<Missing> {
    let tmdb: Vec<_> = collection
        .films
        .iter()
        .map(|f| f.tmdb.to_string())
        .collect();
    let entities: Vec<_> = collection.films.iter().filter_map(|f| f.entity).collect();
    let owned: Vec<(Option<String>, Option<Uuid>)> = sqlx::query_as(
        "WITH granted AS NOT MATERIALIZED (
            SELECT e.id FROM entities e
            JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
            JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
            WHERE e.kind='movie' AND e.available)
         SELECT d.value,NULL::uuid FROM entities_details d JOIN granted g ON g.id=d.entity_id
         WHERE d.key='tmdb' AND d.value=ANY($2)
         UNION ALL
         SELECT NULL,m.provider_entity_key FROM entity_metadata m JOIN granted g ON g.id=m.entity_id
         WHERE m.provider_entity_key=ANY($3)",
    )
    .bind(user)
    .bind(tmdb)
    .bind(entities)
    .fetch_all(pool)
    .await?;
    let (mut numbers, mut records) = (HashSet::new(), HashSet::new());
    for (number, record) in owned {
        numbers.extend(number.and_then(|n| n.parse::<u64>().ok()));
        records.extend(record);
    }
    let today = Utc::now().date_naive();
    Ok(Missing {
        state: Availability::Ready,
        overview: collection.overview.clone(),
        total: collection.films.len(),
        parts: collection
            .films
            .iter()
            .filter(|film| {
                !numbers.contains(&film.tmdb)
                    && !film.entity.is_some_and(|id| records.contains(&id))
            })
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
            .collect(),
    })
}
