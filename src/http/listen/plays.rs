//! The stations that an account played most recently.
use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::{ApiError, Result, Session, invalid_source, net, picture_url, text};

const DEFAULT: i64 = 20;
const MAX: i64 = 50;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "RadioPlayInput")]
pub(super) struct PlayInput {
    title: String,
    stream_url: String,
    /// The picture that an answer named, or the public address of a logo.
    image_url: Option<String>,
    /// The account's saved station that was played.
    station_id: Option<Uuid>,
    /// The station's ID in the public directory.
    station_uuid: Option<Uuid>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "RadioPlay")]
pub(super) struct Play {
    /// The account's saved station with this stream. Null when it has none.
    station_id: Option<Uuid>,
    station_uuid: Option<Uuid>,
    title: String,
    stream_url: String,
    #[serde(serialize_with = "crate::http::cover_address")]
    image_url: Option<String>,
    played_at: DateTime<Utc>,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct PlayQuery {
    /// From 1 to 50. The default is 20.
    limit: Option<i64>,
}

/// Note that a station started to play. Playing it again moves it first.
pub(super) async fn record(
    session: Session,
    State(pool): State<PgPool>,
    Json(input): Json<PlayInput>,
) -> Result<StatusCode> {
    let title = text(input.title, 240)?;
    let image = picture_url(input.image_url)?;
    let url = net::typed_stream(&input.stream_url).map_err(|_| invalid_source())?;
    sqlx::query(
        "INSERT INTO radio_plays AS p(account_id,station_id,station_uuid,name,stream_url,image_url,played_at)
         VALUES ($1,(SELECT id FROM radio_stations WHERE id=$2 AND account_id=$1),$3,$4,$5,$6,
                 statement_timestamp())
         ON CONFLICT(account_id,stream_url) DO UPDATE SET
           name=excluded.name,image_url=excluded.image_url,played_at=excluded.played_at",
    )
    .bind(session.user)
    .bind(input.station_id)
    .bind(input.station_uuid)
    .bind(title)
    .bind(url.as_str())
    .bind(image)
    .execute(&pool)
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn recent(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<PlayQuery>,
) -> Result<Json<Vec<Play>>> {
    let limit = query.limit.unwrap_or(DEFAULT);
    if !(1..=MAX).contains(&limit) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_page"));
    }
    let plays = sqlx::query_as(
        "SELECT coalesce(s.id,p.station_id) AS station_id,p.station_uuid,p.name AS title,
                p.stream_url,coalesce(p.image_url,(SELECT 'station:'||r.id FROM radio_catalog r
                    WHERE r.id=p.station_uuid AND r.homepage IS NOT NULL)) AS image_url,p.played_at
         FROM radio_plays p
         LEFT JOIN radio_stations s ON s.account_id=p.account_id AND s.stream_url=p.stream_url
         WHERE p.account_id=$1 ORDER BY p.played_at DESC LIMIT $2",
    )
    .bind(session.user)
    .bind(limit)
    .fetch_all(&pool)
    .await?;
    Ok(Json(plays))
}
