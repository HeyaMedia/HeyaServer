//! Public directories: podcasts from Apple, and what the radio stations of
//! radio-browser.info share with them. A request carries only the search, never
//! the account.
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use reqwest::Url;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::{ApiError, Result, Session, kept::Kept, net, store};

pub(super) const RADIO: &str = "https://all.api.radio-browser.info/json/";
const APPLE: &str = "https://itunes.apple.com/";
const PAGE: usize = 60;
const FRESH: Duration = Duration::from_secs(15 * 60);
const MAX_CACHED: usize = 128;

type Answers = HashMap<String, (Instant, Arc<Value>)>;
static ANSWERS: LazyLock<Mutex<Answers>> = LazyLock::new(Mutex::default);

fn unavailable() -> ApiError {
    ApiError::new(StatusCode::BAD_GATEWAY, "directory_unavailable")
}

fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_input")
}

/// Reads a directory address, or the answer it gave within the last 15 minutes.
async fn read(url: Url) -> Result<Arc<Value>> {
    let key = url.to_string();
    if let Some((_, value)) = ANSWERS
        .lock()
        .map_err(|_| unavailable())?
        .get(&key)
        .filter(|(at, _)| at.elapsed() < FRESH)
    {
        return Ok(value.clone());
    }
    let _slot = net::IMPORTS
        .try_acquire()
        .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "feed_import_busy"))?;
    let (_, bytes) = tokio::time::timeout(net::TIMEOUT, net::fetch(url))
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())?;
    let value = Arc::new(serde_json::from_slice(&bytes).map_err(|_| unavailable())?);
    let mut answers = ANSWERS.lock().map_err(|_| unavailable())?;
    answers.retain(|_, (at, _)| at.elapsed() < FRESH);
    if answers.len() >= MAX_CACHED
        && let Some(oldest) = answers
            .iter()
            .min_by_key(|(_, (at, _))| *at)
            .map(|(key, _)| key.clone())
    {
        answers.remove(&oldest);
    }
    answers.insert(key, (Instant::now(), Arc::clone(&value)));
    Ok(value)
}

pub(super) fn address(base: &str, path: &str, query: &[(&str, &str)]) -> Result<Url> {
    let mut url = Url::parse(base)
        .and_then(|base| base.join(path))
        .map_err(|_| unavailable())?;
    url.query_pairs_mut().extend_pairs(query);
    Ok(url)
}

/// Trimmed text that fits the limit of the column it can be saved in.
pub(super) fn words(value: &Value, max: usize) -> Option<String> {
    let text = value.as_str()?.split_whitespace().collect::<Vec<_>>();
    let mut text = text.join(" ");
    text.retain(|c| !c.is_control());
    text.truncate(text.floor_char_boundary(max));
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// The directory writes "The United States Of America".
pub(super) fn country(name: &Value) -> Option<String> {
    let name = words(name, 120)?
        .replace(" Of ", " of ")
        .replace(" And ", " and ");
    Some(name.strip_prefix("The ").unwrap_or(&name).to_owned())
}

/// An address that the server accepts for a stream, a feed or a picture.
fn public(value: &Value) -> Option<String> {
    net::url(value.as_str()?.trim()).ok().map(Into::into)
}

fn search(query: Option<&String>) -> Result<Option<&str>> {
    let query = query.map(|q| q.trim()).filter(|q| !q.is_empty());
    if query.is_some_and(|q| q.len() > 120 || q.contains(char::is_control)) {
        return Err(invalid());
    }
    Ok(query)
}

/// Apple's main podcast categories.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum PodcastCategory {
    Arts,
    Business,
    Comedy,
    Education,
    Fiction,
    Health,
    History,
    Kids,
    Leisure,
    Music,
    News,
    Religion,
    Science,
    Society,
    Sports,
    Technology,
    TrueCrime,
    TvAndFilm,
}

impl PodcastCategory {
    pub(super) const ALL: [Self; 18] = [
        Self::Arts,
        Self::Business,
        Self::Comedy,
        Self::Education,
        Self::Fiction,
        Self::Health,
        Self::History,
        Self::Kids,
        Self::Leisure,
        Self::Music,
        Self::News,
        Self::Religion,
        Self::Science,
        Self::Society,
        Self::Sports,
        Self::Technology,
        Self::TrueCrime,
        Self::TvAndFilm,
    ];

    /// As feeds write it.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Arts => "Arts",
            Self::Business => "Business",
            Self::Comedy => "Comedy",
            Self::Education => "Education",
            Self::Fiction => "Fiction",
            Self::Health => "Health & Fitness",
            Self::History => "History",
            Self::Kids => "Kids & Family",
            Self::Leisure => "Leisure",
            Self::Music => "Music",
            Self::News => "News",
            Self::Religion => "Religion & Spirituality",
            Self::Science => "Science",
            Self::Society => "Society & Culture",
            Self::Sports => "Sports",
            Self::Technology => "Technology",
            Self::TrueCrime => "True Crime",
            Self::TvAndFilm => "TV & Film",
        }
    }

    fn genre(self) -> u16 {
        match self {
            Self::Arts => 1301,
            Self::Business => 1321,
            Self::Comedy => 1303,
            Self::Education => 1304,
            Self::Fiction => 1483,
            Self::Health => 1512,
            Self::History => 1487,
            Self::Kids => 1305,
            Self::Leisure => 1502,
            Self::Music => 1310,
            Self::News => 1489,
            Self::Religion => 1314,
            Self::Science => 1533,
            Self::Society => 1324,
            Self::Sports => 1545,
            Self::Technology => 1318,
            Self::TrueCrime => 1488,
            Self::TvAndFilm => 1309,
        }
    }
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "PodcastCategoryCount")]
pub(super) struct Category {
    id: PodcastCategory,
    name: &'static str,
    /// The account's shows in it.
    podcasts: i64,
}

pub(super) async fn categories(
    session: Session,
    State(pool): State<PgPool>,
) -> Result<Json<Vec<Category>>> {
    let own = store::categories(&pool, session.user).await?;
    Ok(Json(
        PodcastCategory::ALL
            .into_iter()
            .map(|id| Category {
                id,
                name: id.name(),
                podcasts: own.get(id.name()).copied().unwrap_or_default(),
            })
            .collect(),
    ))
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct PodcastQuery {
    /// Words from a show's title or publisher. Without them the answer is the chart.
    q: Option<String>,
    /// The chart's category. A search ignores it.
    category: Option<PodcastCategory>,
    /// The two-letter country of the chart or the search. The default is US.
    country: Option<String>,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub(super) struct DirectoryPodcast {
    title: String,
    publisher: Option<String>,
    feed_url: String,
    #[serde(serialize_with = "crate::http::cover_address")]
    image_url: Option<String>,
    genre: Option<String>,
    episodes: Option<u32>,
    /// Whether the directory calls it explicit. Null when it says nothing.
    explicit: Option<bool>,
    /// The account's show with the same feed.
    saved: Option<Uuid>,
}

fn podcast_rows(value: &Value) -> Vec<DirectoryPodcast> {
    let mut seen = HashSet::new();
    value["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let feed_url = public(&row["feedUrl"])?;
            Some(DirectoryPodcast {
                title: words(&row["collectionName"], 240)?,
                publisher: words(&row["artistName"], 240),
                image_url: public(&row["artworkUrl600"]),
                genre: words(&row["primaryGenreName"], 120),
                episodes: row["trackCount"]
                    .as_u64()
                    .and_then(|count| u32::try_from(count).ok())
                    .filter(|count| *count > 0),
                explicit: match row["collectionExplicitness"].as_str() {
                    Some("explicit") => Some(true),
                    Some("notExplicit" | "cleaned") => Some(false),
                    _ => None,
                },
                saved: None,
                feed_url,
            })
        })
        .filter(|show| seen.insert(show.feed_url.clone()))
        .collect()
}

/// The chart's shows by Apple ID. It names no feeds, so a lookup follows.
fn chart_ids(value: &Value) -> Vec<String> {
    let entries = &value["feed"]["entry"];
    let entries = entries
        .as_array()
        .map_or(std::slice::from_ref(entries), Vec::as_slice);
    entries
        .iter()
        .filter_map(|entry| entry["id"]["attributes"]["im:id"].as_str())
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        .take(PAGE)
        .map(str::to_owned)
        .collect()
}

pub(super) async fn podcasts(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<PodcastQuery>,
) -> Result<Json<Vec<DirectoryPodcast>>> {
    let country = query.country.as_deref().filter(|code| !code.is_empty());
    let country = country.unwrap_or("us").to_ascii_lowercase();
    if country.len() != 2 || !country.bytes().all(|b| b.is_ascii_lowercase()) {
        return Err(invalid());
    }
    let size = PAGE.to_string();
    let answer = if let Some(q) = search(query.q.as_ref())? {
        let fields = [
            ("media", "podcast"),
            ("country", &country),
            ("limit", &size),
            ("term", q),
        ];
        read(address(APPLE, "search", &fields)?).await?
    } else {
        let genre = query
            .category
            .map(|category| format!("/genre={}", category.genre()))
            .unwrap_or_default();
        let path = format!("{country}/rss/toppodcasts/limit={PAGE}{genre}/json");
        let ids = chart_ids(&*read(address(APPLE, &path, &[])?).await?).join(",");
        if ids.is_empty() {
            return Ok(Json(Vec::new()));
        }
        read(address(
            APPLE,
            "lookup",
            &[("country", &country), ("id", &ids)],
        )?)
        .await?
    };
    let mut items = podcast_rows(&answer);
    // The same rule as `podcast_ceiling` in the database.
    let age = session.rights.age;
    items.retain(|item| match (age.max_age, item.explicit) {
        (None, _) | (_, Some(false)) => true,
        (_, Some(true)) => false,
        (_, None) => age.show_unrated,
    });
    let urls: Vec<_> = items.iter().map(|item| item.feed_url.as_str()).collect();
    let saved: HashMap<String, String> = sqlx::query_as(
        "SELECT feed_url,feed_key FROM podcast_state
         WHERE account_id=$1 AND feed_url=ANY($2) AND episode_key IS NULL",
    )
    .bind(session.user)
    .bind(urls)
    .fetch_all(&pool)
    .await?
    .into_iter()
    .collect();
    for item in &mut items {
        item.saved = saved.get(&item.feed_url).map(|key| store::podcast_id(key));
    }
    Ok(Json(items))
}

/// The directory counts clicks to rank its stations.
static CLICKS: Kept<()> = Kept::new(Duration::from_secs(60), 256);

#[derive(Deserialize, JsonSchema)]
pub(super) struct ClickPath {
    stationuuid: Uuid,
}

/// Report that a station was played. The directory gets the station's ID and
/// nothing about the account.
pub(super) async fn click(
    _: Session,
    State(pool): State<PgPool>,
    Path(ClickPath { stationuuid }): Path<ClickPath>,
) -> Result<StatusCode> {
    super::catalog::want_https(&pool, &[stationuuid]).await?;
    CLICKS
        .read(&stationuuid.to_string(), async || {
            let url = address(RADIO, &format!("url/{stationuuid}"), &[])?;
            let _slot = net::IMPORTS
                .try_acquire()
                .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "feed_import_busy"))?;
            tokio::time::timeout(net::TIMEOUT, net::fetch(url))
                .await
                .map_err(|_| unavailable())?
                .map_err(|_| unavailable())?;
            Ok::<_, ApiError>(())
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_podcast_results_and_charts() {
        let rows = podcast_rows(&json!({"results": [
            {"collectionName": "History", "artistName": "Someone", "trackCount": 12,
             "collectionExplicitness": "explicit",
             "feedUrl": "https://feeds.example.com/history", "primaryGenreName": "History",
             "artworkUrl600": "https://images.example.com/600.jpg"},
            {"collectionName": "No feed"}
        ]}));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].episodes, Some(12));
        assert_eq!(rows[0].explicit, Some(true));
        let entry = |id: &str| json!({"id": {"attributes": {"im:id": id}}});
        assert_eq!(
            chart_ids(&json!({"feed": {"entry": [entry("12"), entry("x"), entry("34")]}})),
            ["12", "34"]
        );
        assert_eq!(chart_ids(&json!({"feed": {"entry": entry("12")}})), ["12"]);
        assert!(chart_ids(&json!({"feed": {}})).is_empty());
    }
}
