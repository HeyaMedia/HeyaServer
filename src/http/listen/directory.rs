//! Public directories: radio stations from radio-browser.info and podcasts from
//! Apple. A request carries only the search, never the account.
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

const RADIO: &str = "https://all.api.radio-browser.info/json/";
const APPLE: &str = "https://itunes.apple.com/";
const PAGE: usize = 60;
const MAX_OFFSET: usize = 1200;
const MAX_COUNTRIES: usize = 250;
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

fn address(base: &str, path: &str, query: &[(&str, &str)]) -> Result<Url> {
    let mut url = Url::parse(base)
        .and_then(|base| base.join(path))
        .map_err(|_| unavailable())?;
    url.query_pairs_mut().extend_pairs(query);
    Ok(url)
}

/// Trimmed text that fits the limit of the column it can be saved in.
fn words(value: &Value, max: usize) -> Option<String> {
    let text = value.as_str()?.split_whitespace().collect::<Vec<_>>();
    let mut text = text.join(" ");
    text.retain(|c| !c.is_control());
    text.truncate(text.floor_char_boundary(max));
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// The directory writes "The United States Of America".
fn country(name: &Value) -> Option<String> {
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

#[derive(Deserialize, JsonSchema)]
pub(super) struct DirectoryStationQuery {
    /// Part of a station's name.
    q: Option<String>,
    /// A genre or another tag, such as "jazz".
    tag: Option<String>,
    /// A two-letter country code.
    country: Option<String>,
    offset: Option<usize>,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub(super) struct DirectoryStation {
    /// The directory's ID, for reporting that the station was played.
    stationuuid: Option<Uuid>,
    title: String,
    stream_url: String,
    genre: Option<String>,
    country: Option<String>,
    language: Option<String>,
    codec: Option<String>,
    bitrate_kbps: Option<u32>,
    #[serde(serialize_with = "crate::http::cover_address")]
    image_url: Option<String>,
    /// The account's station with the same stream.
    saved: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct StationDirectory {
    items: Vec<DirectoryStation>,
    next_offset: Option<usize>,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub(super) struct DirectoryCountry {
    code: String,
    name: String,
    stations: u64,
}

/// Names that say what a station plays. Tags also hold places, owners and slogans.
const GENRES: [&str; 38] = [
    "pop",
    "rock",
    "news",
    "jazz",
    "classical",
    "electronic",
    "dance",
    "house",
    "techno",
    "trance",
    "oldies",
    "60s",
    "70s",
    "80s",
    "90s",
    "hip hop",
    "hip-hop",
    "rap",
    "rnb",
    "country",
    "ambient",
    "chillout",
    "lounge",
    "metal",
    "blues",
    "soul",
    "funk",
    "reggae",
    "folk",
    "latin",
    "talk",
    "sports",
    "christmas",
    "christian",
    "public radio",
    "top 40",
    "hits",
    "alternative",
];

/// The most telling tag, with a capital letter. A tag that only names the
/// station's country says nothing about what it plays.
fn genre(tags: &Value, places: &[String]) -> Option<String> {
    let tags = words(tags, 4000)?;
    let tags = tags
        .split(',')
        .map(str::trim)
        .filter(|tag| !tag.is_empty() && tag.len() <= 110)
        .filter(|tag| !places.contains(&tag.to_lowercase()));
    let tag = tags
        .clone()
        .find(|tag| {
            let tag = tag.to_lowercase();
            GENRES.contains(&tag.as_str()) || tag.split(' ').any(|word| GENRES.contains(&word))
        })
        .or_else(|| tags.clone().next())?;
    let mut letters = tag.chars();
    let first = letters.next()?;
    Some(first.to_uppercase().chain(letters).collect())
}

fn station(row: &Value) -> Option<DirectoryStation> {
    let first = |value: &Value, max| {
        words(value, 4000)?
            .split(',')
            .map(str::trim)
            .find(|part| !part.is_empty() && part.len() <= max)
            .map(str::to_owned)
    };
    let country = country(&row["country"]);
    let places: Vec<_> = country
        .iter()
        .cloned()
        .chain(words(&row["country"], 120))
        .map(|name| name.to_lowercase())
        .collect();
    Some(DirectoryStation {
        stationuuid: row["stationuuid"].as_str().and_then(|id| id.parse().ok()),
        title: words(&row["name"], 240)?,
        stream_url: public(&row["url_resolved"]).or_else(|| public(&row["url"]))?,
        genre: genre(&row["tags"], &places),
        country,
        language: first(&row["language"], 120),
        codec: words(&row["codec"], 24).filter(|codec| codec != "UNKNOWN"),
        bitrate_kbps: row["bitrate"]
            .as_u64()
            .and_then(|rate| u32::try_from(rate).ok())
            .filter(|rate| (1..=9999).contains(rate)),
        image_url: public(&row["favicon"]),
        saved: None,
    })
}

fn station_rows(value: &Value) -> Vec<DirectoryStation> {
    let mut seen = HashSet::new();
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(station)
        .filter(|station| seen.insert(station.stream_url.clone()))
        .collect()
}

pub(super) async fn stations(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<DirectoryStationQuery>,
) -> Result<Json<StationDirectory>> {
    let offset = query.offset.unwrap_or_default();
    let country = query.country.as_deref().filter(|code| !code.is_empty());
    if offset > MAX_OFFSET
        || country.is_some_and(|c| c.len() != 2 || !c.bytes().all(|b| b.is_ascii_alphabetic()))
    {
        return Err(invalid());
    }
    let (from, size) = (offset.to_string(), PAGE.to_string());
    // Only secure streams play in Heya. The most played come first.
    let mut fields = vec![
        ("is_https", "true"),
        ("hidebroken", "true"),
        ("order", "clickcount"),
        ("reverse", "true"),
        ("limit", &size),
        ("offset", &from),
    ];
    fields.extend(search(query.q.as_ref())?.map(|q| ("name", q)));
    fields.extend(search(query.tag.as_ref())?.map(|tag| ("tag", tag)));
    fields.extend(country.map(|code| ("countrycode", code)));
    let answer = read(address(RADIO, "stations/search", &fields)?).await?;
    let mut items = station_rows(&answer);
    let urls: Vec<_> = items.iter().map(|item| item.stream_url.as_str()).collect();
    let saved: HashMap<String, Uuid> = sqlx::query_as(
        "SELECT stream_url,id FROM radio_stations WHERE account_id=$1 AND stream_url=ANY($2)",
    )
    .bind(session.user)
    .bind(urls)
    .fetch_all(&pool)
    .await?
    .into_iter()
    .collect();
    for item in &mut items {
        item.saved = saved.get(&item.stream_url).copied();
    }
    let more = answer.as_array().is_some_and(|rows| rows.len() == PAGE);
    Ok(Json(StationDirectory {
        items,
        next_offset: (more && offset + PAGE <= MAX_OFFSET).then_some(offset + PAGE),
    }))
}

fn country_rows(value: &Value) -> Vec<DirectoryCountry> {
    let mut countries: Vec<_> = value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            Some(DirectoryCountry {
                code: words(&row["iso_3166_1"], 2).filter(|code| code.len() == 2)?,
                name: country(&row["name"])?,
                stations: row["stationcount"].as_u64().filter(|count| *count > 0)?,
            })
        })
        .collect();
    countries.sort_by(|a, b| b.stations.cmp(&a.stations).then(a.name.cmp(&b.name)));
    countries.truncate(MAX_COUNTRIES);
    countries
}

pub(super) async fn countries(_: Session) -> Result<Json<Vec<DirectoryCountry>>> {
    let answer = read(address(RADIO, "countries", &[("hidebroken", "true")])?).await?;
    Ok(Json(country_rows(&answer)))
}

/// Apple's main podcast categories.
#[derive(Clone, Copy, Deserialize, JsonSchema)]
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
    Path(ClickPath { stationuuid }): Path<ClickPath>,
) -> Result<StatusCode> {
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
    fn keeps_only_stations_the_player_can_open() {
        let rows = station_rows(&json!([
            {"name": " Jazz\tLounge ", "url_resolved": "https://radio.example.com/jazz",
             "tags": ",smooth jazz,lounge", "country": "Denmark", "language": "danish,english",
             "codec": "UNKNOWN", "bitrate": 0, "favicon": "http://radio.example.com/icon.png"},
            {"name": "Same stream", "url_resolved": "https://radio.example.com/jazz"},
            {"name": "Other port", "url_resolved": "https://radio.example.com:8443/live"},
            {"name": "Moved", "url_resolved": "", "url": "https://radio.example.com/old",
             "tags": "généraliste,rock", "codec": "MP3", "bitrate": 128},
            {"name": "", "url_resolved": "https://radio.example.com/unnamed"}
        ]));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].title, "Jazz Lounge");
        assert_eq!(rows[0].genre.as_deref(), Some("Smooth jazz"));
        assert_eq!(rows[0].language.as_deref(), Some("danish"));
        assert_eq!((&rows[0].codec, rows[0].bitrate_kbps), (&None, None));
        assert_eq!(rows[0].image_url, None);
        assert_eq!(rows[1].stream_url, "https://radio.example.com/old");
        assert_eq!(rows[1].genre.as_deref(), Some("Rock"));
        assert_eq!(rows[1].bitrate_kbps, Some(128));
        assert!(station_rows(&json!({"error": "busy"})).is_empty());
    }

    #[test]
    fn orders_countries_by_stations() {
        let rows = country_rows(&json!([
            {"name": "Denmark", "iso_3166_1": "DK", "stationcount": 90},
            {"name": "", "iso_3166_1": "XX", "stationcount": 900},
            {"name": "The Isle Of Man", "iso_3166_1": "IM", "stationcount": 5000}
        ]));
        let codes: Vec<_> = rows.iter().map(|row| row.code.as_str()).collect();
        assert_eq!(codes, ["IM", "DK"]);
        assert_eq!(rows[0].name, "Isle of Man");
    }

    #[test]
    fn reads_podcast_results_and_charts() {
        let rows = podcast_rows(&json!({"results": [
            {"collectionName": "History", "artistName": "Someone", "trackCount": 12,
             "feedUrl": "https://feeds.example.com/history", "primaryGenreName": "History",
             "artworkUrl600": "https://images.example.com/600.jpg"},
            {"collectionName": "No feed"}
        ]}));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].episodes, Some(12));
        let entry = |id: &str| json!({"id": {"attributes": {"im:id": id}}});
        assert_eq!(
            chart_ids(&json!({"feed": {"entry": [entry("12"), entry("x"), entry("34")]}})),
            ["12", "34"]
        );
        assert_eq!(chart_ids(&json!({"feed": {"entry": entry("12")}})), ["12"]);
        assert!(chart_ids(&json!({"feed": {}})).is_empty());
    }
}
