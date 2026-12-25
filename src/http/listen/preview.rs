//! Read a podcast before following it. Its feed goes into the same tables as a
//! followed one, and leaves them when nobody follows it.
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
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::{ApiError, Result, Session, feeds, fetch_feed, source_url, store};

/// Feeds that one account may read in a minute while browsing.
const READS: usize = 20;
/// A feed that was read within this time is not read again.
const FRESH: Duration = Duration::from_secs(10 * 60);
static RECENT: LazyLock<Mutex<HashMap<Uuid, Vec<Instant>>>> = LazyLock::new(Default::default);

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "PodcastPreviewFeed")]
pub(super) struct PreviewFeed {
    #[serde(flatten)]
    podcast: store::Podcast,
    /// The account's show with the same feed.
    saved: Option<Uuid>,
    /// A page of episodes, newest first.
    episodes: Vec<store::Episode>,
    total: i64,
    next_offset: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct FeedQuery {
    /// The public HTTPS address of the feed.
    feed_url: String,
    /// The first episode of the page.
    offset: Option<i64>,
    /// Episodes on a page, from 1 to 100. The default is 20.
    limit: Option<i64>,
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
    let (offset, limit) = super::limits(query.offset, query.limit.or(Some(20)))?;
    let key = feeds::key(&url);
    if !feeds::recent(&pool, &key, FRESH).await? {
        allow(session.user)?;
        let feed = fetch_feed(url.clone()).await?;
        feeds::save(&pool, &key, url.as_str(), feed, false).await?;
    }
    let podcast = store::podcast(&pool, session.user, &key).await?;
    let wanted = store::Wanted {
        offset,
        limit,
        ..Default::default()
    };
    let (episodes, total) =
        store::episode_page(&pool, session.user, &key, url.as_str(), &wanted).await?;
    let next = offset + limit;
    Ok(Json(PreviewFeed {
        saved: store::existing(&pool, session.user, url.as_str())
            .await?
            .map(|show| show.id),
        podcast,
        episodes,
        total,
        next_offset: (next < total).then_some(next),
    }))
}
