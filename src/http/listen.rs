//! Personal internet radio and podcast sources.
pub mod catalog;
pub mod chapters;
pub mod directory;
pub mod feed;
pub mod feeds;
mod files;
mod icons;
pub mod kept;
pub mod net;
pub mod radio;
pub mod store;
pub mod undo;

use axum::http::StatusCode;
use reqwest::Url;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    ApiError,
    client::{Session, address_source, hidden},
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

#[derive(Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeOrder {
    #[default]
    Newest,
    Oldest,
    /// The last played first.
    Recent,
}

#[derive(Clone, Copy, Default, PartialEq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeFilter {
    #[default]
    All,
    Played,
    Unplayed,
    InProgress,
    /// Came after the account began to follow the show, neither started nor heard.
    New,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StationInput {
    pub title: String,
    pub stream_url: String,
    pub genre: Option<String>,
    pub description: Option<String>,
    pub country: Option<String>,
    /// The public address of the station's logo.
    pub image_url: Option<String>,
    pub favorite: Option<bool>,
}

pub fn text(value: String, max: usize) -> Result<String> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > max
        || value.contains(|c: char| c.is_control() && c != '\n')
    {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_input"));
    }
    Ok(value.into())
}

pub fn invalid_source() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_source_url")
}

pub fn source_url(raw: &str) -> Result<Url> {
    net::url(raw).map_err(|_| invalid_source())
}

/// The picture to keep for a station. An answer of ours may come back, and
/// then the source behind it is kept.
pub fn picture_url(value: Option<String>) -> Result<Option<String>> {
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

pub fn stream_url(raw: &str) -> Result<Url> {
    net::stream(raw).map_err(|_| invalid_source())
}

pub async fn load_feed(user: Uuid, url: Url) -> Result<feed::Feed> {
    let _slot = net::IMPORTS
        .try_acquire()
        .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "feed_import_busy"))?;
    store::consume_import_slot(user)?;
    import_feed(url).await
}

/// Read one feed for browsing, which has its own limit for each account.
pub async fn fetch_feed(url: Url) -> Result<feed::Feed> {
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

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "PodcastChapter")]
pub struct Chapter {
    /// Where it starts. It ends where the next one starts.
    start_ms: i32,
    title: String,
}
