use super::{Result, StationInput, hidden, store};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use std::collections::BTreeMap;
use uuid::Uuid;

const STATION_LIMIT: i64 = 128;

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "RadioStation")]
pub(super) struct Station {
    id: Uuid,
    title: String,
    stream_url: String,
    genre: Option<String>,
    description: Option<String>,
    country: Option<String>,
    #[serde(serialize_with = "crate::http::cover_address")]
    image_url: Option<String>,
    favorite: bool,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct RadioBrowse {
    total: usize,
    favorites: Vec<Uuid>,
    genres: Vec<StationGroup>,
    actions: Vec<StationAction>,
}

#[derive(Serialize, JsonSchema)]
struct StationGroup {
    title: String,
    ids: Vec<Uuid>,
}

#[derive(Serialize, JsonSchema)]
struct StationAction {
    id: Uuid,
    listen: bool,
    related: Vec<Uuid>,
}

pub(super) async fn radio_browse(pool: &PgPool, user: Uuid) -> Result<RadioBrowse> {
    let stations = station_page(pool, user, 0, STATION_LIMIT).await?;
    let mut groups = BTreeMap::<String, Vec<Uuid>>::new();
    let mut favorites = Vec::new();
    for station in &stations {
        if station.favorite {
            favorites.push(station.id);
        }
        if let Some(name) = &station.genre {
            groups.entry(name.clone()).or_default().push(station.id);
        }
    }
    let actions = stations
        .iter()
        .map(|station| {
            let related = station
                .genre
                .as_ref()
                .and_then(|genre| groups.get(genre))
                .into_iter()
                .flatten()
                .filter(|&&id| id != station.id)
                .copied()
                .take(12)
                .collect();
            StationAction {
                id: station.id,
                listen: !station.stream_url.is_empty(),
                related,
            }
        })
        .collect();
    let genres = groups
        .into_iter()
        .map(|(title, ids)| StationGroup { title, ids })
        .collect();
    Ok(RadioBrowse {
        total: stations.len(),
        favorites,
        genres,
        actions,
    })
}

macro_rules! station_sql {
    ($before:literal $(, $after:literal)?) => {
        concat!($before, "id,name AS title,stream_url,genre,description,country,image_url,favorite" $(, $after)?)
    };
}

pub(super) async fn station_page(
    pool: &PgPool,
    owner: Uuid,
    offset: i64,
    size: i64,
) -> Result<Vec<Station>> {
    Ok(sqlx::query_as(station_sql!(
        "SELECT ",
        " FROM radio_stations WHERE account_id=$1 AND station_key IS NULL
         ORDER BY favorite DESC,lower(name),id LIMIT $2 OFFSET $3"
    ))
    .bind(owner)
    .bind(size)
    .bind(offset)
    .fetch_all(pool)
    .await?)
}

pub(super) async fn save_station(
    pool: &PgPool,
    owner: Uuid,
    url: &str,
    fields: StationInput,
) -> Result<Station> {
    let mut tx = pool.begin().await?;
    store::lock(&mut tx, owner).await?;
    let station = sqlx::query_as(station_sql!(
        "INSERT INTO radio_stations AS r(id,account_id,stream_url,name,genre,description,favorite,country,image_url)
         SELECT $8,$1,$2,$3,$4,$5,coalesce($6,false),$9,$10
         WHERE (SELECT count(*) FROM radio_stations WHERE account_id=$1)<$7
            OR EXISTS(SELECT FROM radio_stations WHERE account_id=$1 AND stream_url=$2)
         ON CONFLICT(account_id,stream_url) DO UPDATE SET name=excluded.name,
           genre=excluded.genre,description=excluded.description,
           country=excluded.country,image_url=excluded.image_url,favorite=coalesce($6,r.favorite)
         RETURNING "
    ))
    .bind(owner)
    .bind(url)
    .bind(fields.title)
    .bind(fields.genre)
    .bind(fields.description)
    .bind(fields.favorite)
    .bind(STATION_LIMIT)
    .bind(Uuid::now_v7())
    .bind(fields.country)
    .bind(fields.image_url)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(store::full)?;
    tx.commit().await?;
    Ok(station)
}

pub(super) async fn favorite(pool: &PgPool, owner: Uuid, id: Uuid, value: bool) -> Result<Station> {
    Ok(sqlx::query_as(station_sql!(
        "UPDATE radio_stations SET favorite=$3 WHERE account_id=$1 AND id=$2 AND station_key IS NULL
         RETURNING "
    ))
    .bind(owner)
    .bind(id)
    .bind(value)
    .fetch_one(pool)
    .await?)
}

pub(super) async fn remove_station(pool: &PgPool, owner: Uuid, id: Uuid) -> Result<()> {
    let result = sqlx::query(
        "DELETE FROM radio_stations WHERE account_id=$1 AND id=$2 AND station_key IS NULL",
    )
    .bind(owner)
    .bind(id)
    .execute(pool)
    .await?;
    if result.rows_affected() == 0 {
        return Err(hidden());
    }
    Ok(())
}
