use super::{
    ApiError, EpisodeFilter, Result, cache,
    feed::{Entry, Feed},
    hidden,
};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use futures_util::{StreamExt, stream};
use schemars::JsonSchema;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgExecutor, PgPool};
use std::{
    cmp::Reverse,
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

const PODCAST_LIMIT: i64 = 64;
const IMPORT_INTERVAL: Duration = Duration::from_secs(10);
static IMPORT_SLOT: LazyLock<Mutex<HashMap<Uuid, Instant>>> = LazyLock::new(Default::default);

#[derive(Serialize, JsonSchema)]
pub(super) struct Podcast {
    pub id: Uuid,
    title: String,
    pub feed_url: String,
    publisher: String,
    summary: String,
    #[serde(serialize_with = "crate::http::cover_address")]
    image_url: Option<String>,
    language: Option<String>,
    subscribed: bool,
}

#[derive(Clone, Serialize, JsonSchema)]
#[schemars(rename = "PodcastEpisode")]
pub(super) struct Episode {
    id: Uuid,
    title: String,
    summary: String,
    published_at: Option<DateTime<Utc>>,
    duration_seconds: Option<i32>,
    audio_url: String,
    progress: Option<Progress>,
}

#[derive(Clone, Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "PodcastProgress")]
pub(super) struct Progress {
    position_ms: i64,
    finished: bool,
    updated_at: DateTime<Utc>,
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

#[derive(Clone, Serialize, JsonSchema)]
struct PodcastPreview {
    podcast_id: Uuid,
    episode: Episode,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "PodcastProgressSummary")]
pub(super) struct ProgressSummary {
    #[serde(flatten)]
    podcast: Podcast,
    total_count: i64,
    watched_count: i64,
    started_count: i64,
    unplayed_count: i64,
    primary: Option<String>,
    watch_state: String,
    next: Option<Uuid>,
    next_episode: Option<Episode>,
}

#[derive(sqlx::FromRow)]
pub(super) struct FeedState {
    pub feed_key: String,
    pub feed_url: String,
    subscribed: bool,
}

impl FeedState {
    fn podcast(&self, feed: Option<&Feed>) -> Podcast {
        Podcast {
            id: podcast_id(&self.feed_key),
            title: feed.map_or_else(|| self.feed_url.clone(), |feed| feed.title.clone()),
            feed_url: self.feed_url.clone(),
            publisher: feed.map(|feed| feed.publisher.clone()).unwrap_or_default(),
            summary: feed.map(|feed| feed.summary.clone()).unwrap_or_default(),
            image_url: feed.and_then(|feed| feed.image_url.as_ref().map(ToString::to_string)),
            language: feed.and_then(|feed| feed.language.clone()),
            subscribed: self.subscribed,
        }
    }
}

impl Episode {
    fn new(feed: &FeedState, entry: Entry, progress: Option<Progress>) -> Self {
        Self {
            id: episode_id(&feed.feed_key, &entry.source_key),
            title: entry.title,
            summary: entry.summary,
            published_at: entry.published_at,
            duration_seconds: entry.duration_seconds,
            audio_url: entry.audio_url,
            progress,
        }
    }

    fn finished(&self) -> bool {
        self.progress.as_ref().is_some_and(|p| p.finished)
    }

    fn started(&self) -> Option<DateTime<Utc>> {
        self.progress
            .as_ref()
            .filter(|p| !p.finished && p.position_ms > 0)
            .map(|p| p.updated_at)
    }
}

#[derive(sqlx::FromRow)]
struct EpisodeState {
    feed_url: String,
    episode_key: String,
    #[sqlx(flatten)]
    progress: Progress,
}

#[derive(Debug, sqlx::FromRow)]
pub(in crate::http) struct EpisodeRef {
    pub feed_key: String,
    pub feed_url: String,
    pub episode_key: String,
}

pub(super) fn feed_key(url: &str) -> String {
    hex::encode(Sha256::digest(url.as_bytes()))
}

// A wire ID is derived from public keys. Authorization always uses the account's feed row.
fn wire_id(domain: &[u8], feed_key: &str, episode_key: &str) -> Uuid {
    let mut hash = Sha256::new();
    hash.update(domain);
    hash.update((feed_key.len() as u64).to_be_bytes());
    hash.update(feed_key.as_bytes());
    hash.update(episode_key.as_bytes());
    let digest = hash.finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

pub(in crate::http) fn podcast_id(feed_key: &str) -> Uuid {
    wire_id(b"heya:podcast:", feed_key, "")
}

pub(in crate::http) fn episode_id(feed_key: &str, episode_key: &str) -> Uuid {
    wire_id(b"heya:podcast-episode:", feed_key, episode_key)
}

pub(super) fn full() -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "source_limit")
}

pub(super) async fn lock(conn: &mut PgConnection, owner: Uuid) -> Result<()> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM accounts WHERE id=$1 AND NOT disabled FOR UPDATE",
    )
    .bind(owner)
    .fetch_one(conn)
    .await?;
    Ok(())
}

async fn feeds<'e>(db: impl PgExecutor<'e>, owner: Uuid) -> Result<Vec<FeedState>> {
    Ok(sqlx::query_as(
        "SELECT feed_key,feed_url,subscribed FROM podcast_state WHERE account_id=$1 AND episode_key IS NULL",
    ).bind(owner).fetch_all(db).await?)
}

pub(super) async fn owned_feed<'e>(
    db: impl PgExecutor<'e>,
    owner: Uuid,
    id: Uuid,
) -> Result<FeedState> {
    feeds(db, owner)
        .await?
        .into_iter()
        .find(|feed| podcast_id(&feed.feed_key) == id)
        .ok_or_else(hidden)
}

pub(in crate::http) async fn episode_ref(
    conn: &mut PgConnection,
    user: Uuid,
    episode: Uuid,
) -> Result<Option<EpisodeRef>> {
    // A saved bookmark or position may outlive that episode's public snapshot.
    let saved: Vec<EpisodeRef> = sqlx::query_as(
        "SELECT f.feed_key,p.feed_url,p.episode_key FROM podcast_state p
         JOIN podcast_state f ON f.account_id=p.account_id AND f.feed_url=p.feed_url AND f.episode_key IS NULL
         WHERE p.account_id=$1 AND p.episode_key IS NOT NULL",
    )
    .bind(user)
    .fetch_all(&mut *conn)
    .await?;
    if let Some(found) = saved
        .into_iter()
        .find(|saved| episode_id(&saved.feed_key, &saved.episode_key) == episode)
    {
        return Ok(Some(found));
    }
    for feed in feeds(conn, user).await? {
        if let Some(snapshot) = cache::read(&feed.feed_key).await
            && let Some(entry) = snapshot
                .feed
                .episodes
                .into_iter()
                .find(|entry| episode_id(&feed.feed_key, &entry.source_key) == episode)
        {
            return Ok(Some(EpisodeRef {
                feed_key: feed.feed_key,
                feed_url: feed.feed_url,
                episode_key: entry.source_key,
            }));
        }
    }
    Ok(None)
}

async fn catalog(pool: &PgPool, owner: Uuid) -> Result<Vec<(FeedState, Option<Feed>)>> {
    Ok(stream::iter(feeds(pool, owner).await?)
        .map(|state| async move {
            let feed = cache::read(&state.feed_key)
                .await
                .map(|snapshot| snapshot.feed);
            (state, feed)
        })
        .buffered(8)
        .collect()
        .await)
}

async fn progress_rows(pool: &PgPool, owner: Uuid, url: Option<&str>) -> Result<Vec<EpisodeState>> {
    Ok(sqlx::query_as(
        "SELECT feed_url,episode_key,position_ms,played AS finished,updated_at FROM podcast_state
         WHERE account_id=$1 AND episode_key IS NOT NULL AND ($2::text IS NULL OR feed_url=$2)
           AND (position_ms>0 OR played OR last_played_at IS NOT NULL OR undo_token IS NOT NULL)",
    )
    .bind(owner)
    .bind(url)
    .fetch_all(pool)
    .await?)
}

fn episodes(
    state: &FeedState,
    feed: Feed,
    mut progress: HashMap<String, Progress>,
) -> Vec<Episode> {
    let mut episodes: Vec<_> = feed
        .episodes
        .into_iter()
        .map(|entry| {
            let saved = progress.remove(&entry.source_key);
            Episode::new(state, entry, saved)
        })
        .collect();
    episodes.sort_by_key(|episode| Reverse(episode.published_at));
    episodes
}

pub(super) async fn podcast_browse(pool: &PgPool, user: Uuid) -> Result<PodcastBrowse> {
    let mut catalog = catalog(pool, user).await?;
    let total = catalog.len() as i64;
    catalog.retain(|(state, _)| state.subscribed);
    catalog.sort_by_key(|(state, feed)| {
        (
            feed.as_ref().map_or_else(
                || state.feed_url.to_lowercase(),
                |feed| feed.title.to_lowercase(),
            ),
            podcast_id(&state.feed_key),
        )
    });
    let subscriptions = catalog
        .iter()
        .map(|(state, _)| podcast_id(&state.feed_key))
        .collect();
    let mut progress = HashMap::<_, HashMap<_, _>>::new();
    for row in progress_rows(pool, user, None).await? {
        progress
            .entry(row.feed_url)
            .or_default()
            .insert(row.episode_key, row.progress);
    }
    let mut unplayed = Vec::new();
    for (state, feed) in catalog {
        if let Some(feed) = feed {
            let saved = progress.remove(&state.feed_url).unwrap_or_default();
            let podcast_id = podcast_id(&state.feed_key);
            unplayed.extend(
                episodes(&state, feed, saved)
                    .into_iter()
                    .filter(|e| !e.finished())
                    .map(|episode| PodcastPreview {
                        podcast_id,
                        episode,
                    }),
            );
        }
    }
    let in_progress = unplayed
        .iter()
        .filter(|r| r.episode.started().is_some())
        .count() as i64;
    let unplayed_count = unplayed.len() as i64;
    let mut continuing: Vec<_> = unplayed
        .iter()
        .filter(|r| r.episode.started().is_some())
        .collect();
    continuing.sort_by_key(|r| (Reverse(r.episode.started()), r.episode.id));
    let continuing = continuing.into_iter().take(12).cloned().collect();
    unplayed.sort_by_key(|r| Reverse(r.episode.published_at));
    unplayed.truncate(6);
    Ok(PodcastBrowse {
        total,
        subscriptions,
        in_progress,
        unplayed: unplayed_count,
        continuing,
        latest: unplayed,
    })
}

pub(super) async fn podcast_page(
    pool: &PgPool,
    owner: Uuid,
    offset: i64,
    size: i64,
) -> Result<Vec<Podcast>> {
    let mut shows: Vec<_> = catalog(pool, owner)
        .await?
        .into_iter()
        .map(|(state, feed)| state.podcast(feed.as_ref()))
        .collect();
    shows.sort_by_cached_key(|show| (Reverse(show.subscribed), show.title.to_lowercase(), show.id));
    Ok(shows
        .into_iter()
        .skip(offset as usize)
        .take(size as usize)
        .collect())
}

pub(super) async fn existing(pool: &PgPool, owner: Uuid, url: &str) -> Result<Option<Podcast>> {
    let state: Option<FeedState> = sqlx::query_as(
        "SELECT feed_key,feed_url,subscribed FROM podcast_state WHERE account_id=$1 AND feed_url=$2 AND episode_key IS NULL",
    ).bind(owner).bind(url).fetch_optional(pool).await?;
    let Some(state) = state else { return Ok(None) };
    let snapshot = cache::read(&state.feed_key).await;
    Ok(Some(state.podcast(snapshot.as_ref().map(|s| &s.feed))))
}

pub(super) async fn subscription(
    pool: &PgPool,
    owner: Uuid,
    id: Uuid,
    value: bool,
) -> Result<Podcast> {
    let mut tx = pool.begin().await?;
    lock(&mut tx, owner).await?;
    let mut state = owned_feed(&mut *tx, owner, id).await?;
    if state.subscribed != value {
        sqlx::query(
            "UPDATE podcast_state SET subscribed=$3,updated_at=statement_timestamp()
             WHERE account_id=$1 AND feed_url=$2 AND episode_key IS NULL",
        )
        .bind(owner)
        .bind(&state.feed_url)
        .bind(value)
        .execute(&mut *tx)
        .await?;
        crate::http::profile::subscriptions_changed(&mut tx, owner).await?;
    }
    tx.commit().await?;
    state.subscribed = value;
    let snapshot = cache::read(&state.feed_key).await;
    Ok(state.podcast(snapshot.as_ref().map(|s| &s.feed)))
}

pub(super) async fn remove_podcast(pool: &PgPool, owner: Uuid, id: Uuid) -> Result<()> {
    let mut tx = pool.begin().await?;
    lock(&mut tx, owner).await?;
    let state = owned_feed(&mut *tx, owner, id).await?;
    sqlx::query("DELETE FROM podcast_state WHERE account_id=$1 AND feed_url=$2")
        .bind(owner)
        .bind(state.feed_url)
        .execute(&mut *tx)
        .await?;
    crate::http::profile::subscriptions_changed(&mut tx, owner).await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn refresh_url(pool: &PgPool, owner: Uuid, id: Uuid) -> Result<String> {
    let state = owned_feed(pool, owner, id).await?;
    if cache::read(&state.feed_key)
        .await
        .is_some_and(|snapshot| snapshot.recent)
    {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "feed_recently_fetched",
        ));
    }
    Ok(state.feed_url)
}

pub(super) async fn allow_new_podcast(pool: &PgPool, owner: Uuid) -> Result<()> {
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM podcast_state WHERE account_id=$1 AND episode_key IS NULL",
    )
    .bind(owner)
    .fetch_one(pool)
    .await?;
    if count >= PODCAST_LIMIT {
        return Err(full());
    }
    Ok(())
}

pub(super) fn consume_import_slot(owner: Uuid) -> Result<()> {
    let now = Instant::now();
    let mut import_slots = IMPORT_SLOT.lock().map_err(|_| cache::unavailable())?;
    import_slots.retain(|_, expires| *expires > now);
    if import_slots.contains_key(&owner) || import_slots.len() >= 4096 {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "feed_rate_limited",
        ));
    }
    import_slots.insert(owner, now + IMPORT_INTERVAL);
    Ok(())
}

pub(super) async fn save_podcast(
    pool: &PgPool,
    owner: Uuid,
    id: Option<Uuid>,
    url: &str,
    subscribed: Option<bool>,
    feed: Option<Feed>,
) -> Result<Podcast> {
    let mut tx = pool.begin().await?;
    lock(&mut tx, owner).await?;
    let state: FeedState = if let Some(id) = id {
        let state = owned_feed(&mut *tx, owner, id).await?;
        if state.feed_url != url {
            return Err(hidden());
        }
        state
    } else {
        let (feed_key, feed_url, subscribed, changed): (String, String, bool, bool) = sqlx::query_as(
            "INSERT INTO podcast_state AS p(account_id,feed_key,feed_url,subscribed)
             SELECT $1,$2,$3,coalesce($4,true)
             WHERE (SELECT count(*) FROM podcast_state WHERE account_id=$1 AND episode_key IS NULL)<$5
               OR EXISTS(SELECT FROM podcast_state WHERE account_id=$1 AND feed_url=$3 AND episode_key IS NULL)
             ON CONFLICT(account_id,feed_url,episode_key) DO UPDATE
               SET subscribed=coalesce($4,p.subscribed),updated_at=statement_timestamp()
             RETURNING feed_key,feed_url,subscribed,OLD.subscribed IS DISTINCT FROM NEW.subscribed",
        ).bind(owner).bind(feed_key(url)).bind(url).bind(subscribed).bind(PODCAST_LIMIT)
         .fetch_optional(&mut *tx).await?.ok_or_else(full)?;
        if changed {
            crate::http::profile::subscriptions_changed(&mut tx, owner).await?;
        }
        FeedState {
            feed_key,
            feed_url,
            subscribed,
        }
    };
    let feed = if let Some(feed) = feed {
        cache::save(&state.feed_key, feed).await?
    } else {
        cache::read(&state.feed_key)
            .await
            .ok_or_else(cache::unavailable)?
            .feed
    };
    tx.commit().await?;
    Ok(state.podcast(Some(&feed)))
}

async fn episode_records(
    pool: &PgPool,
    owner: Uuid,
    state: &FeedState,
) -> Result<(Feed, HashMap<String, Progress>)> {
    let feed = cache::read(&state.feed_key)
        .await
        .ok_or_else(cache::unavailable)?
        .feed;
    let progress = progress_rows(pool, owner, Some(&state.feed_url))
        .await?
        .into_iter()
        .map(|row| (row.episode_key, row.progress))
        .collect();
    Ok((feed, progress))
}

pub(super) async fn episode_page(
    pool: &PgPool,
    owner: Uuid,
    id: Uuid,
    offset: i64,
    size: i64,
    filter: EpisodeFilter,
) -> Result<Vec<Episode>> {
    let state = owned_feed(pool, owner, id).await?;
    let (feed, progress) = episode_records(pool, owner, &state).await?;
    Ok(episodes(&state, feed, progress)
        .into_iter()
        .filter(|episode| match filter {
            EpisodeFilter::All => true,
            EpisodeFilter::Played => episode.finished(),
            EpisodeFilter::Unplayed => !episode.finished(),
            EpisodeFilter::InProgress => episode.started().is_some(),
        })
        .skip(offset as usize)
        .take(size as usize)
        .collect())
}

pub(super) async fn progress(
    pool: &PgPool,
    owner: Uuid,
    show: Uuid,
    episode: Uuid,
    position: i64,
    finished: bool,
) -> Result<Progress> {
    let mut tx = pool.begin().await?;
    lock(&mut tx, owner).await?;
    let state = owned_feed(&mut *tx, owner, show).await?;
    let saved = cache::read(&state.feed_key)
        .await
        .ok_or_else(cache::unavailable)?
        .feed
        .episodes
        .into_iter()
        .find(|entry| episode_id(&state.feed_key, &entry.source_key) == episode)
        .ok_or_else(hidden)?;
    let progress = sqlx::query_as(
        "INSERT INTO podcast_state(account_id,feed_key,feed_url,episode_key,position_ms,played,updated_at,last_played_at)
         VALUES ($1,$2,$3,$4,$5,$6,statement_timestamp(),statement_timestamp())
         ON CONFLICT(account_id,feed_url,episode_key) DO UPDATE SET
           position_ms=excluded.position_ms,played=excluded.played,updated_at=excluded.updated_at,
           last_played_at=excluded.last_played_at,undo_token=NULL,undo_expires_at=NULL,undo_total=NULL,
           previous_position_ms=NULL,previous_played=NULL,previous_updated_at=NULL,previous_last_played_at=NULL
         RETURNING position_ms,played AS finished,updated_at",
    ).bind(owner).bind(state.feed_key).bind(state.feed_url).bind(saved.source_key).bind(position).bind(finished)
     .fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(progress)
}

pub(super) async fn summary(pool: &PgPool, user: Uuid, show: Uuid) -> Result<ProgressSummary> {
    let state = owned_feed(pool, user, show).await?;
    let (feed, progress) = episode_records(pool, user, &state).await?;
    let podcast = state.podcast(Some(&feed));
    let mut episodes = episodes(&state, feed, progress);
    let total_count = episodes.len() as i64;
    let watched_count = episodes.iter().filter(|e| e.finished()).count() as i64;
    let started_count = episodes.iter().filter(|e| e.started().is_some()).count() as i64;
    episodes.retain(|e| !e.finished());
    episodes.sort_by_key(|e| Reverse(e.started()));
    let next_episode = episodes.into_iter().next();
    let primary = next_episode.as_ref().map(|e| {
        if e.started().is_some() {
            "resume"
        } else {
            "play"
        }
        .to_owned()
    });
    let next = next_episode.as_ref().map(|e| e.id);
    let watch_state = if total_count > 0 && total_count == watched_count {
        "watched"
    } else if started_count + watched_count > 0 {
        "in_progress"
    } else {
        "unwatched"
    }
    .to_owned();
    Ok(ProgressSummary {
        podcast,
        total_count,
        watched_count,
        started_count,
        unplayed_count: total_count - watched_count,
        primary,
        watch_state,
        next,
        next_episode,
    })
}
