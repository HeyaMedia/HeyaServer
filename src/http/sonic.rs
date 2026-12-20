mod discovery;
mod mixes;
mod search;

use super::{
    ApiError,
    admin::{Admin, admin, audit},
    client::{Identity, Session, hidden, protected},
};
use crate::sonic::{self, VERSION};
use aide::axum::{
    ApiRouter,
    routing::{get_with, post_with},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

pub(super) use mixes::extend_music;
use mixes::Mix;
use search::SimilarItem;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/sonic",
            get_with(status, |op| {
                admin(op, "adminSonic")
                    .summary("Inspect analysis coverage, runtime and measured model providers")
                    .response::<200, Json<Vec<sonic::SonicLibrary>>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/sonic",
            post_with(start, |op| {
                admin(op, "adminQueueSonic")
                    .summary("Queue missing audio analyses and configure scheduled analysis")
                    .response::<202, Json<SonicBatch>>()
            }),
        )
        .api_route(
            "/v1/items/{id}/sonic",
            get_with(details, |op| {
                protected(op)
                    .id("sonicProfile")
                    .tag("Music")
                    .summary("Get the current track's waveform, audio features and predictions")
                    .response::<200, Json<TrackAnalysis>>()
            }),
        )
        .api_route(
            "/v1/items/{id}/similar",
            get_with(similar, |op| {
                protected(op)
                    .id("similarMusic")
                    .tag("Music")
                    .summary("Find similar tracks, albums or artists in granted libraries")
                    .response::<200, Json<Vec<SimilarItem>>>()
            }),
        )
        .api_route(
            "/v1/music/query",
            post_with(discovery::query, |op| {
                protected(op).id("musicQuery").tag("Music")
                    .summary("Find tracks by local styles, moods, tempo, key and voice")
                    .response::<200, Json<discovery::Matches>>()
            }),
        )
        .api_route(
            "/v1/items/{id}/music-credits",
            get_with(discovery::credits, |op| {
                protected(op).id("musicCredits").tag("Music")
                    .summary("Find credited local artists on an album or artist's releases")
                    .response::<200, Json<Vec<discovery::Credit>>>()
            }),
        )
        .api_route(
            "/v1/music/mixes",
            get_with(mix_options, |op| {
                protected(op)
                    .id("musicMixes")
                    .tag("Music")
                    .summary("List the server's personal music mixes and their availability")
                    .response::<200, Json<Vec<mixes::MixOption>>>()
            }),
        )
        .api_route(
            "/v1/music/queue",
            get_with(mix_queue, |op| {
                protected(op)
                    .id("musicQueue")
                    .tag("Music")
                    .summary("Generate an ordered queue from a mix or a radio seed")
                    .response::<200, Json<Vec<Uuid>>>()
                    .response::<400, Json<super::Problem>>()
                    .response::<429, Json<super::Problem>>()
            }),
        )
}

async fn status(
    _: Admin,
    State(pool): State<PgPool>,
) -> Result<Json<Vec<sonic::SonicLibrary>>, ApiError> {
    sonic::status(&pool)
        .await
        .map(Json)
        .map_err(ApiError::unavailable)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SonicOptions {
    scheduled: Option<bool>,
    #[serde(default)]
    retry: bool,
}

#[derive(Serialize, JsonSchema)]
struct SonicBatch {
    /// Number of jobs in this batch. The worker dispatches remaining files as slots open.
    queued: i64,
}

async fn start(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<SonicOptions>,
) -> Result<(StatusCode, Json<SonicBatch>), ApiError> {
    let mut tx = pool.begin().await?;
    let music: bool = sqlx::query_scalar("SELECT kind='music' FROM library WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    if !music {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "music_library_required",
        ));
    }
    let queued = sonic::queue::request(&pool, &mut tx, id, input.scheduled, input.retry)
        .await
        .map_err(ApiError::unavailable)?;
    audit(&mut tx, &actor, "sonic.requested", id).await?;
    tx.commit().await?;
    Ok((StatusCode::ACCEPTED, Json(SonicBatch { queued })))
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Predictions {
    styles: Vec<Style>,
    tags: std::collections::BTreeMap<String, f32>,
}
#[derive(Serialize, Deserialize, JsonSchema)]
struct Style {
    name: String,
    score: f32,
}
#[derive(Serialize, Deserialize, JsonSchema)]
struct TrackAnalysis {
    model: String,
    analyzed_ms: u64,
    active_start_ms: u64,
    active_end_ms: u64,
    mono_lufs: Option<f64>,
    mono_true_peak: f64,
    /// Full original mix. Older or incomplete measurements have no value.
    mix: Option<crate::sonic::Mix>,
    waveform: Vec<f32>,
    bpm: Option<f32>,
    key: Option<String>,
    inference: Predictions,
}
async fn details(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<TrackAnalysis>, ApiError> {
    let data: Value = sqlx::query_scalar(
        "SELECT p.details FROM sonic_source s
        JOIN library_access a USING(library_id) JOIN sonic_profile p USING(stamp)
        WHERE s.track=$1 AND a.account_id=$2 AND p.version=$3 AND p.details IS NOT NULL
        ORDER BY s.file_id LIMIT 1",
    )
    .bind(id)
    .bind(session.user)
    .bind(VERSION)
    .fetch_one(&pool)
    .await?;
    serde_json::from_value(data)
        .map(Json)
        .map_err(ApiError::unavailable)
}

static MUSIC_SEARCHES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

fn search_slot() -> Result<tokio::sync::SemaphorePermit<'static>, ApiError> {
    MUSIC_SEARCHES
        .try_acquire()
        .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy"))
}

async fn snapshot(pool: &PgPool) -> Result<Transaction<'_, Postgres>, ApiError> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

async fn similar(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Vec<SimilarItem>>, ApiError> {
    let _slot = search_slot()?;
    let mut tx = snapshot(&pool).await?;
    let seed = search::seed(&mut tx, session.user, id).await?;
    let vector = search::seed_center(&mut tx, &seed)
        .await?
        .ok_or_else(hidden)?;
    let rows = search::neighbors(&mut tx, session.user, &vector).await?;
    let mut results = search::similar(&mut tx, &seed, &vector, rows).await?;
    if seed.kind == search::Kind::Track {
        mixes::unique_neighbors(&mut tx, session.user, id, &mut results).await?;
    }
    tx.commit().await?;
    Ok(Json(results))
}

async fn mix_options(
    session: Session,
    State(pool): State<PgPool>,
) -> Result<Json<Vec<mixes::MixOption>>, ApiError> {
    let mut tx = snapshot(&pool).await?;
    let options = mixes::options(&mut tx, session.user).await?;
    tx.commit().await?;
    Ok(Json(options))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct QueueQuery {
    mix: Mix,
    seed_id: Option<Uuid>,
    limit: Option<usize>,
}

async fn mix_queue(
    session: Session,
    State(pool): State<PgPool>,
    Query(input): Query<QueueQuery>,
) -> Result<Json<Vec<Uuid>>, ApiError> {
    let limit = input.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) || (input.mix == Mix::Radio) != input.seed_id.is_some() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_input"));
    }
    let _slot = search_slot()?;
    let mut tx = snapshot(&pool).await?;
    let seed = match input.seed_id {
        Some(id) => Some(search::seed(&mut tx, session.user, id).await?),
        None => None,
    };
    let queue = mixes::queue(&mut tx, session.user, input.mix, seed, limit).await?;
    tx.commit().await?;
    Ok(Json(queue))
}
