//! The weather for the radio host, from Open-Meteo: free for private use and
//! without a key. It gets a town that the person picked, rounded to about ten
//! kilometres, and nothing about the account.
use std::{
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use chrono::FixedOffset;
use reqwest::{Client, Url};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

/// A break is not held up for the weather.
const PATIENCE: Duration = Duration::from_secs(3);
const MAX_ANSWER: usize = 256 << 10;
/// The weather, and the towns that somebody searched for.
const KEPT: Duration = Duration::from_secs(60 * 60);
const MOST_KEPT: usize = 1_000;
const MINUTE: Duration = Duration::from_secs(60);
/// Searches of one account in a minute. A person who types needs fewer.
const MOST_SEARCHES: usize = 40;
const MOST_NAME: usize = 80;

static CLIENT: LazyLock<Option<Client>> = LazyLock::new(|| {
    crate::outbound::builder()
        .timeout(PATIENCE)
        .user_agent(concat!("Heya/", env!("HEYA_SERVER_VERSION")))
        .referer(false)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()
});

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
#[schemars(rename = "HostPlace")]
pub(super) struct Place {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) region: Option<String>,
    pub(super) country: Option<String>,
}

/// Where the weather is asked for, in tenths of a degree: north and east.
pub(super) type Spot = (i32, i32);

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Town {
    pub(super) place: Place,
    pub(super) spot: Spot,
}

/// What the host may say about it, and the clock there.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Weather {
    pub(super) text: String,
    pub(super) clock: FixedOffset,
}

#[derive(Default)]
struct Kept {
    towns: Vec<(Instant, Town)>,
    /// None when it could not be had, so that it is not asked at each break.
    weather: Vec<(Instant, Spot, Option<Weather>)>,
    searches: Vec<(Instant, Uuid)>,
}

static STORE: LazyLock<Mutex<Kept>> = LazyLock::new(Default::default);

fn store() -> MutexGuard<'static, Kept> {
    let mut store = STORE.lock().unwrap_or_else(PoisonError::into_inner);
    store.towns.retain(|(at, _)| at.elapsed() < KEPT);
    store.weather.retain(|(at, _, _)| at.elapsed() < KEPT);
    store.searches.retain(|(at, _)| at.elapsed() < MINUTE);
    store
}

/// A town that somebody found in the last hour.
pub(super) fn town(id: &str) -> Option<Town> {
    let store = store();
    let found = store.towns.iter().rev().find(|(_, t)| t.place.id == id);
    found.map(|(_, town)| town.clone())
}

/// The towns with this name, the largest first. None when nobody answers, or
/// after too many searches.
pub(super) async fn search(account: Uuid, name: &str, language: &str) -> Option<Vec<Town>> {
    {
        let mut store = store();
        let own = store.searches.iter().filter(|(_, of)| *of == account);
        if own.count() >= MOST_SEARCHES {
            return None;
        }
        store.searches.push((Instant::now(), account));
    }
    let language = language.split('-').next()?.to_ascii_lowercase();
    let answer = ask(
        "https://geocoding-api.open-meteo.com",
        "/v1/search",
        &[
            ("name", name),
            ("language", &language),
            ("count", "10"),
            ("format", "json"),
        ],
    )
    .await?;
    let found: Vec<Town> = answer["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(read_town)
        .take(10)
        .collect();
    let mut store = store();
    for town in &found {
        store
            .towns
            .retain(|(_, kept)| kept.place.id != town.place.id);
        store.towns.push((Instant::now(), town.clone()));
    }
    let over = store.towns.len().saturating_sub(MOST_KEPT);
    store.towns.drain(..over);
    Some(found)
}

fn read_town(row: &Value) -> Option<Town> {
    let text = |name: &str| {
        let text: String = row[name]
            .as_str()?
            .chars()
            .filter(|c| !c.is_control())
            .take(MOST_NAME)
            .collect();
        (!text.trim().is_empty()).then(|| text.trim().to_owned())
    };
    let tenths = |name: &str, most: f64| {
        let value = row[name].as_f64().filter(|value| value.abs() <= most)?;
        Some((value * 10.0).round() as i32)
    };
    Some(Town {
        place: Place {
            id: row["id"].as_u64()?.to_string(),
            name: text("name")?,
            region: text("admin1"),
            country: text("country"),
        },
        spot: (tenths("latitude", 90.0)?, tenths("longitude", 180.0)?),
    })
}

/// The weather at a town now, at most an hour old.
pub(super) async fn weather(name: &str, spot: Spot) -> Option<Weather> {
    let known = |store: &Kept| {
        let found = store.weather.iter().find(|(_, of, _)| *of == spot);
        found.map(|(_, _, weather)| weather.clone())
    };
    // The name comes last: two towns can share a spot.
    let named = |weather: Weather| Weather {
        text: weather.text.replace("{town}", name),
        ..weather
    };
    if let Some(weather) = known(&store()) {
        return weather.map(named);
    }
    let degrees = |tenths: i32| format!("{:.1}", f64::from(tenths) / 10.0);
    let answer = ask(
        "https://api.open-meteo.com",
        "/v1/forecast",
        &[
            ("latitude", &degrees(spot.0)),
            ("longitude", &degrees(spot.1)),
            ("current", "temperature_2m,weather_code,wind_speed_10m"),
            ("daily", "weather_code,temperature_2m_max"),
            ("timezone", "auto"),
            ("forecast_days", "2"),
        ],
    )
    .await;
    let weather = answer.and_then(|answer| read_weather(&answer));
    let mut store = store();
    if store.weather.len() >= MOST_KEPT {
        store.weather.remove(0);
    }
    store.weather.push((Instant::now(), spot, weather.clone()));
    weather.map(named)
}

fn read_weather(answer: &Value) -> Option<Weather> {
    let now = &answer["current"];
    let degrees = |value: &Value| {
        let value = value.as_f64().filter(|value| value.abs() < 100.0)?;
        Some(value.round() as i32)
    };
    let sky = |value: &Value| value.as_i64().and_then(sky);
    let mut text = format!(
        "The weather in {{town}}, where the listener is: {} degrees, {}",
        degrees(&now["temperature_2m"])?,
        sky(&now["weather_code"])?
    );
    if now["wind_speed_10m"]
        .as_f64()
        .is_some_and(|wind| wind >= 39.0)
    {
        text += ", a strong wind";
    }
    let next = &answer["daily"];
    if let (Some(warmest), Some(sky)) = (
        degrees(&next["temperature_2m_max"][1]),
        sky(&next["weather_code"][1]),
    ) {
        text += &format!(". Tomorrow {sky}, up to {warmest} degrees");
    }
    text.push('.');
    let clock = answer["utc_offset_seconds"].as_i64()?;
    Some(Weather {
        text,
        clock: FixedOffset::east_opt(i32::try_from(clock).ok()?)?,
    })
}

/// The codes of the World Meteorological Organization, as Open-Meteo has them.
fn sky(code: i64) -> Option<&'static str> {
    Some(match code {
        0 => "a clear sky",
        1 | 2 => "some clouds",
        3 => "a grey sky",
        45 | 48 => "fog",
        51..=57 => "drizzle",
        61 | 80 => "light rain",
        63 | 66 | 81 => "rain",
        65 | 67 | 82 => "heavy rain",
        71 | 77 | 85 => "light snow",
        73 => "snow",
        75 | 86 => "heavy snow",
        95..=99 => "a thunderstorm",
        _ => return None,
    })
}

/// The answer, or nothing. The log never says what was asked: it is where
/// somebody lives.
async fn ask(host: &str, path: &str, query: &[(&str, &str)]) -> Option<Value> {
    // Another address is for the tests.
    let base = std::env::var("HEYA_WEATHER_URL")
        .ok()
        .filter(|base| !base.is_empty())
        .unwrap_or_else(|| host.to_owned());
    let url =
        Url::parse_with_params(&format!("{}{path}", base.trim_end_matches('/')), query).ok()?;
    let answer = fetch(url).await;
    if let Err(error) = &answer {
        tracing::warn!(error = %error.to_string(), "the weather service did not answer");
    }
    answer.ok()
}

async fn fetch(url: Url) -> anyhow::Result<Value> {
    let client = CLIENT
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("no client"))?;
    let mut response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(reqwest::Error::without_url)?;
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        body.extend_from_slice(&chunk);
        anyhow::ensure!(body.len() <= MAX_ANSWER, "the answer is too long");
    }
    Ok(serde_json::from_slice(&body)?)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_town_is_known_by_name_and_only_roughly_by_place() {
        let row = json!({"id": 2624652, "name": "Aarhus\n", "latitude": 56.15674,
            "longitude": 10.21076, "admin1": "Central Jutland", "country": "Denmark"});
        let town = read_town(&row).unwrap();
        assert_eq!(town.spot, (562, 102));
        assert_eq!(
            (town.place.id.as_str(), town.place.name.as_str()),
            ("2624652", "Aarhus")
        );
        assert!(read_town(&json!({"id": 1, "name": "Nowhere"})).is_none());
        assert!(
            read_town(&json!({"id": 1, "name": "Far", "latitude": 900, "longitude": 0})).is_none()
        );
    }

    #[test]
    fn the_weather_is_told_in_words() {
        let mut answer = json!({"utc_offset_seconds": 3600,
            "current": {"temperature_2m": -0.4, "weather_code": 63, "wind_speed_10m": 45.0},
            "daily": {"weather_code": [63, 0], "temperature_2m_max": [2.0, 7.6]}});
        let weather = read_weather(&answer).unwrap();
        assert_eq!(
            weather.text,
            "The weather in {town}, where the listener is: 0 degrees, rain, a strong wind. \
             Tomorrow a clear sky, up to 8 degrees."
        );
        assert_eq!(weather.clock.local_minus_utc(), 3600);
        // A code that nobody knows is no weather.
        answer["current"]["weather_code"] = 42.into();
        assert_eq!(read_weather(&answer), None);
        assert_eq!(read_weather(&json!({"error": true})), None);
    }
}
