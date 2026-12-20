use super::{ApiError, Result, feed::Feed, hidden};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, types::Json};
use uuid::Uuid;

const STATION_LIMIT: i64 = 128;
const PODCAST_LIMIT: i64 = 64;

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
    let rows: Vec<(Uuid, bool, Option<String>, bool)> = sqlx::query_as(
        "SELECT id,favorite,genre,stream_url<>'' FROM listen_radio WHERE account_id=$1
         ORDER BY favorite DESC,lower(title),id LIMIT $2",
    ).bind(user).bind(STATION_LIMIT).fetch_all(pool).await?;
    let mut groups = std::collections::BTreeMap::<String, Vec<Uuid>>::new();
    let mut favorites = Vec::new();
    for (id, favorite, genre, _) in &rows {
        if *favorite {
            favorites.push(*id);
        }
        if let Some(name) = genre {
            groups.entry(name.clone()).or_default().push(*id);
        }
    }
    let actions = rows.iter().map(|(id, _, genre, listen)| {
        let related = genre.as_ref().and_then(|g| groups.get(g)).into_iter().flatten()
            .filter(|other| *other != id).copied().take(12).collect();
        StationAction { id: *id, listen: *listen, related }
    }).collect();
    let genres = groups.into_iter().map(|(title, ids)| StationGroup { title, ids }).collect();
    Ok(RadioBrowse { total: rows.len(), favorites, genres, actions })
}

#[derive(Serialize, JsonSchema)]
pub(super) struct PodcastBrowse {
    total: i64,
    subscriptions: Vec<Uuid>,
    in_progress: i64,
    unplayed: i64,
    continuing: Vec<PodcastPreview>,
    latest: Vec<PodcastPreview>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct PodcastPreview {
    podcast_id: Uuid,
    #[sqlx(flatten)]
    episode: Episode,
}

pub(super) async fn podcast_browse(pool: &PgPool, user: Uuid) -> Result<PodcastBrowse> {
    // Rank narrow rows across every subscription, then load only the preview records.
    let (total, subscriptions, in_progress, unplayed, ongoing, recent):
        (i64, Vec<Uuid>, i64, i64, Vec<Uuid>, Vec<Uuid>) = sqlx::query_as(
        "WITH shows AS (
            SELECT id,title,subscribed FROM listen_podcast WHERE account_id=$1
         ), available AS (
            SELECT e.id,e.position_ms,e.progress_at,e.published_at,e.seen_at,e.ordinal
            FROM shows p JOIN listen_episode e ON e.podcast_id=p.id
            WHERE p.subscribed AND NOT e.finished
         )
         SELECT (SELECT count(*) FROM shows),
           ARRAY(SELECT id FROM shows WHERE subscribed ORDER BY lower(title),id),
           count(*) FILTER (WHERE position_ms>0),count(*),
           ARRAY(SELECT id FROM available WHERE position_ms>0 ORDER BY progress_at DESC NULLS LAST,id LIMIT 12),
           ARRAY(SELECT id FROM available ORDER BY published_at DESC NULLS LAST,seen_at DESC,ordinal,id LIMIT 6)
         FROM available",
    ).bind(user).fetch_one(pool).await?;
    let previews = |ids: Vec<Uuid>| async move {
        sqlx::query_as::<_, PodcastPreview>(
            "SELECT e.podcast_id,e.id,e.title,e.summary,e.published_at,e.duration_seconds,e.audio_url,
                CASE WHEN e.progress_at IS NOT NULL THEN jsonb_build_object(
                    'position_ms',e.position_ms,'finished',e.finished,'updated_at',e.progress_at) END AS progress
             FROM unnest($2::uuid[]) WITH ORDINALITY AS r(id,n)
             JOIN listen_episode e ON e.id=r.id
             JOIN listen_podcast p ON p.id=e.podcast_id
             WHERE p.account_id=$1 AND p.subscribed AND NOT e.finished ORDER BY r.n",
        ).bind(user).bind(ids).fetch_all(pool).await
    };
    Ok(PodcastBrowse {
        total, subscriptions, in_progress, unplayed,
        continuing: previews(ongoing).await?, latest: previews(recent).await?,
    })
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "RadioStation")]
pub(super) struct Station {
    pub id: Uuid,
    title: String,
    stream_url: String,
    genre: Option<String>,
    description: Option<String>,
    favorite: bool,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(super) struct Podcast {
    pub id: Uuid,
    title: String,
    pub feed_url: String,
    publisher: String,
    summary: String,
    image_url: Option<String>,
    language: Option<String>,
    subscribed: bool,
}

#[derive(Deserialize, Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "PodcastEpisode")]
pub(super) struct Episode {
    id: Uuid,
    title: String,
    summary: String,
    published_at: Option<DateTime<Utc>>,
    duration_seconds: Option<i32>,
    audio_url: String,
    #[sqlx(json(nullable))]
    progress: Option<Progress>,
}

#[derive(Deserialize, Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "PodcastProgress")]
pub(super) struct Progress {
    position_ms: i64,
    finished: bool,
    updated_at: DateTime<Utc>,
}

macro_rules! station_sql {
    ($before:literal $(, $after:literal)?) => {
        concat!($before, "id,title,stream_url,genre,description,favorite" $(, $after)?)
    };
}
macro_rules! podcast_sql {
    ($before:literal $(, $after:literal)?) => {
        concat!($before, "id,title,feed_url,publisher,summary,image_url,language,subscribed" $(, $after)?)
    };
}

fn full() -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "source_limit")
}

async fn lock(conn: &mut PgConnection, owner: Uuid) -> Result<()> {
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM account WHERE id=$1 AND enabled FOR UPDATE")
        .bind(owner)
        .fetch_one(conn)
        .await?;
    Ok(())
}

pub(super) async fn station_page(
    pool: &PgPool,
    owner: Uuid,
    offset: i64,
    size: i64,
) -> Result<Vec<Station>> {
    Ok(sqlx::query_as(station_sql!(
        "SELECT ",
        " FROM listen_radio WHERE account_id=$1
        ORDER BY favorite DESC,lower(title),id LIMIT $2 OFFSET $3"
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
    fields: super::StationInput,
) -> Result<Station> {
    let mut tx = pool.begin().await?;
    lock(&mut tx, owner).await?;
    let station = sqlx::query_as(station_sql!(
        "INSERT INTO listen_radio AS r(account_id,stream_url,title,genre,description,favorite)
         SELECT $1,$2,$3,$4,$5,coalesce($6,false)
         WHERE (SELECT count(*) FROM listen_radio WHERE account_id=$1)<$7
            OR EXISTS(SELECT FROM listen_radio WHERE account_id=$1 AND stream_url=$2)
         ON CONFLICT(account_id,stream_url) DO UPDATE SET title=excluded.title,
           genre=excluded.genre,description=excluded.description,favorite=coalesce($6,r.favorite)
         RETURNING "
    ))
    .bind(owner)
    .bind(url)
    .bind(fields.title)
    .bind(fields.genre)
    .bind(fields.description)
    .bind(fields.favorite)
    .bind(STATION_LIMIT)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(full)?;
    tx.commit().await?;
    Ok(station)
}

pub(super) async fn favorite(pool: &PgPool, owner: Uuid, id: Uuid, value: bool) -> Result<Station> {
    Ok(sqlx::query_as(station_sql!(
        "UPDATE listen_radio SET favorite=$3 WHERE account_id=$1 AND id=$2
        RETURNING "
    ))
    .bind(owner)
    .bind(id)
    .bind(value)
    .fetch_one(pool)
    .await?)
}

pub(super) async fn remove_station(pool: &PgPool, owner: Uuid, id: Uuid) -> Result<()> {
    let result = sqlx::query("DELETE FROM listen_radio WHERE account_id=$1 AND id=$2")
        .bind(owner)
        .bind(id)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        return Err(hidden());
    }
    Ok(())
}

pub(super) async fn podcast_page(
    pool: &PgPool,
    owner: Uuid,
    offset: i64,
    size: i64,
) -> Result<Vec<Podcast>> {
    Ok(sqlx::query_as(podcast_sql!(
        "SELECT ",
        " FROM listen_podcast WHERE account_id=$1
        ORDER BY subscribed DESC,lower(title),id LIMIT $2 OFFSET $3"
    ))
    .bind(owner)
    .bind(size)
    .bind(offset)
    .fetch_all(pool)
    .await?)
}

pub(super) async fn existing(pool: &PgPool, owner: Uuid, url: &str) -> Result<Option<Podcast>> {
    Ok(sqlx::query_as(podcast_sql!(
        "SELECT ",
        " FROM listen_podcast WHERE account_id=$1 AND feed_url=$2"
    ))
    .bind(owner)
    .bind(url)
    .fetch_optional(pool)
    .await?)
}

pub(super) async fn subscription(
    pool: &PgPool,
    owner: Uuid,
    id: Uuid,
    value: bool,
) -> Result<Podcast> {
    Ok(sqlx::query_as(podcast_sql!(
        "UPDATE listen_podcast SET subscribed=$3 WHERE account_id=$1 AND id=$2
        RETURNING "
    ))
    .bind(owner)
    .bind(id)
    .bind(value)
    .fetch_one(pool)
    .await?)
}

pub(super) async fn remove_podcast(pool: &PgPool, owner: Uuid, id: Uuid) -> Result<()> {
    let result = sqlx::query("DELETE FROM listen_podcast WHERE account_id=$1 AND id=$2")
        .bind(owner)
        .bind(id)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        return Err(hidden());
    }
    Ok(())
}

pub(super) async fn refresh_url(pool: &PgPool, owner: Uuid, id: Uuid) -> Result<String> {
    let (url, recent): (String, bool) = sqlx::query_as(
        "SELECT feed_url,fetched_at>now()-interval '1 minute'
         FROM listen_podcast WHERE account_id=$1 AND id=$2",
    )
    .bind(owner)
    .bind(id)
    .fetch_one(pool)
    .await?;
    if recent {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "feed_recently_fetched",
        ));
    }
    Ok(url)
}

pub(super) async fn allow_new_podcast(pool: &PgPool, owner: Uuid) -> Result<()> {
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM listen_podcast WHERE account_id=$1")
        .bind(owner)
        .fetch_one(pool)
        .await?;
    if count >= PODCAST_LIMIT {
        return Err(full());
    }
    Ok(())
}

pub(super) async fn consume_import_slot(pool: &PgPool, owner: Uuid) -> Result<()> {
    let reserved = sqlx::query(
        "INSERT INTO listen_outbound(account_id,next_at) VALUES($1,now()+interval '10 seconds')
        ON CONFLICT(account_id) DO UPDATE SET next_at=excluded.next_at WHERE listen_outbound.next_at<=now()",
    ).bind(owner).execute(pool).await?;
    if reserved.rows_affected() == 0 {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "feed_rate_limited",
        ));
    }
    Ok(())
}

pub(super) async fn save_podcast(
    pool: &PgPool,
    owner: Uuid,
    id: Option<Uuid>,
    url: &str,
    subscribed: Option<bool>,
    feed: Feed,
) -> Result<Podcast> {
    let mut tx = pool.begin().await?;
    lock(&mut tx, owner).await?;
    let image = feed.image_url.as_ref().map(reqwest::Url::as_str);
    let saved: Podcast = if let Some(id) = id {
        sqlx::query_as(podcast_sql!(
            "UPDATE listen_podcast SET title=$3,publisher=$4,summary=$5,image_url=$6,language=$7,fetched_at=now()
             WHERE account_id=$1 AND id=$2 RETURNING "))
            .bind(owner).bind(id).bind(&feed.title).bind(&feed.publisher).bind(&feed.summary)
            .bind(image).bind(&feed.language).fetch_one(&mut *tx).await?
    } else {
        sqlx::query_as(podcast_sql!(
            "INSERT INTO listen_podcast AS p(account_id,feed_url,title,publisher,summary,image_url,language,subscribed)
             SELECT $1,$2,$3,$4,$5,$6,$7,coalesce($8,true)
             WHERE (SELECT count(*) FROM listen_podcast WHERE account_id=$1)<$9
                 OR EXISTS(SELECT FROM listen_podcast WHERE account_id=$1 AND feed_url=$2)
             ON CONFLICT(account_id,feed_url) DO UPDATE SET title=excluded.title,publisher=excluded.publisher,
                summary=excluded.summary,image_url=excluded.image_url,language=excluded.language,
                subscribed=coalesce($8,p.subscribed),fetched_at=now()
             RETURNING "))
            .bind(owner).bind(url).bind(&feed.title).bind(&feed.publisher).bind(&feed.summary)
            .bind(image).bind(&feed.language).bind(subscribed).bind(PODCAST_LIMIT)
            .fetch_optional(&mut *tx).await?.ok_or_else(full)?
    };
    sqlx::query(
        "INSERT INTO listen_episode(podcast_id,source_key,title,summary,published_at,duration_seconds,audio_url,ordinal)
         SELECT $1,source_key,title,summary,published_at,duration_seconds,audio_url,ordinal
         FROM jsonb_to_recordset($2) AS e(source_key text,title text,summary text,published_at timestamptz,
           duration_seconds integer,audio_url text,ordinal integer)
         ON CONFLICT(podcast_id,source_key) DO UPDATE SET title=excluded.title,summary=excluded.summary,
           published_at=excluded.published_at,duration_seconds=excluded.duration_seconds,
           audio_url=excluded.audio_url,ordinal=excluded.ordinal,seen_at=now()",
    ).bind(saved.id).bind(Json(feed.episodes)).execute(&mut *tx).await?;
    sqlx::query(
        "DELETE FROM listen_episode WHERE id IN (SELECT id FROM listen_episode WHERE podcast_id=$1
         ORDER BY (seen_at=now()) DESC,(progress_at IS NOT NULL) DESC,
           published_at DESC NULLS LAST,seen_at DESC,ordinal,id OFFSET 500)",
    )
    .bind(saved.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(saved)
}

pub(super) async fn episode_page(
    pool: &PgPool,
    owner: Uuid,
    id: Uuid,
    offset: i64,
    size: i64,
    filter: super::EpisodeFilter,
) -> Result<Vec<Episode>> {
    let mut tx = pool.begin().await?;
    sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM listen_podcast WHERE account_id=$1 AND id=$2 FOR SHARE",
    )
    .bind(owner)
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let entries = sqlx::query_as(
        "SELECT id,title,summary,published_at,duration_seconds,audio_url,
            CASE WHEN progress_at IS NOT NULL THEN
                jsonb_build_object('position_ms',position_ms,'finished',finished,'updated_at',progress_at)
            END AS progress
         FROM listen_episode WHERE podcast_id=$1 AND CASE $4::text
             WHEN 'played' THEN finished
             WHEN 'unplayed' THEN NOT finished
             WHEN 'in_progress' THEN NOT finished AND position_ms>0
             ELSE true END
         ORDER BY published_at DESC NULLS LAST,seen_at DESC,ordinal,id LIMIT $2 OFFSET $3",
    ).bind(id).bind(size).bind(offset).bind(match filter {
        super::EpisodeFilter::All => "all",
        super::EpisodeFilter::Played => "played",
        super::EpisodeFilter::Unplayed => "unplayed",
        super::EpisodeFilter::InProgress => "in_progress",
    }).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(entries)
}

pub(super) async fn progress(
    pool: &PgPool,
    owner: Uuid,
    show: Uuid,
    episode: Uuid,
    position: i64,
    finished: bool,
) -> Result<Progress> {
    Ok(sqlx::query_as(
        "UPDATE listen_episode e SET position_ms=$4,finished=$5,progress_at=now()
         FROM listen_podcast p WHERE p.account_id=$1 AND p.id=$2 AND e.id=$3 AND e.podcast_id=p.id
         RETURNING e.position_ms,e.finished,e.progress_at AS updated_at",
    )
    .bind(owner)
    .bind(show)
    .bind(episode)
    .bind(position)
    .bind(finished)
    .fetch_one(pool)
    .await?)
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "PodcastProgressSummary")]
pub(super) struct ProgressSummary {
    #[sqlx(flatten)]
    #[serde(flatten)]
    podcast: Podcast,
    total_count: i64,
    watched_count: i64,
    started_count: i64,
    unplayed_count: i64,
    primary: Option<String>,
    watch_state: String,
    next: Option<Uuid>,
    #[sqlx(json(nullable))]
    next_episode: Option<Episode>,
}

pub(super) async fn summary(pool: &PgPool, user: Uuid, show: Uuid) -> Result<ProgressSummary> {
    Ok(sqlx::query_as("SELECT p.*,s.*,s.total_count-s.watched_count AS unplayed_count,
        CASE WHEN e.position_ms>0 THEN 'resume' WHEN e.id IS NOT NULL THEN 'play' END AS primary,
        CASE WHEN s.total_count>0 AND s.total_count=s.watched_count THEN 'watched'
          WHEN s.started_count+s.watched_count>0 THEN 'in_progress' ELSE 'unwatched' END AS watch_state
        , CASE WHEN e.id IS NOT NULL THEN jsonb_build_object(
            'id',e.id,'title',e.title,'summary',e.summary,'published_at',e.published_at,
            'duration_seconds',e.duration_seconds,'audio_url',e.audio_url,
            'progress',CASE WHEN e.progress_at IS NOT NULL THEN jsonb_build_object(
                'position_ms',e.position_ms,'finished',e.finished,'updated_at',e.progress_at) END
        ) END AS next_episode
        FROM listen_podcast p CROSS JOIN LATERAL (
          SELECT count(*) AS total_count,count(*) FILTER (WHERE finished) AS watched_count,
            count(*) FILTER (WHERE NOT finished AND position_ms>0) AS started_count,
            (array_agg(id ORDER BY CASE WHEN position_ms>0 THEN progress_at END DESC NULLS LAST,
               published_at DESC NULLS LAST, seen_at DESC,ordinal,id) FILTER (WHERE NOT finished))[1] AS next
          FROM listen_episode WHERE podcast_id=p.id
        ) s LEFT JOIN listen_episode e ON e.id=s.next AND e.podcast_id=p.id
        WHERE p.id=$2 AND p.account_id=$1")
        .bind(user).bind(show).fetch_one(pool).await?)
}
