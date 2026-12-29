//! An actor's or crew member's page: biography, dates, links and the titles they
//! are best known for. The metadata service is read in the background when the
//! page is opened, and the answer is saved with the person for each language.
use super::openapi::{media_types, request_header, response_header};
use axum::body::Bytes;

use super::{Problem, client::protected};
use aide::axum::{ApiRouter, routing::get_with};

use std::{
    collections::{BTreeMap, HashMap},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use heya_metadata_client::{
    Client, Error, Read,
    api::{
        LinkQuery,
        model::{Detail, Link, Record},
    },
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, types::Json as Stored};
use uuid::Uuid;

use super::{
    ApiError,
    client::{
        PictureQuery, PreviewQuery, Session, hidden, person_portrait, portrait, remote_poster,
        remote_poster_query, remote_poster_source,
    },
};
use crate::rights::Named;

/// How long saved details are used before they are read again.
const FRESH: chrono::TimeDelta = chrono::TimeDelta::days(7);
/// The same for an answer without any title, which may still be filled in.
const THIN: chrono::TimeDelta = chrono::TimeDelta::days(1);
/// The wait after a read that saved nothing.
const RETRY: Duration = Duration::from_secs(300);
/// The longest that one background read waits for the service to fetch a person.
const PATIENCE: Duration = Duration::from_secs(60);
/// The wait for the service to replace an expired record.
const REFETCH: Duration = Duration::from_secs(20);
/// The waits before the first questions after a person who is being fetched.
/// Most are there within a second or two. Later ones take the service's time.
const SOON: [Duration; 12] = [Duration::from_millis(250); 12];
/// The wait while the service does not answer, as when it starts again.
const AWAY: Duration = Duration::from_secs(1);
const READERS: usize = 8;
const ALIASES: usize = 6;

#[derive(Serialize, JsonSchema, Clone, Copy)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "PersonState")]
enum Availability {
    Ready,
    /// The details are being fetched. Ask again in a few seconds.
    Pending,
    Unavailable,
}

#[derive(Serialize, Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "KnownForKind")]
enum Kind {
    Movie,
    Series,
}

#[derive(Serialize, Deserialize, JsonSchema, Clone, Copy)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "KnownForRole")]
enum Role {
    Cast,
    Crew,
}

#[derive(Serialize, Deserialize, JsonSchema, Clone)]
#[schemars(rename = "PersonLink")]
struct External {
    /// `imdb`, `tmdb`, `wikidata` or `homepage`.
    kind: String,
    label: String,
    url: String,
}

/// The source of a photo whose licence asks to be named.
#[derive(Serialize, JsonSchema, Debug, PartialEq)]
#[schemars(rename = "PhotoCredit")]
struct Credit {
    label: String,
    url: String,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "Person")]
pub struct Person {
    state: Availability,
    /// The language of the biography and titles.
    language: Option<String>,
    name: String,
    photo: Option<String>,
    /// Whom to name beside `photo`, as a link. Null when nobody asks for it.
    photo_credit: Option<Credit>,
    /// Paths of every photo of the person, the provider's best first.
    photos: Vec<String>,
    /// The work the person is known for, such as `Acting` or `Directing`.
    department: Option<String>,
    biography: Option<String>,
    born: Option<NaiveDate>,
    died: Option<NaiveDate>,
    birthplace: Option<String>,
    also_known_as: Vec<String>,
    links: Vec<External>,
    /// Best known first. Titles outside the library are included.
    known_for: Vec<Known>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "KnownForTitle")]
struct Known {
    title: String,
    year: Option<i32>,
    kind: Kind,
    role: Role,
    character: Option<String>,
    job: Option<String>,
    tmdb_id: u64,
    /// The title in a library that this account can open.
    item_id: Option<Uuid>,
    /// Path of the poster preview.
    image: Option<String>,
}

/// What the metadata service answered in one language.
#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
struct Details {
    fetched: Option<DateTime<Utc>>,
    department: Option<String>,
    biography: Option<String>,
    born: Option<String>,
    died: Option<String>,
    birthplace: Option<String>,
    also_known_as: Vec<String>,
    links: Vec<External>,
    known_for: Vec<Title>,
    /// The person's ID at TVmaze.
    tvmaze: Option<String>,
    /// Where the provider keeps the photos. Absent in what was saved before
    /// photos were read.
    photos: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Title {
    title: String,
    date: Option<String>,
    kind: Kind,
    role: Role,
    character: Option<String>,
    job: Option<String>,
    tmdb: u64,
    entity: Option<Uuid>,
    /// Where the provider keeps the poster. Clients never see it.
    poster: Option<String>,
}

impl Details {
    fn stale(&self) -> bool {
        let limit = if self.known_for.is_empty() {
            THIN
        } else {
            FRESH
        };
        self.photos.is_none() || self.fetched.is_none_or(|read| Utc::now() - read > limit)
    }
}

#[derive(sqlx::FromRow)]
struct Row {
    name: String,
    photo: Option<String>,
    external_keys: Vec<String>,
    details: Stored<BTreeMap<String, Details>>,
}

/// The ID that a person has now. One who was joined into another still answers
/// to the old ID, as a page that is open asks for it. A cast that comes from a
/// saved title record names people by their record ID, which works too.
pub async fn kept(pool: &PgPool, id: Uuid) -> sqlx::Result<Uuid> {
    sqlx::query_scalar(
        "SELECT coalesce((SELECT id FROM people WHERE id=$1),
             (SELECT id FROM people WHERE external_keys @> ARRAY['local:'||$1::uuid::text] LIMIT 1),
             (SELECT id FROM people
              WHERE external_keys @> ARRAY['provider:person:'||$1::uuid::text] ORDER BY id LIMIT 1),
             $1)",
    )
    .bind(id)
    .fetch_one(pool)
    .await
}

/// The person, when they are credited on a title that the account can see.
async fn visible(pool: &PgPool, user: Uuid, id: Uuid) -> Result<Row, ApiError> {
    sqlx::query_as(concat!(
        "SELECT p.name,p.photo,p.external_keys,p.details FROM people p WHERE p.id=$2 AND EXISTS(
            SELECT FROM item_credits c JOIN entities e ON c.credit_type='person' AND e.id=c.entity_id AND e.available
            JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
            JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
            WHERE c.person_id=p.id",
        crate::rights::age_open!("e", "$1"),
        ")"
    ))
    .bind(user)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(hidden)
}

/// The language of most of the person's titles, from libraries with metadata
/// lookups. Nothing means that the person may not be sent to the service.
pub async fn language(pool: &PgPool, user: Uuid, id: Uuid) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(concat!(
        "SELECT coalesce(nullif(m.language,'und'),'en-US') AS language
         FROM item_credits c JOIN entities e ON c.credit_type='person' AND e.id=c.entity_id AND e.available
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
         LEFT JOIN entity_metadata m ON m.entity_id=e.id
         WHERE c.person_id=$2 AND EXISTS(SELECT FROM libraries_config s WHERE s.library_id=l.id
            AND s.library_path_id IS NULL AND s.key='metadata_lookups' AND s.value='true')",
        crate::rights::age_open!("e", "$1"),
        "GROUP BY 1 ORDER BY count(*) DESC,1 LIMIT 1"
    ))
    .bind(user)
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// The record of a person that the account can open.
pub async fn record_of(pool: &PgPool, user: Uuid, id: Uuid) -> Result<Option<Uuid>, ApiError> {
    Ok(record_key(&visible(pool, user, id).await?.external_keys))
}

/// The person's record in the metadata service.
fn record_key(keys: &[String]) -> Option<Uuid> {
    keys.iter()
        .find_map(|key| key.strip_prefix("provider:person:")?.parse().ok())
}

fn client() -> Option<Client> {
    crate::metadata::service::client().ok().flatten()
}

struct Attempt {
    started: Instant,
    running: bool,
}

type Attempts = HashMap<(Uuid, String), Attempt>;

static ATTEMPTS: LazyLock<Mutex<Attempts>> = LazyLock::new(Mutex::default);

fn attempts() -> std::sync::MutexGuard<'static, Attempts> {
    ATTEMPTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Start one background read of a person. True while a read is running or
/// waits for a free reader.
fn refresh(pool: &PgPool, id: Uuid, record: Uuid, language: &str) -> bool {
    let Some(client) = client() else {
        return false;
    };
    let key = (id, language.to_owned());
    {
        let mut attempts = attempts();
        attempts.retain(|_, a| a.running || a.started.elapsed() < RETRY);
        if let Some(attempt) = attempts.get(&key) {
            return attempt.running;
        }
        if attempts.values().filter(|a| a.running).count() >= READERS {
            return true;
        }
        attempts.insert(
            key.clone(),
            Attempt {
                started: Instant::now(),
                running: true,
            },
        );
    }
    let pool = pool.clone();
    tokio::spawn(async move {
        let saved = match tokio::time::timeout(PATIENCE, fetch(&client, record, &key.1)).await {
            Ok(Ok(Some((details, photo)))) => save(&pool, id, &key.1, &details, photo)
                .await
                .inspect_err(|error| tracing::warn!(target: "heya::http::people", %id, %error, "could not save a person"))
                .is_ok(),
            Ok(Ok(None)) => false,
            Ok(Err(error)) => {
                tracing::warn!(target: "heya::http::people", %id, %error, "could not read a person");
                false
            }
            Err(_) => {
                tracing::warn!(target: "heya::http::people", %id, "timed out reading a person");
                false
            }
        };
        let mut attempts = attempts();
        if saved {
            attempts.remove(&key);
        } else if let Some(attempt) = attempts.get_mut(&key) {
            attempt.running = false;
        }
    });
    true
}

async fn save(
    pool: &PgPool,
    id: Uuid,
    language: &str,
    details: &Details,
    photo: Option<String>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE people SET details=jsonb_set(details,ARRAY[$2],$3),photo=coalesce(photo,$4)
         WHERE id=$1",
    )
    .bind(id)
    .bind(language)
    .bind(Stored(details))
    .bind(photo)
    .execute(pool)
    .await?;
    Ok(())
}

/// The record in one language, once the service has it.
async fn read(
    client: &Client,
    id: &mut Uuid,
    language: &str,
) -> Result<Option<Box<Record>>, Error> {
    let mut asked: Option<Instant> = None;
    let mut soon = SOON.into_iter();
    // A redirect and a few polls of a record that the service is fetching.
    loop {
        let answer = match client.record(*id, Some(language), None).await {
            // The caller's patience ends this.
            Err(Error::Transport(error)) if error.is_connect() => {
                tokio::time::sleep(AWAY).await;
                continue;
            }
            answer => answer?,
        };
        match answer {
            Read::Found { value, fresh, .. } => {
                // The service answers with what it saved, however old. Ask it
                // to fetch an expired record again and give that a moment.
                if fresh || asked.is_some_and(|at| at.elapsed() > REFETCH) {
                    return Ok(Some(Box::new(value.record)));
                }
                if asked.is_none() {
                    if let Err(error) = client.ensure(*id, "detail", Some(language)).await {
                        tracing::debug!(target: "heya::http::people", %id, %error, "could not refresh a person");
                        return Ok(Some(Box::new(value.record)));
                    }
                    asked = Some(Instant::now());
                }
                tokio::time::sleep(soon.next().unwrap_or(Duration::from_secs(2))).await;
            }
            Read::Redirect(current) if current != *id => *id = current,
            Read::Pending(pending) => {
                let wait = soon.next().unwrap_or_else(|| {
                    pending
                        .retry_after
                        .clamp(Duration::from_secs(1), Duration::from_secs(10))
                });
                tokio::time::sleep(wait).await;
            }
            Read::Redirect(_) | Read::Unchanged { .. } => return Ok(None),
        }
    }
}

async fn fetch(
    client: &Client,
    mut id: Uuid,
    language: &str,
) -> Result<Option<(Details, Option<String>)>, Error> {
    let Some(record) = read(client, &mut id, language).await? else {
        return Ok(None);
    };
    let page = client
        .links(
            id,
            &LinkQuery {
                language: Some(language.to_owned()),
                relation: Some("known_for".into()),
                limit: Some(20),
                ..LinkQuery::default()
            },
        )
        .await?;
    let mut biography = record.overview.clone();
    if biography.is_none()
        && !language.starts_with("en")
        && let Some(english) = read(client, &mut id, "en-US").await?
    {
        biography = english.overview;
    }
    let photo = record
        .artwork
        .iter()
        .find(|image| image.category == "profile")
        .and_then(|image| remote_poster_source(&json!({"source":image.source,"path":image.path})));
    let person = match &record.detail {
        Detail::Person(person) => Some(person),
        _ => None,
    };
    Ok(Some((
        Details {
            fetched: Some(Utc::now()),
            department: person.and_then(|p| p.department.clone()),
            biography,
            born: record.date.clone(),
            died: person.and_then(|p| p.died.clone()),
            birthplace: person.and_then(|p| p.birth_place.clone()),
            also_known_as: aliases(&record.aliases, &record.title, language),
            links: links(&record.ids, person.and_then(|p| p.homepage.as_deref())),
            known_for: titles(page.links),
            tvmaze: record.ids.get("tvmaze").cloned(),
            photos: Some(
                record
                    .artwork
                    .iter()
                    .filter(|image| image.category == "profile")
                    .filter_map(|image| {
                        remote_poster_source(&json!({"source":image.source,"path":image.path}))
                    })
                    .fold(Vec::new(), |mut all, source| {
                        if all.len() < PHOTOS && !all.contains(&source) {
                            all.push(source);
                        }
                        all
                    }),
            ),
        },
        photo,
    )))
}

/// Providers list a name in every script. Keep those that a reader of the
/// library's language can use, and the East Asian ones, which are often the
/// person's own.
fn aliases(names: &[String], title: &str, language: &str) -> Vec<String> {
    let reader = match language.split('-').next().unwrap_or_default() {
        "ru" | "uk" | "bg" | "sr" | "be" | "mk" => Some('\u{400}'..='\u{4ff}'),
        "el" => Some('\u{370}'..='\u{3ff}'),
        "he" => Some('\u{590}'..='\u{5ff}'),
        "ar" | "fa" | "ur" => Some('\u{600}'..='\u{6ff}'),
        "th" => Some('\u{e00}'..='\u{e7f}'),
        _ => None,
    };
    let east = |c: char| matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{ac00}'..='\u{d7af}');
    let latin = |c: char| c < '\u{250}' || ('\u{1e00}'..='\u{1eff}').contains(&c);
    let (mut own, mut other) = (Vec::new(), Vec::new());
    for name in names {
        let name = name.trim();
        if name.is_empty() || name.eq_ignore_ascii_case(title) {
            continue;
        }
        let mut letters = name.chars().filter(|c| c.is_alphabetic()).peekable();
        let Some(&first) = letters.peek() else {
            continue;
        };
        if letters.all(latin) {
            own.push(name.to_owned());
        } else if east(first) || reader.as_ref().is_some_and(|range| range.contains(&first)) {
            other.push(name.to_owned());
        }
    }
    own.truncate(ALIASES);
    other.truncate(ALIASES);
    other.extend(own);
    other
}

/// TVmaze allows its pictures under CC BY-SA with a link back.
fn credit(source: &str, tvmaze: Option<&str>) -> Option<Credit> {
    source.starts_with("https://static.tvmaze.com/").then(|| {
        let page = tvmaze
            .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
            .map(|id| format!("people/{id}"))
            .unwrap_or_default();
        Credit {
            label: "TVmaze".into(),
            url: format!("https://www.tvmaze.com/{page}"),
        }
    })
}

fn links(ids: &BTreeMap<String, String>, homepage: Option<&str>) -> Vec<External> {
    let digits = |id: &str| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
    let mut links = Vec::new();
    let mut add = |kind: &str, label: &str, url: String| {
        links.push(External {
            kind: kind.into(),
            label: label.into(),
            url,
        });
    };
    if let Some(id) = ids
        .get("imdb")
        .filter(|id| id.strip_prefix("nm").is_some_and(digits))
    {
        add("imdb", "IMDb", format!("https://www.imdb.com/name/{id}/"));
    }
    if let Some(id) = ids.get("tmdb").filter(|id| digits(id)) {
        add(
            "tmdb",
            "TMDB",
            format!("https://www.themoviedb.org/person/{id}"),
        );
    }
    if let Some(id) = ids
        .get("wikidata")
        .filter(|id| id.strip_prefix('Q').is_some_and(digits))
    {
        add(
            "wikidata",
            "Wikidata",
            format!("https://www.wikidata.org/wiki/{id}"),
        );
    }
    if let Some(url) =
        homepage.filter(|url| url.starts_with("https://") || url.starts_with("http://"))
    {
        add("homepage", "Website", url.to_owned());
    }
    links
}

/// The ranked titles of the service, in its order.
pub fn titles(links: Vec<Link>) -> Vec<Title> {
    links
        .into_iter()
        .filter_map(|link| {
            let target = link.target?;
            if target.scheme != "tmdb" {
                return None;
            }
            let kind = match target.kind.as_str() {
                "movie" => Kind::Movie,
                "tv" => Kind::Series,
                _ => return None,
            };
            let poster = link.image.as_deref().and_then(|image| {
                let origin = if image.starts_with('/') {
                    Some("tmdb")
                } else {
                    link.image_source.as_deref().or(link.source.as_deref())
                };
                remote_poster_source(
                    &json!({"source":origin,"path":image,"thumbnail":link.image_thumbnail}),
                )
            });
            Some(Title {
                role: if link.role.is_some() {
                    Role::Crew
                } else {
                    Role::Cast
                },
                tmdb: target.value.parse().ok()?,
                kind,
                title: link.title,
                date: link.date,
                character: link.character,
                job: link.role,
                entity: link.entity_id,
                poster,
            })
        })
        .collect()
}

#[derive(Deserialize, JsonSchema)]
pub struct PersonPath {
    /// The person ID that credits return.
    id: Uuid,
}

pub async fn person(
    session: Session,
    State(pool): State<PgPool>,
    Path(PersonPath { id }): Path<PersonPath>,
    Query(query): Query<PersonQuery>,
) -> Result<Json<Person>, ApiError> {
    let id = kept(&pool, id).await?;
    let row = visible(&pool, session.user, id).await?;
    let mut saved = row.details.0;
    // The reader's language, only for a person who may be looked up at all.
    let wanted = language(&pool, session.user, id)
        .await?
        .map(|titles| query.language.filter(|own| tag(own)).unwrap_or(titles));
    let lookup = wanted.as_deref().zip(record_key(&row.external_keys));
    let (state, language, details) = match lookup {
        Some((language, record)) => {
            let current = saved.remove(language);
            let running =
                current.as_ref().is_none_or(Details::stale) && refresh(&pool, id, record, language);
            match current {
                Some(details) => (Availability::Ready, Some(language.to_owned()), details),
                None => {
                    // Show English, when it is saved, until the answer arrives.
                    let english = saved.remove("en-US");
                    (
                        if running {
                            Availability::Pending
                        } else {
                            Availability::Unavailable
                        },
                        english.is_some().then(|| "en-US".to_owned()),
                        english.unwrap_or_default(),
                    )
                }
            }
        }
        // Without lookups, what was saved earlier is still shown.
        None => match saved.pop_first() {
            Some((language, details)) => (Availability::Ready, Some(language), details),
            None => (Availability::Unavailable, None, Details::default()),
        },
    };
    let owned = owned(&pool, session.user, &details.known_for).await?;
    let titles: Vec<_> = details
        .known_for
        .iter()
        .map(|title| Named::tmdb(title.kind == Kind::Movie, title.tmdb, title.entity))
        .collect();
    let back = session.rights.age.keeps_back(&pool, &titles).await?;
    let date = |date: &Option<String>| date.as_deref().and_then(|d| d.parse::<NaiveDate>().ok());
    let photos = details
        .photos
        .iter()
        .flatten()
        .filter_map(|source| {
            let portrait = person_portrait(id, source)?;
            let query = portrait.split_once('?')?.1;
            Some(format!("/v1/people/{id}/photos/{}?{query}", key(source)))
        })
        .collect();
    Ok(Json(Person {
        state,
        language,
        name: row.name,
        photo_credit: row
            .photo
            .as_deref()
            .and_then(|source| credit(source, details.tvmaze.as_deref())),
        photo: row.photo.and_then(|source| person_portrait(id, &source)),
        photos,
        born: date(&details.born),
        died: date(&details.died),
        known_for: details
            .known_for
            .into_iter()
            .zip(owned)
            .zip(back)
            .filter(|((_, item), back)| item.is_some() || !back)
            .map(|(title, _)| title)
            .map(|(title, item_id)| Known {
                year: date(&title.date).map(|d| d.year()),
                image: title.poster.as_deref().map(|source| {
                    format!(
                        "/v1/people/{id}/known-for/{}/{}/poster?{}",
                        match title.kind {
                            Kind::Movie => "movie",
                            Kind::Series => "series",
                        },
                        title.tmdb,
                        remote_poster_query(source)
                    )
                }),
                title: title.title,
                kind: title.kind,
                role: title.role,
                character: title.character,
                job: title.job,
                tmdb_id: title.tmdb,
                item_id,
            })
            .collect(),
        department: details.department,
        biography: details.biography,
        birthplace: details.birthplace,
        also_known_as: details.also_known_as,
        links: details.links,
    }))
}

/// The item of each title in the libraries that the account can open.
async fn owned(pool: &PgPool, user: Uuid, titles: &[Title]) -> sqlx::Result<Vec<Option<Uuid>>> {
    if titles.is_empty() {
        return Ok(Vec::new());
    }
    let tmdb: Vec<_> = titles.iter().map(|t| t.tmdb.to_string()).collect();
    let records: Vec<_> = titles.iter().filter_map(|t| t.entity).collect();
    let rows: Vec<(Uuid, String, Option<String>, Option<Uuid>)> = sqlx::query_as(concat!(
        "WITH granted AS NOT MATERIALIZED (
            SELECT e.id,e.kind FROM entities e
            JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
            JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
            WHERE e.kind IN ('movie','series') AND e.available",
        crate::rights::age_open!("e", "$1"),
        ")
         SELECT g.id,g.kind,d.value,NULL::uuid FROM entity_fields d
         JOIN granted g ON d.field_type='detail' AND g.id=d.entity_id WHERE d.key='tmdb' AND d.value=ANY($2)
         UNION ALL
         SELECT g.id,g.kind,NULL,m.provider_entity_key FROM entity_metadata m
         JOIN granted g ON g.id=m.entity_id WHERE m.provider_entity_key=ANY($3)
         ORDER BY 1"
    ))
    .bind(user)
    .bind(tmdb)
    .bind(records)
    .fetch_all(pool)
    .await?;
    Ok(titles
        .iter()
        .map(|title| {
            let tmdb = title.tmdb.to_string();
            rows.iter()
                .find(|(_, kind, number, record)| {
                    // Films and series number their TMDB records separately.
                    (kind == "movie") == (title.kind == Kind::Movie)
                        && (number.as_deref() == Some(&tmdb)
                            || record.is_some() && *record == title.entity)
                })
                .map(|row| row.0)
        })
        .collect())
}

pub async fn picture(
    session: Session,
    State(pool): State<PgPool>,
    Path(PersonPath { id }): Path<PersonPath>,
    Query(query): Query<PictureQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let id = kept(&pool, id).await?;
    let row = visible(&pool, session.user, id).await?;
    let source = row
        .photo
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "artwork_missing"))?;
    portrait(id, &source, query, &headers).await
}

/// The most photos of one person.
const PHOTOS: usize = 40;

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "PersonLanguage")]
pub struct PersonQuery {
    /// The reader's language, such as `da-DK`. A missing biography uses
    /// English. Without it, the language of the person's titles.
    language: Option<String>,
}

/// A language with an optional region.
pub fn tag(language: &str) -> bool {
    let mut parts = language.split('-');
    let word = |part: &str, length: std::ops::RangeInclusive<usize>| {
        length.contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphabetic())
    };
    parts.next().is_some_and(|part| word(part, 2..=3))
        && parts.next().is_none_or(|part| word(part, 2..=2))
        && parts.next().is_none()
}

/// The name of one photo in its address.
pub fn key(source: &str) -> String {
    hex::encode(&Sha256::digest(source)[..8])
}

#[derive(Deserialize, JsonSchema)]
pub struct PhotoPath {
    id: Uuid,
    key: String,
}

/// Only a saved photo of the person is here, so the request never chooses what
/// the server downloads.
pub async fn photo(
    session: Session,
    State(pool): State<PgPool>,
    Path(mut path): Path<PhotoPath>,
    Query(query): Query<PictureQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    path.id = kept(&pool, path.id).await?;
    let row = visible(&pool, session.user, path.id).await?;
    let source = row
        .details
        .0
        .into_values()
        .flat_map(|details| details.photos.unwrap_or_default())
        .find(|source| key(source) == path.key)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "artwork_missing"))?;
    portrait(path.id, &source, query, &headers).await
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "PersonPosterPath")]
pub struct PosterPath {
    id: Uuid,
    kind: Kind,
    tmdb_id: u64,
}

/// Only a saved title of the person has a poster here, so the request never
/// chooses what the server downloads.
pub async fn poster(
    session: Session,
    State(pool): State<PgPool>,
    Path(PosterPath { id, kind, tmdb_id }): Path<PosterPath>,
    Query(query): Query<PreviewQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let id = kept(&pool, id).await?;
    let row = visible(&pool, session.user, id).await?;
    let source = row
        .details
        .0
        .into_values()
        .flat_map(|details| details.known_for)
        .find(|title| title.kind == kind && title.tmdb == tmdb_id)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "artwork_missing"))?;
    let title = Named::tmdb(source.kind == Kind::Movie, source.tmdb, source.entity);
    if session.rights.age.max_age.is_some()
        && owned(&pool, session.user, std::slice::from_ref(&source)).await?[0].is_none()
        && session.rights.age.keeps_back(&pool, &[title]).await? == [true]
    {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "artwork_missing"));
    }
    let source = source
        .poster
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "artwork_missing"))?;
    remote_poster(tmdb_id, &source, query, &headers).await
}

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/people/{id}",
            get_with(person, |op| {
                protected(op)
                    .id("person")
                    .tag("Library")
                    .summary("Read an actor’s or crew member’s biography and best known titles")
                    .response::<200, Json<Person>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/people/{id}/artwork/portrait",
            get_with(picture, |op| {
                request_header(op, "If-None-Match", "Entity tag from an earlier preview.")
                    .with(protected)
                    .id("personPortrait")
                    .tag("Library")
                    .summary("Read a sized portrait of a credited person")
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
        .api_route(
            "/v1/people/{id}/photos/{key}",
            get_with(photo, |op| {
                request_header(op, "If-None-Match", "Entity tag from an earlier preview.")
                    .with(protected)
                    .id("personPhoto")
                    .tag("Library")
                    .summary("Read one of the sized photos of a credited person")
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
        .api_route(
            "/v1/people/{id}/known-for/{kind}/{tmdb_id}/poster",
            get_with(poster, |op| {
                request_header(op, "If-None-Match", "Entity tag from an earlier preview.")
                    .with(protected)
                    .id("knownForPoster")
                    .tag("Library")
                    .summary("Read the poster of a title that a person is known for")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_photo_of_tvmaze_names_its_source() {
        let url = |source, id| credit(source, id).map(|c| c.url);
        let photo = "https://static.tvmaze.com/uploads/images/original_untouched/1/2.jpg";
        let person = "https://www.tvmaze.com/people/12";
        assert_eq!(url(photo, Some("12")).as_deref(), Some(person));
        for id in [None, Some(""), Some("1/../x")] {
            assert_eq!(url(photo, id).as_deref(), Some("https://www.tvmaze.com/"));
        }
        assert_eq!(
            url("https://image.tmdb.org/t/p/w342/a.jpg", Some("12")),
            None
        );
    }
}
