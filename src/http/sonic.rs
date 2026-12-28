#[macro_use]
pub(in crate::http) mod taste;
mod blend;
mod discovery;
mod dj;
mod draw;
mod flow;
mod lists;
mod made;
mod mixes;
mod moment;
mod moods;
mod reasons;
pub(in crate::http) mod same_song;
mod search;
mod stations;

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
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

pub(super) use discovery::described;
pub(super) use dj::{GuestDj, dj_picks};
use mixes::Mix;
pub(super) use mixes::extend_music;
pub(super) use same_song::title_key as song_key;
use search::SimilarItem;
pub(super) use search::sounds_like;

/// Songs that the account never played and that sound like what it plays, the
/// closest first.
pub(super) async fn near_taste(
    pool: &PgPool,
    user: Uuid,
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    let mut tx = snapshot(pool).await?;
    let songs = mixes::queue(&mut tx, user, Mix::Discovery, None, limit).await?;
    tx.commit().await?;
    Ok(songs)
}

/// A place by chance that stays the same for one text and one song.
pub(super) fn drawn_place(text: &str, id: Uuid) -> u64 {
    let order = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |sum, byte| {
        (sum ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    draw::place(order, id)
}

/// Draw the listeners' mixes after each midnight.
pub(crate) async fn keep_mixes(pool: PgPool, stop: tokio_util::sync::CancellationToken) {
    made::keep(pool, stop).await;
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .merge(stations::routes())
        .merge(blend::routes())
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
            "/v1/music/mixes/{id}",
            get_with(lists::page, |op| {
                protected(op)
                    .id("musicMix")
                    .tag("Music")
                    .summary("Read one mix with the songs that its queue plays")
                    .response::<200, Json<lists::MixPage>>()
            }),
        )
        .api_route(
            "/v1/music/query",
            post_with(discovery::query, |op| {
                protected(op)
                    .id("musicQuery")
                    .tag("Music")
                    .summary("Find tracks by local styles, moods, tempo, key and voice")
                    .response::<200, Json<discovery::Matches>>()
            }),
        )
        .api_route(
            "/v1/items/{id}/music-credits",
            get_with(discovery::credits, |op| {
                protected(op)
                    .id("musicCredits")
                    .tag("Music")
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
                    .summary("List the personal music mixes, the fixed ones and those made for this account")
                    .response::<200, Json<Vec<mixes::MixOption>>>()
            }),
        )
        .api_route(
            "/v1/music/mixes/refresh",
            post_with(refresh_mixes, |op| {
                protected(op)
                    .id("refreshMusicMixes")
                    .tag("Music")
                    .summary("Make a new set of the mixes made for this account")
                    .description("Returns the mix list with the new set. One request runs at a time per account, and at most one a minute: `429` with `busy` or `too_soon`.")
                    .response::<200, Json<Vec<mixes::MixOption>>>()
                    .response::<429, Json<super::Problem>>()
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
                    .response::<404, Json<super::Problem>>()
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
    let music: bool = sqlx::query_scalar(
        "SELECT kind = 'music' FROM libraries WHERE id = $1 AND removed_at IS NULL FOR NO KEY UPDATE",
    )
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
    #[derive(sqlx::FromRow)]
    struct Analysis {
        model: String,
        analyzed_ms: i64,
        active_start_ms: i64,
        active_end_ms: i64,
        mono_lufs: Option<f32>,
        mono_true_peak: f32,
        loudness_lufs: Option<f32>,
        true_peak_dbtp: Option<f32>,
        waveform: Vec<f32>,
        bpm: Option<f32>,
        key: Option<String>,
        styles: Vec<String>,
        style_scores: Vec<f32>,
        tags: Vec<String>,
        tag_scores: Vec<f32>,
    }

    let data: Analysis = sqlx::query_as(
        concat!("SELECT p.model_version AS model, p.analyzed_ms, p.active_start_ms, p.active_end_ms,
                p.mono_lufs, p.mono_true_peak, p.loudness_lufs, p.true_peak_dbtp,
                coalesce(p.waveform_summary, '{}') AS waveform, ",
                crate::sonic::beats::tempo!("b", "w", "p"), " AS bpm,
                p.musical_key AS key, p.styles, p.style_scores, p.tags, p.tag_scores
         FROM entities t
         JOIN library_access g ON g.library_id = t.library_id AND g.account_id = $2
         JOIN libraries l ON l.id = t.library_id AND l.kind = 'music' AND l.removed_at IS NULL
         JOIN entity_files s ON s.entity_id = t.id
         JOIN library_files f ON f.id = s.file_id
         JOIN library_paths r ON r.id = f.library_path_id AND r.library_id = t.library_id
         JOIN sonic_analysis p ON p.file_id = f.id AND p.model_version = $3
         LEFT JOIN song_beats b ON b.file_id = f.id
         LEFT JOIN file_tempo w ON w.file_id = f.id
         WHERE t.id = $1 AND t.kind = 'track' AND t.available
           AND p.analyzed_ms IS NOT NULL AND p.active_start_ms IS NOT NULL AND p.active_end_ms IS NOT NULL
           AND f.class = 'primary' AND f.status = 'ok'
           AND NOT f.inspection_pending AND NOT f.rescan_needed AND NOT f.verification_needed
           AND EXISTS (SELECT FROM file_streams a WHERE a.file_id = f.id AND a.kind = 'audio')
         ORDER BY s.part_number, f.id LIMIT 1"),
    )
    .bind(id)
    .bind(session.user)
    .bind(VERSION)
    .fetch_one(&pool)
    .await?;
    Ok(Json(TrackAnalysis {
        model: data.model,
        analyzed_ms: data.analyzed_ms as u64,
        active_start_ms: data.active_start_ms as u64,
        active_end_ms: data.active_end_ms as u64,
        mono_lufs: data.mono_lufs.map(f64::from),
        mono_true_peak: f64::from(data.mono_true_peak),
        mix: crate::sonic::Mix::from_levels(data.loudness_lufs, data.true_peak_dbtp),
        waveform: data.waveform,
        bpm: data.bpm,
        key: data.key,
        inference: Predictions {
            styles: data
                .styles
                .into_iter()
                .zip(data.style_scores)
                .map(|(name, score)| Style { name, score })
                .collect(),
            tags: data.tags.into_iter().zip(data.tag_scores).collect(),
        },
    }))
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
    Ok(Json(nearest(&pool, session.user, id).await?))
}

async fn nearest(pool: &PgPool, user: Uuid, id: Uuid) -> Result<Vec<SimilarItem>, ApiError> {
    let _slot = search_slot()?;
    let mut tx = snapshot(pool).await?;
    let seed = search::seed(&mut tx, user, id).await?;
    let around = draw::around(&mut tx, user, &seed).await?;
    let Some(vector) = around.center else {
        return Ok(Vec::new());
    };
    let rows = search::neighbors(&mut tx, user, &vector).await?;
    let mut results = search::similar(&mut tx, &seed, &vector, around.own, rows).await?;
    if seed.kind == search::Kind::Track {
        mixes::unique_neighbors(&mut tx, user, id, &mut results).await?;
    }
    tx.commit().await?;
    Ok(results)
}

/// The titles that sound like this one, for another API.
pub(super) async fn similar_to(pool: &PgPool, user: Uuid, id: Uuid) -> Result<Vec<Uuid>, ApiError> {
    let found = nearest(pool, user, id).await?;
    Ok(found.into_iter().map(|item| item.id).collect())
}

/// The songs of these parts, one part after the other. Inside a part they stand
/// in an order that a player can mix.
pub(super) async fn in_parts(
    pool: &PgPool,
    user: Uuid,
    parts: Vec<Vec<Uuid>>,
) -> Result<Vec<Uuid>, ApiError> {
    let mut conn = pool.acquire().await?;
    let mut songs: Vec<Uuid> = Vec::new();
    for part in parts {
        songs.extend(flow::ordered(&mut conn, user, songs.last().copied(), part).await?);
    }
    Ok(songs)
}

/// The radio of a song, an album or an artist, for another API.
pub(super) async fn radio(
    pool: &PgPool,
    user: Uuid,
    id: Uuid,
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    let _slot = search_slot()?;
    let mut tx = snapshot(pool).await?;
    let seed = search::seed(&mut tx, user, id).await?;
    let queue = mixes::queue(&mut tx, user, Mix::Radio, Some(seed), limit).await?;
    tx.commit().await?;
    Ok(queue)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Clock {
    /// Minutes the listener's clock is ahead of UTC. With it the list begins
    /// with a mix for this time of the day, if the account has such a habit.
    utc_offset: Option<i32>,
}

impl Clock {
    async fn moment(&self, pool: &PgPool, user: Uuid) -> Result<Option<made::Made>, ApiError> {
        match self.utc_offset {
            None => Ok(None),
            Some(offset) if (-14 * 60..=14 * 60).contains(&offset) => {
                moment::current(pool, user, offset).await
            }
            Some(_) => Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_input")),
        }
    }
}

async fn mix_options(
    session: Session,
    State(pool): State<PgPool>,
    Query(clock): Query<Clock>,
) -> Result<Json<Vec<mixes::MixOption>>, ApiError> {
    // Before the snapshot: making them takes its own.
    let made = made::current(&pool, session.user).await?;
    let moment = clock.moment(&pool, session.user).await?;
    listed(&pool, session.user, moment, made).await
}

async fn refresh_mixes(
    session: Session,
    State(pool): State<PgPool>,
    Query(clock): Query<Clock>,
) -> Result<Json<Vec<mixes::MixOption>>, ApiError> {
    let made = made::refresh(&pool, session.user).await?;
    let moment = clock.moment(&pool, session.user).await?;
    listed(&pool, session.user, moment, made).await
}

async fn listed(
    pool: &PgPool,
    user: Uuid,
    moment: Option<made::Made>,
    made: Vec<made::Made>,
) -> Result<Json<Vec<mixes::MixOption>>, ApiError> {
    let blends = blend::current(pool, user).await?;
    let mut tx = snapshot(pool).await?;
    let mut first: Vec<_> = moment.into_iter().collect();
    first.extend(blends);
    let mut options = mixes::made_options(&mut tx, user, first).await?;
    options.extend(mixes::options(&mut tx, user).await?);
    options.extend(mixes::made_options(&mut tx, user, made).await?);
    mixes::pictured(&mut tx, user, &mut options).await?;
    let drawing = made::drawing(user);
    for option in &mut options {
        option.drawing = drawing;
    }
    tx.commit().await?;
    Ok(Json(options))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct QueueQuery {
    mix: Mix,
    /// The `id` of a listed mix. Required with `mix=made`.
    mix_id: Option<String>,
    seed_id: Option<Uuid>,
    /// Up to eight songs, albums or artists that share one radio, separated by commas.
    seed_ids: Option<String>,
    /// A music fact from the item list, such as `covers:owned`.
    fact: Option<String>,
    limit: Option<usize>,
}

async fn mix_queue(
    session: Session,
    State(pool): State<PgPool>,
    Query(input): Query<QueueQuery>,
) -> Result<Json<Vec<Uuid>>, ApiError> {
    let limit = input.limit.unwrap_or(50);
    let invalid = || ApiError::new(StatusCode::BAD_REQUEST, "invalid_input");
    let seed_count = usize::from(input.seed_id.is_some())
        + usize::from(input.seed_ids.is_some())
        + usize::from(input.fact.is_some());
    if !(1..=100).contains(&limit)
        || seed_count != usize::from(input.mix == Mix::Radio)
        || (input.mix == Mix::Made) != input.mix_id.is_some()
    {
        return Err(invalid());
    }
    let shared = input
        .seed_ids
        .map(|ids| {
            ids.split(',')
                .map(str::parse)
                .collect::<Result<Vec<Uuid>, _>>()
        })
        .transpose()
        .map_err(|_| invalid())?;
    if shared
        .as_ref()
        .is_some_and(|ids| !(1..=8).contains(&ids.len()))
    {
        return Err(invalid());
    }
    // A mix of the list plays exactly its page, whatever the limit is.
    let listed = input
        .mix_id
        .clone()
        .or_else(|| (input.mix != Mix::Radio).then(|| input.mix.id().to_string()));
    if let Some(id) = listed {
        return Ok(Json(lists::queue(&pool, session.user, &id).await?));
    }
    let _slot = search_slot()?;
    let mut tx = snapshot(&pool).await?;
    if let Some(fact) = input.fact {
        let fact = super::client::music_fact_filter::Filter::parse(&fact)?;
        let ids = fact.seeds(&mut tx, session.user).await?;
        let mut seeds = Vec::with_capacity(ids.len());
        for id in ids {
            seeds.push(search::seed(&mut tx, session.user, id).await?);
        }
        let queue = mixes::fact_radio(&mut tx, session.user, &seeds, limit).await?;
        tx.commit().await?;
        return Ok(Json(queue));
    }
    if let Some(ids) = shared {
        let mut seeds = Vec::with_capacity(ids.len());
        for id in ids {
            seeds.push(search::seed(&mut tx, session.user, id).await?);
        }
        let queue = mixes::shared_radio(&mut tx, session.user, &seeds, limit).await?;
        tx.commit().await?;
        return Ok(Json(queue));
    }
    let seed = match input.seed_id {
        Some(id) => Some(search::seed(&mut tx, session.user, id).await?),
        None => None,
    };
    let queue = mixes::queue(&mut tx, session.user, input.mix, seed, limit).await?;
    tx.commit().await?;
    Ok(Json(queue))
}
