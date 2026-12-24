//! Read a podcast before following it. Nothing is stored in the database, and a
//! subscription that follows soon uses the same copy of the feed.
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use reqwest::Url;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::{ApiError, Result, Session, feed::Feed, fetch_feed, kept::Kept, source_url, store};

const EPISODES: usize = 20;
/// Feeds that one account may read in a minute while browsing.
const READS: usize = 20;
static FEEDS: Kept<Feed> = Kept::new(Duration::from_secs(10 * 60), 32);
static RECENT: LazyLock<Mutex<HashMap<Uuid, Vec<Instant>>>> = LazyLock::new(Default::default);

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "PodcastPreviewFeed")]
pub(super) struct PreviewFeed {
    title: String,
    publisher: String,
    summary: String,
    feed_url: String,
    #[serde(serialize_with = "crate::http::cover_address")]
    image_url: Option<String>,
    language: Option<String>,
    /// The account's show with the same feed.
    saved: Option<Uuid>,
    /// The latest episodes, newest first. At most 20.
    episodes: Vec<PreviewEpisode>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "PodcastPreviewEpisode")]
struct PreviewEpisode {
    /// The ID that the episode has once the show is saved.
    id: Uuid,
    title: String,
    summary: String,
    published_at: Option<DateTime<Utc>>,
    duration_seconds: Option<i32>,
    audio_url: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct FeedQuery {
    /// The public HTTPS address of the feed.
    feed_url: String,
}

/// The copy of a feed that was read while browsing.
pub(super) fn copy(url: &Url) -> Option<Feed> {
    FEEDS.get(url.as_str()).map(|feed| (*feed).clone())
}

fn allow(user: Uuid) -> Result<()> {
    let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
    let minute = Duration::from_secs(60);
    recent.retain(|_, reads| reads.last().is_some_and(|at| at.elapsed() < minute));
    let reads = recent.entry(user).or_default();
    reads.retain(|at| at.elapsed() < minute);
    if reads.len() >= READS {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "feed_rate_limited",
        ));
    }
    reads.push(Instant::now());
    Ok(())
}

pub(super) async fn preview(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<FeedQuery>,
) -> Result<Json<PreviewFeed>> {
    let url = source_url(&query.feed_url)?;
    let feed = FEEDS
        .read(url.clone().as_str(), async || {
            allow(session.user)?;
            fetch_feed(url.clone()).await
        })
        .await?;
    let key = store::feed_key(url.as_str());
    let saved = store::existing(&pool, session.user, url.as_str()).await?;
    let mut episodes: Vec<_> = feed.episodes.iter().collect();
    episodes.sort_by_key(|entry| std::cmp::Reverse(entry.published_at));
    Ok(Json(PreviewFeed {
        title: feed.title.clone(),
        publisher: feed.publisher.clone(),
        summary: feed.summary.clone(),
        feed_url: url.to_string(),
        image_url: feed.image_url.as_ref().map(ToString::to_string),
        language: feed.language.clone(),
        saved: saved.map(|show| show.id),
        episodes: episodes
            .into_iter()
            .take(EPISODES)
            .map(|entry| PreviewEpisode {
                id: store::episode_id(&key, &entry.source_key),
                title: entry.title.clone(),
                summary: entry.summary.clone(),
                published_at: entry.published_at,
                duration_seconds: entry.duration_seconds,
                audio_url: entry.audio_url.clone(),
            })
            .collect(),
    }))
}
