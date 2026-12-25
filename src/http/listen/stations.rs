//! Browse and search the radio stations of the public directory, which the
//! server keeps in tables.
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, QueryBuilder};
use uuid::Uuid;

use super::{ApiError, Result, Session, catalog, hidden, text};

const PAGE: i64 = 60;
const MAX_OFFSET: i64 = 100_000;

fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_input")
}

#[derive(Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum StationOrder {
    /// The most played first. A search puts the names that fit best before.
    #[default]
    Popular,
    Votes,
    Name,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct DirectoryStationQuery {
    /// Words from a station's names, home page, place or tags.
    q: Option<String>,
    /// A genre of the list, such as "Jazz".
    tag: Option<String>,
    /// A two-letter country code.
    country: Option<String>,
    /// A language of the list, such as "Danish".
    language: Option<String>,
    #[serde(default)]
    order: StationOrder,
    offset: Option<i64>,
}

/// Which stations a list of countries, languages or genres counts.
#[derive(Deserialize, JsonSchema)]
pub(super) struct DirectoryGroupQuery {
    /// A two-letter country code.
    country: Option<String>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(super) struct DirectoryStation {
    id: Uuid,
    /// The same ID, under its older name.
    stationuuid: Option<Uuid>,
    title: String,
    /// An `https` address, or `http` when the station has no other.
    stream_url: String,
    homepage: Option<String>,
    genre: Option<String>,
    genres: Vec<String>,
    country: Option<String>,
    country_code: Option<String>,
    /// The region or city.
    place: Option<String>,
    language: Option<String>,
    languages: Vec<String>,
    codec: Option<String>,
    bitrate_kbps: Option<i32>,
    votes: i32,
    /// Plays that the directory counted within a day.
    clicks: i32,
    #[serde(serialize_with = "crate::http::cover_address")]
    image_url: Option<String>,
    /// The account's station with the same stream.
    saved: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct StationDirectory {
    items: Vec<DirectoryStation>,
    total: i64,
    next_offset: Option<i64>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(super) struct DirectoryCountry {
    code: String,
    name: String,
    stations: i64,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "RadioGroup")]
pub(super) struct Group {
    name: String,
    stations: i64,
}

fn country(code: Option<&str>) -> Result<Option<String>> {
    let Some(code) = code.filter(|code| !code.is_empty()) else {
        return Ok(None);
    };
    if code.len() != 2 || !code.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(invalid());
    }
    Ok(Some(code.to_ascii_uppercase()))
}

fn filled(value: Option<&String>) -> Result<Option<&str>> {
    let value = value.map(|value| value.trim()).filter(|v| !v.is_empty());
    if value.is_some_and(|v| v.len() > 120 || v.contains(char::is_control)) {
        return Err(invalid());
    }
    Ok(value)
}

/// A text for `LIKE`. Folded words hold none of its signs.
fn anywhere(word: &str) -> String {
    format!("%{word}%")
}

fn filters(
    sql: &mut QueryBuilder<Postgres>,
    query: &DirectoryStationQuery,
    words: &[Vec<String>],
) -> Result<()> {
    sql.push(" FROM radio_catalog r WHERE r.working AND r.same_as IS NULL");
    if let Some(code) = country(query.country.as_deref())? {
        sql.push(" AND r.country=").push_bind(code);
    }
    if let Some(tag) = filled(query.tag.as_ref())? {
        sql.push(" AND lower(")
            .push_bind(tag.to_owned())
            .push(")=ANY(lower(r.genres::text)::text[])");
    }
    if let Some(language) = filled(query.language.as_ref())? {
        sql.push(" AND lower(")
            .push_bind(language.to_owned())
            .push(")=ANY(lower(r.languages::text)::text[])");
    }
    for spellings in words {
        let patterns: Vec<_> = spellings.iter().map(|word| anywhere(word)).collect();
        sql.push(" AND r.search LIKE ANY(")
            .push_bind(patterns)
            .push(")");
    }
    Ok(())
}

pub(super) async fn stations(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<DirectoryStationQuery>,
) -> Result<Json<StationDirectory>> {
    let offset = query.offset.unwrap_or_default();
    if !(0..=MAX_OFFSET).contains(&offset) {
        return Err(invalid());
    }
    let asked = filled(query.q.as_ref())?;
    let words = asked.map(catalog::terms).unwrap_or_default();
    if asked.is_some() && words.is_empty() {
        return Ok(Json(StationDirectory {
            items: Vec::new(),
            total: 0,
            next_offset: None,
        }));
    }
    let mut count = QueryBuilder::new("SELECT count(*)");
    filters(&mut count, &query, &words)?;
    let mut sql = QueryBuilder::new(
        "SELECT r.id,r.id AS stationuuid,
             r.name AS title,r.stream_url,r.homepage,r.genres[1] AS genre,r.genres,
             r.country_name AS country,r.country AS country_code,r.place,
             r.languages[1] AS language,r.languages,r.codec,r.bitrate_kbps,r.votes,r.clicks,
             CASE WHEN r.homepage IS NULL THEN r.image_url ELSE 'station:'||r.id END AS image_url,
             (SELECT s.id FROM radio_stations s WHERE s.account_id=",
    );
    sql.push_bind(session.user)
        .push(" AND s.stream_url IN (r.stream_url,r.listed_url) LIMIT 1) AS saved");
    filters(&mut sql, &query, &words)?;
    sql.push(" ORDER BY ");
    if !words.is_empty() {
        // The first line of the text holds the names.
        let first = |at: usize| {
            let spelled: Vec<_> = words
                .iter()
                .map(|word| word.get(at).unwrap_or(&word[0]).as_str())
                .collect();
            spelled.join(" ")
        };
        let names = [first(0), first(1)];
        sql.push("CASE WHEN split_part(r.search,E'\\n',1)=ANY(")
            .push_bind(names.to_vec())
            .push(") THEN 0 WHEN ' '||split_part(r.search,E'\\n',1)||' ' LIKE ANY(")
            .push_bind(
                names
                    .iter()
                    .map(|name| anywhere(&format!(" {name} ")))
                    .collect::<Vec<_>>(),
            )
            .push(") THEN 1 WHEN ' '||split_part(r.search,E'\\n',1) LIKE ANY(")
            .push_bind(
                names
                    .iter()
                    .map(|name| anywhere(&format!(" {name}")))
                    .collect::<Vec<_>>(),
            )
            .push(") THEN 2 ELSE 3 END,");
    }
    sql.push(match query.order {
        StationOrder::Popular => "r.clicks DESC,r.votes DESC,r.id",
        StationOrder::Votes => "r.votes DESC,r.id",
        StationOrder::Name => "lower(r.name),r.id",
    });
    sql.push(" LIMIT ").push_bind(PAGE);
    sql.push(" OFFSET ").push_bind(offset);
    let (total, items) = tokio::try_join!(
        count.build_query_scalar::<i64>().fetch_one(&pool),
        sql.build_query_as::<DirectoryStation>().fetch_all(&pool),
    )?;
    // The page of a country is what people play from.
    if query
        .country
        .as_deref()
        .is_some_and(|code| !code.is_empty())
    {
        let shown: Vec<_> = items.iter().map(|station| station.id).collect();
        catalog::want_https(&pool, &shown).await?;
    }
    let next = offset + PAGE;
    Ok(Json(StationDirectory {
        items,
        total,
        next_offset: (next < total && next <= MAX_OFFSET).then_some(next),
    }))
}

pub(super) async fn countries(
    _: Session,
    State(pool): State<PgPool>,
) -> Result<Json<Vec<DirectoryCountry>>> {
    let countries = sqlx::query_as(
        "SELECT country AS code,coalesce(mode() WITHIN GROUP (ORDER BY country_name),country) AS name,
                count(*) AS stations
         FROM radio_catalog WHERE working AND same_as IS NULL AND country IS NOT NULL
         GROUP BY country ORDER BY stations DESC,name",
    )
    .fetch_all(&pool)
    .await?;
    Ok(Json(countries))
}

macro_rules! groups {
    ($name:ident, $column:literal) => {
        pub(super) async fn $name(
            _: Session,
            State(pool): State<PgPool>,
            Query(query): Query<DirectoryGroupQuery>,
        ) -> Result<Json<Vec<Group>>> {
            let groups = sqlx::query_as(concat!(
                "SELECT value AS name,count(*) AS stations
                 FROM radio_catalog r CROSS JOIN LATERAL unnest(r.",
                $column,
                ") AS value
                 WHERE r.working AND r.same_as IS NULL AND ($1::text IS NULL OR r.country=$1)
                 GROUP BY value ORDER BY stations DESC,name LIMIT 200"
            ))
            .bind(country(query.country.as_deref())?)
            .fetch_all(&pool)
            .await?;
            Ok(Json(groups))
        }
    };
}
groups!(languages, "languages");
groups!(genres, "genres");

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "RadioNameInput")]
pub(super) struct NameInput {
    name: String,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct StationPath {
    id: Uuid,
}

/// Other names of a station are the same for every account.
fn administrator(session: &Session) -> Result<()> {
    if !session.admin {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "admin_required"));
    }
    Ok(())
}

async fn set_name(pool: &PgPool, id: Uuid, input: NameInput, wanted: bool) -> Result<StatusCode> {
    let name = text(input.name, 240)?;
    if !catalog::set_name(pool, id, &name, wanted).await? {
        return Err(hidden());
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn names(
    session: Session,
    State(pool): State<PgPool>,
    Path(StationPath { id }): Path<StationPath>,
) -> Result<Json<Vec<String>>> {
    administrator(&session)?;
    let names = catalog::names(&mut *pool.acquire().await?, id).await?;
    Ok(Json(names.ok_or_else(hidden)?))
}

pub(super) async fn add_name(
    session: Session,
    State(pool): State<PgPool>,
    Path(StationPath { id }): Path<StationPath>,
    Json(input): Json<NameInput>,
) -> Result<StatusCode> {
    administrator(&session)?;
    set_name(&pool, id, input, true).await
}

pub(super) async fn remove_name(
    session: Session,
    State(pool): State<PgPool>,
    Path(StationPath { id }): Path<StationPath>,
    Query(input): Query<NameInput>,
) -> Result<StatusCode> {
    administrator(&session)?;
    set_name(&pool, id, input, false).await
}
