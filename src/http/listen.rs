//! Personal internet radio and podcast sources.
mod catalog;
pub mod chapters;
pub mod directory;
pub mod feed;
mod feeds;
mod files;
mod icons;
mod kept;
mod net;
pub mod nowplaying;
pub mod plays;
pub mod preview;
pub mod radio;
pub mod stations;
pub mod store;
pub mod undo;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use reqwest::Url;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    ApiError, bulk,
    client::{Identity, Session, address_source, hidden},
};
pub(crate) use catalog::follow as keep_stations;
pub(crate) use feeds::follow as keep_podcasts;
pub use icons::{addresses as logo_addresses, icon as home_icon, station as logo_of};
pub use net::{direct, picture, picture_host};
pub use radio::Station;
pub use store::{Arrival, EpisodeRef, arrival, episode_id, episode_ref, podcast_id};
pub use store::{Episode, Podcast, Progress};
pub use undo::{bulk_mark, bulk_restore};

type Result<T> = std::result::Result<T, ApiError>;

#[derive(Deserialize, JsonSchema)]
pub struct Paging {
    limit: Option<i64>,
    offset: Option<i64>,
    browse: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct PodcastPaging {
    limit: Option<i64>,
    offset: Option<i64>,
    browse: Option<bool>,
    /// Only the shows whose feed names this category.
    category: Option<directory::PodcastCategory>,
}

#[derive(Deserialize, JsonSchema)]
pub struct EpisodePaging {
    limit: Option<i64>,
    offset: Option<i64>,
    filter: Option<EpisodeFilter>,
    /// The default is `recent` for episodes in progress, and `newest` for others.
    order: Option<EpisodeOrder>,
    /// Words from the title or the text.
    q: Option<String>,
}

#[derive(Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum EpisodeOrder {
    #[default]
    Newest,
    Oldest,
    /// The last played first.
    Recent,
}

#[derive(Clone, Copy, Default, PartialEq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum EpisodeFilter {
    #[default]
    All,
    Played,
    Unplayed,
    InProgress,
    /// Came after the account began to follow the show, neither started nor heard.
    New,
}

/// The first item of a page and how many it holds.
fn limits(offset: Option<i64>, limit: Option<i64>) -> Result<(i64, i64)> {
    let limit = limit.unwrap_or(50);
    let offset = offset.unwrap_or_default();
    if !(1..=100).contains(&limit) || !(0..=100_000).contains(&offset) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_page"));
    }
    Ok((offset, limit))
}

impl EpisodePaging {
    fn wanted(self, usual: EpisodeOrder) -> Result<store::Wanted> {
        let (offset, limit) = limits(self.offset, self.limit)?;
        let words: Vec<_> = self
            .q
            .iter()
            .flat_map(|q| q.split_whitespace())
            .map(str::to_owned)
            .collect();
        if words.len() > 8 || words.iter().any(|word| word.len() > 120) {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_input"));
        }
        Ok(store::Wanted {
            offset,
            limit,
            filter: self.filter.unwrap_or_default(),
            order: self.order.unwrap_or(usual),
            words,
        })
    }
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "{T}Page")]
pub struct Page<T> {
    items: Vec<T>,
    next_offset: Option<i64>,
    /// How many items all pages hold. Only episodes have it.
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    radio: Option<radio::RadioBrowse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    podcasts: Option<store::PodcastBrowse>,
}

impl<T> Page<T> {
    fn new(mut items: Vec<T>, offset: i64, limit: i64) -> Json<Self> {
        let next_offset = (items.len() > limit as usize).then_some(offset + limit);
        items.truncate(limit as usize);
        Json(Self {
            items,
            next_offset,
            total: None,
            radio: None,
            podcasts: None,
        })
    }

    fn counted((items, total): (Vec<T>, i64), wanted: &store::Wanted) -> Json<Self> {
        let next = wanted.offset + wanted.limit;
        Json(Self {
            items,
            next_offset: (next < total).then_some(next),
            total: Some(total),
            radio: None,
            podcasts: None,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StationInput {
    title: String,
    stream_url: String,
    genre: Option<String>,
    description: Option<String>,
    country: Option<String>,
    /// The public address of the station's logo.
    image_url: Option<String>,
    favorite: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FavoriteInput {
    favorite: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PodcastInput {
    feed_url: String,
    subscribed: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionInput {
    subscribed: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct EpisodePath {
    id: Uuid,
    episode_id: Uuid,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PodcastProgressInput")]
pub struct ProgressInput {
    position_ms: i64,
    finished: bool,
}

fn text(value: String, max: usize) -> Result<String> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > max
        || value.contains(|c: char| c.is_control() && c != '\n')
    {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_input"));
    }
    Ok(value.into())
}

fn invalid_source() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_source_url")
}

fn source_url(raw: &str) -> Result<Url> {
    net::url(raw).map_err(|_| invalid_source())
}

/// The picture to keep for a station. An answer of ours may come back, and
/// then the source behind it is kept.
fn picture_url(value: Option<String>) -> Result<Option<String>> {
    value
        .map(|value| {
            let value = match address_source(&value) {
                Some(source) => source.ok_or_else(invalid_source)?,
                None => value,
            };
            if icons::station(&value).is_some() {
                return Ok(value);
            }
            source_url(&value).map(String::from)
        })
        .transpose()
}

fn stream_url(raw: &str) -> Result<Url> {
    net::stream(raw).map_err(|_| invalid_source())
}

async fn load_feed(user: Uuid, url: Url) -> Result<feed::Feed> {
    let _slot = net::IMPORTS
        .try_acquire()
        .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "feed_import_busy"))?;
    store::consume_import_slot(user)?;
    import_feed(url).await
}

/// Read one feed for browsing, which has its own limit for each account.
async fn fetch_feed(url: Url) -> Result<feed::Feed> {
    let _slot = net::IMPORTS
        .try_acquire()
        .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "feed_import_busy"))?;
    import_feed(url).await
}

async fn import_feed(url: Url) -> Result<feed::Feed> {
    tokio::time::timeout(net::TIMEOUT, feed::import(url))
        .await
        .map_err(|_| ApiError::new(StatusCode::GATEWAY_TIMEOUT, "feed_timeout"))?
        .map_err(|e| match e {
            feed::Error::Invalid => ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_feed"),
            feed::Error::Fetch(net::Error::TooLarge) => {
                ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "feed_too_large")
            }
            feed::Error::Fetch(_) => ApiError::new(StatusCode::BAD_GATEWAY, "feed_unavailable"),
        })
}

pub async fn stations(
    session: Session,
    State(pool): State<PgPool>,
    Query(page): Query<Paging>,
) -> Result<Json<Page<Station>>> {
    let browse = page.browse.unwrap_or(false);
    let (offset, limit) = limits(page.offset, page.limit)?;
    let mut result = Page::new(
        radio::station_page(&pool, session.user, offset, limit + 1).await?,
        offset,
        limit,
    );
    if browse && offset == 0 {
        result.radio = Some(radio::radio_browse(&pool, session.user).await?);
    }
    Ok(result)
}

pub async fn add_station(
    session: Session,
    State(pool): State<PgPool>,
    Json(mut input): Json<StationInput>,
) -> Result<Json<Station>> {
    input.title = text(input.title, 240)?;
    input.genre = input
        .genre
        .take()
        .filter(|v| !v.trim().is_empty())
        .map(|value| text(value, 120))
        .transpose()?;
    input.description = input
        .description
        .take()
        .filter(|v| !v.trim().is_empty())
        .map(|value| text(value, 4000))
        .transpose()?;
    input.country = input
        .country
        .take()
        .filter(|v| !v.trim().is_empty())
        .map(|value| text(value, 120))
        .transpose()?;
    input.image_url = picture_url(input.image_url.take())?;
    let url = net::typed_stream(&input.stream_url).map_err(|_| invalid_source())?;
    Ok(Json(
        radio::save_station(&pool, session.user, url.as_str(), input).await?,
    ))
}

pub async fn favorite(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<FavoriteInput>,
) -> Result<Json<Station>> {
    Ok(Json(
        radio::favorite(&pool, session.user, id, input.favorite).await?,
    ))
}

pub async fn remove_station(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode> {
    radio::remove_station(&pool, session.user, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn podcasts(
    session: Session,
    State(pool): State<PgPool>,
    Query(page): Query<PodcastPaging>,
) -> Result<Json<Page<Podcast>>> {
    let browse = page.browse.unwrap_or(false);
    let (offset, limit) = limits(page.offset, page.limit)?;
    let mut result = Page::new(
        store::podcast_page(&pool, session.user, offset, limit + 1, page.category).await?,
        offset,
        limit,
    );
    if browse && offset == 0 {
        result.podcasts = Some(store::podcast_browse(&pool, session.user).await?);
    }
    Ok(result)
}

pub async fn add_podcast(
    session: Session,
    State(pool): State<PgPool>,
    Json(input): Json<PodcastInput>,
) -> Result<Json<Podcast>> {
    let url = source_url(&input.feed_url)?;
    if let Some(existing) = store::existing(&pool, session.user, url.as_str()).await? {
        return Ok(Json(match input.subscribed {
            Some(value) => store::subscription(&pool, session.user, existing.id, value).await?,
            None => existing,
        }));
    }
    store::allow_new_podcast(&pool, session.user).await?;
    let key = feeds::key(&url);
    if !feeds::recent(&pool, &key, std::time::Duration::from_secs(600)).await? {
        let feed = load_feed(session.user, url.clone()).await?;
        feeds::save(&pool, &key, url.as_str(), feed, false).await?;
    }
    // The age limit may close it.
    store::podcast(&pool, session.user, &key).await?;
    Ok(Json(
        store::save_podcast(&pool, session.user, None, url.as_str(), input.subscribed).await?,
    ))
}

pub async fn subscription(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<SubscriptionInput>,
) -> Result<Json<Podcast>> {
    Ok(Json(
        store::subscription(&pool, session.user, id, input.subscribed).await?,
    ))
}

pub async fn remove_podcast(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode> {
    store::remove_podcast(&pool, session.user, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn refresh(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Podcast>> {
    let state = store::refresh_state(&pool, session.user, id).await?;
    let url = source_url(&state.feed_url)?;
    let feed = load_feed(session.user, url).await?;
    feeds::save(&pool, &state.feed_key, &state.feed_url, feed, false).await?;
    Ok(Json(
        store::save_podcast(&pool, session.user, Some(id), &state.feed_url, None).await?,
    ))
}

pub async fn episodes(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(page): Query<EpisodePaging>,
) -> Result<Json<Page<Episode>>> {
    let wanted = page.wanted(EpisodeOrder::Newest)?;
    let show = store::owned_feed(&pool, session.user, id).await?;
    let page =
        store::episode_page(&pool, session.user, &show.feed_key, &show.feed_url, &wanted).await?;
    Ok(Page::counted(page, &wanted))
}

/// Empty when the episode has none.
#[derive(Serialize, JsonSchema)]
#[schemars(rename = "PodcastChapters")]
pub struct Chapters {
    items: Vec<Chapter>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "PodcastChapter")]
struct Chapter {
    /// Where it starts. It ends where the next one starts.
    start_ms: i32,
    title: String,
}

pub async fn episode_chapters(
    session: Session,
    State(pool): State<PgPool>,
    Path(EpisodePath { id, episode_id }): Path<EpisodePath>,
) -> Result<Json<Chapters>> {
    let mut conn = pool.acquire().await?;
    episode_ref(&mut conn, session.user, episode_id)
        .await?
        .filter(|episode| podcast_id(&episode.feed_key) == id)
        .ok_or_else(hidden)?;
    drop(conn);
    let items = chapters::of(&pool, episode_id).await?;
    Ok(Json(Chapters { items }))
}

pub async fn all_episodes(
    session: Session,
    State(pool): State<PgPool>,
    Query(page): Query<EpisodePaging>,
) -> Result<Json<Page<store::Listed>>> {
    let usual = match page.filter {
        Some(EpisodeFilter::InProgress) => EpisodeOrder::Recent,
        _ => EpisodeOrder::Newest,
    };
    let wanted = page.wanted(usual)?;
    let page = store::listed(&pool, session.user, &wanted).await?;
    Ok(Page::counted(page, &wanted))
}

pub async fn progress(
    session: Session,
    State(pool): State<PgPool>,
    Path(EpisodePath { id, episode_id }): Path<EpisodePath>,
    Json(input): Json<ProgressInput>,
) -> Result<Json<Progress>> {
    if !(0..=604800000).contains(&input.position_ms) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_progress"));
    }
    Ok(Json(
        store::progress(
            &pool,
            session.user,
            id,
            episode_id,
            input.position_ms,
            input.finished,
        )
        .await?,
    ))
}

#[derive(Deserialize, JsonSchema)]
pub struct ShowQuery {
    #[serde(default)]
    return_item: bool,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "PodcastPlayed")]
pub struct Played {
    #[serde(flatten)]
    change: bulk::Change,
    #[serde(flatten)]
    show: Option<store::ProgressSummary>,
}

pub async fn played(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(query): Query<ShowQuery>,
    Json(input): Json<bulk::Watched>,
) -> Result<Json<Played>> {
    let change = bulk::apply(
        &pool,
        session.user,
        id,
        bulk::Scope::Podcast,
        input.finished,
    )
    .await?;
    let show = if query.return_item {
        Some(store::summary(&pool, session.user, id).await?)
    } else {
        None
    };
    Ok(Json(Played { change, show }))
}

pub async fn show(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<store::ProgressSummary>> {
    Ok(Json(store::summary(&pool, session.user, id).await?))
}
