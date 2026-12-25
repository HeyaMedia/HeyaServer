//! Coming and recent episodes of the library's running series. The calendar, the
//! upcoming and the missing episodes read the season lists and the broadcast
//! details in each series' metadata document.
mod calendar;
mod missing;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex},
};

use aide::axum::{ApiRouter, routing::get_with};
use axum::{Json, extract::State};
use chrono::{DateTime, Days, NaiveDate, Utc};
use futures_util::{StreamExt, stream};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    ApiError, Problem,
    client::{Session, protected},
};
use crate::metadata::{ListedEpisode, SeasonList};

/// The saved episodes by season and number.
type Lists = BTreeMap<i32, BTreeMap<i32, ListedEpisode>>;

/// Resolving the titles takes at most this many IDs in one request.
const LIMIT: usize = 100;
const READERS: usize = 16;
/// How long an episode that has aired counts as recent.
const RECENT_DAYS: u64 = 14;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/upcoming/calendar",
            get_with(calendar::calendar, |op| {
                protected(op)
                    .id("episodeCalendar")
                    .tag("Library")
                    .summary("List the known episodes of a date window")
                    .response::<200, Json<calendar::Calendar>>()
            }),
        )
        .api_route(
            "/v1/series/{id}/missing",
            get_with(missing::series, |op| {
                protected(op)
                    .id("missingSeriesEpisodes")
                    .tag("Library")
                    .summary("List the aired episodes of a series that are not on the server")
                    .response::<200, Json<missing::Report>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/libraries/{id}/missing",
            get_with(missing::library, |op| {
                protected(op)
                    .id("missingLibraryEpisodes")
                    .tag("Library")
                    .summary("List the series of a library that miss aired episodes")
                    .response::<200, Json<missing::Listing>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/upcoming",
            get_with(upcoming, |op| {
                protected(op)
                    .id("upcomingEpisodes")
                    .tag("Library")
                    .summary("List the next episodes of the library's running series")
                    .response::<200, Json<Upcoming>>()
            }),
        )
}

#[derive(Serialize, JsonSchema)]
struct Upcoming {
    /// The next episode of each series, soonest first.
    coming: Vec<Airing>,
    /// Episodes of the last 14 days that are not on the server, newest first.
    missing: Vec<Airing>,
}

#[derive(Serialize, JsonSchema)]
struct Airing {
    series_id: Uuid,
    title: String,
    /// The account started the series.
    started: bool,
    #[serde(flatten)]
    episode: Broadcast,
}

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
struct Broadcast {
    /// The day it airs where it is first shown.
    date: NaiveDate,
    /// The exact time, when it is known.
    airs_at: Option<DateTime<Utc>>,
    season: Option<i32>,
    number: Option<i32>,
    name: Option<String>,
    /// The network or the streaming service.
    channel: Option<String>,
}

#[derive(Clone, Default)]
struct Schedule {
    previous: Option<Broadcast>,
    next: Option<Broadcast>,
    /// The network or the streaming service.
    channel: Option<String>,
    /// The number of seasons, from a series document.
    seasons: Option<i32>,
    /// The number of episodes, from a season document.
    episode_count: Option<i32>,
    /// The episode lists, from a series document.
    lists: Arc<Lists>,
}

impl Schedule {
    /// Take the last and the next episode from the season lists. Newer documents
    /// carry no broadcast details. Details that know a later last episode or an
    /// earlier next one stay.
    fn follow_lists(&mut self, today: NaiveDate) {
        let listed = || {
            self.lists
                .iter()
                .filter(|&(&season, _)| season > 0)
                .flat_map(|(&season, episodes)| {
                    episodes
                        .values()
                        .filter_map(move |e| Some((e.date?, season, e)))
                })
        };
        let broadcast = |(date, season, e): (NaiveDate, i32, &ListedEpisode)| Broadcast {
            date,
            airs_at: None,
            season: Some(season),
            number: Some(e.number),
            name: e.title.clone(),
            channel: self.channel.clone(),
        };
        let last = listed()
            .filter(|e| e.0 < today)
            .max_by_key(|e| (e.0, e.1, e.2.number))
            .map(broadcast);
        let next = listed()
            .filter(|e| e.0 >= today)
            .min_by_key(|e| (e.0, e.1, e.2.number))
            .map(broadcast);
        if let Some(last) = last
            && self.previous.as_ref().is_none_or(|p| p.date < last.date)
        {
            self.previous = Some(last);
        }
        if let Some(next) = next
            && self.next.as_ref().is_none_or(|n| next.date < n.date)
        {
            self.next = Some(next);
        }
    }
}

fn schedule(document: &Value) -> Schedule {
    let data = &document["record"]["detail"]["data"];
    let broadcast = &data["broadcast"];
    let text = |value: &Value| {
        let text = value.as_str()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    };
    let channel = text(&broadcast["network"]).or_else(|| text(&broadcast["web_channel"]));
    let number = |value: &Value| {
        value
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .filter(|n| *n >= 0)
    };
    let day = |value: &Value| value.as_str()?.parse::<NaiveDate>().ok();
    let episode = |value: &Value| {
        Some(Broadcast {
            date: day(&value["date"])?,
            // A service without a fixed hour is recorded as noon UTC.
            airs_at: text(&broadcast["time"])
                .and_then(|_| value["airstamp"].as_str()?.parse().ok()),
            season: number(&value["season"]),
            number: number(&value["number"]).filter(|n| *n > 0),
            name: text(&value["title"]).filter(|name| name != "TBA"),
            channel: channel.clone(),
        })
    };
    let dated = |value: &Value| {
        Some(Broadcast {
            date: day(value)?,
            airs_at: None,
            season: None,
            number: None,
            name: None,
            channel: channel.clone(),
        })
    };
    let lists = Vec::<SeasonList>::deserialize(&document["season_lists"])
        .unwrap_or_default()
        .into_iter()
        .map(|season| {
            let episodes = season.episodes.into_iter().map(|e| (e.number, e));
            (season.number, episodes.collect())
        })
        .collect();
    Schedule {
        lists: Arc::new(lists),
        previous: episode(&broadcast["previous"]),
        next: episode(&broadcast["next"]).or_else(|| dated(&data["next_air_date"])),
        channel: channel.clone(),
        seasons: number(&data["seasons"]),
        episode_count: number(&data["episode_count"]).filter(|n| *n > 0),
    }
}

/// Each document is immutable, so its schedule is read once.
static SCHEDULES: LazyLock<Mutex<HashMap<String, Schedule>>> = LazyLock::new(Mutex::default);

async fn schedules(keys: Vec<String>) -> HashMap<String, Schedule> {
    let mut found = documents(keys).await;
    // The day changes while a schedule is kept, so this is not kept with it.
    let today = Utc::now().date_naive();
    for schedule in found.values_mut() {
        schedule.follow_lists(today);
    }
    found
}

/// Read every series' document once after start, so that the first view of the
/// air dates does not open them all while someone waits.
pub(crate) async fn warm(pool: PgPool) {
    let keys: Vec<String> = match sqlx::query_scalar(
        "SELECT DISTINCT m.document_key FROM entities e
         JOIN entity_metadata m ON m.entity_id=e.id
         WHERE e.kind='series' AND e.available AND m.document_key IS NOT NULL",
    )
    .fetch_all(&pool)
    .await
    {
        Ok(keys) => keys,
        Err(error) => {
            tracing::warn!(%error, "could not list the series schedules");
            return;
        }
    };
    let started = std::time::Instant::now();
    let mut read = 0;
    for some in keys.chunks(READERS) {
        crate::http::give_way().await;
        read += documents(some.to_vec()).await.len();
    }
    tracing::info!(
        read,
        listed = keys.len(),
        seconds = started.elapsed().as_secs_f32(),
        "read the series schedules"
    );
}

/// What the documents say, without regard to the day.
async fn documents(keys: Vec<String>) -> HashMap<String, Schedule> {
    let known = |keys: &[String]| {
        let cache = SCHEDULES.lock().unwrap_or_else(|e| e.into_inner());
        keys.iter()
            .filter_map(|key| Some((key.clone(), cache.get(key)?.clone())))
            .collect::<HashMap<_, _>>()
    };
    let mut found = known(&keys);
    let absent: Vec<_> = keys
        .into_iter()
        .filter(|key| !found.contains_key(key))
        .collect();
    if absent.is_empty() {
        return found;
    }
    let read: Vec<_> = stream::iter(absent)
        .map(|key| async move {
            let document = crate::metadata::document(&key).await.ok()?;
            Some((key, schedule(&document)))
        })
        .buffer_unordered(READERS)
        .filter_map(std::future::ready)
        .collect()
        .await;
    let mut cache = SCHEDULES.lock().unwrap_or_else(|e| e.into_inner());
    // Replaced documents leave their entries behind.
    if cache.len() > 8192 {
        cache.clear();
    }
    cache.extend(read.iter().cloned());
    found.extend(read);
    found
}

/// How far ahead the next episode of a series is looked for.
const AHEAD_DAYS: u64 = 366;

async fn upcoming(
    session: Session,
    State(pool): State<PgPool>,
) -> Result<Json<Upcoming>, ApiError> {
    let now = Utc::now();
    // Yesterday in UTC is still today in the west.
    let today = now.date_naive() - Days::new(1);
    let recent = today - Days::new(RECENT_DAYS);
    let window = calendar::Window {
        from: recent,
        to: today + Days::new(AHEAD_DAYS),
        library_id: None,
        specials: false,
    };
    let found = calendar::entries(&pool, session.user, &window).await?;
    let running: HashMap<_, _> = found
        .series
        .iter()
        .filter(|s| !matches!(s.status.as_deref(), Some("Ended" | "Canceled")))
        .map(|s| (s.id, s))
        .collect();
    let schedule = |id| {
        let key = running.get(&id)?.document_key.as_ref()?;
        found.documents.get(key)
    };
    let (mut coming, mut gone) = (Vec::new(), Vec::new());
    let mut listed = HashSet::new();
    for entry in &found.episodes {
        let Some(series) = running.get(&entry.series_id) else {
            continue;
        };
        let episode = Broadcast {
            date: entry.date,
            airs_at: entry.airs_at,
            season: Some(entry.season),
            number: Some(entry.number),
            name: entry.name.clone(),
            channel: entry
                .channel
                .clone()
                .or_else(|| schedule(series.id)?.channel.clone()),
        };
        let list = if missing::aired(&episode, now) {
            if entry.on_server {
                continue;
            }
            &mut gone
        } else {
            // The episodes come by date, so the first is the next.
            if !listed.insert(series.work) {
                continue;
            }
            &mut coming
        };
        list.push(Airing {
            series_id: series.id,
            title: entry.title.clone(),
            started: entry.started,
            episode,
        });
    }
    // The broadcast may know a date that no list has, without a number.
    for series in found.series.iter().filter(|s| running.contains_key(&s.id)) {
        let next = schedule(series.id).and_then(|s| s.next.clone());
        if let Some(episode) = next.filter(|e| !missing::aired(e, now))
            && listed.insert(series.work)
        {
            coming.push(Airing {
                series_id: series.id,
                title: series.title.clone(),
                started: series.started,
                episode,
            });
        }
    }
    coming.sort_by_cached_key(|a| (a.episode.date, a.episode.airs_at, a.title.to_lowercase()));
    gone.sort_by_cached_key(|a| (std::cmp::Reverse(a.episode.date), a.title.to_lowercase()));
    coming.truncate(LIMIT);
    gone.truncate(LIMIT);
    Ok(Json(Upcoming {
        coming,
        missing: gone,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn document(data: Value) -> Value {
        json!({"record": {"detail": {"kind": "series", "data": data}}})
    }

    #[test]
    fn reads_the_broadcast_schedule() {
        let read = schedule(&document(json!({
            "next_air_date": "2027-01-06",
            "broadcast": {
                "network": "Tokyo MX", "web_channel": null, "time": "22:00",
                "next": {"airstamp": "2027-01-07T13:00:00+00:00", "date": "2027-01-07",
                         "season": 7, "number": 1, "title": "TBA"},
                "previous": {"date": "2026-12-20", "season": 6, "number": 14, "title": "Part 6"}
            }
        })));
        let next = read.next.unwrap();
        assert_eq!(next.date.to_string(), "2027-01-07");
        assert_eq!(
            next.airs_at.unwrap().to_rfc3339(),
            "2027-01-07T13:00:00+00:00"
        );
        assert_eq!(
            (next.season, next.number, next.name),
            (Some(7), Some(1), None)
        );
        assert_eq!(next.channel.as_deref(), Some("Tokyo MX"));
        assert_eq!(read.previous.unwrap().name.as_deref(), Some("Part 6"));
    }

    #[test]
    fn a_time_needs_a_fixed_hour_and_a_date_can_stand_alone() {
        let read = schedule(&document(json!({
            "broadcast": {"web_channel": "Apple TV", "time": null,
                "next": {"airstamp": "2026-12-23T12:00:00+00:00", "date": "2026-12-23"}}
        })));
        assert_eq!(read.next.unwrap().airs_at, None);
        let read = schedule(&document(json!({"next_air_date": "2027-07-08"})));
        assert_eq!(read.next.unwrap().date.to_string(), "2027-07-08");
        let read = schedule(&document(json!({"next_air_date": "soon"})));
        assert!(read.next.is_none() && read.previous.is_none());
    }

    #[test]
    fn the_season_lists_give_the_last_and_the_next_episode() {
        let mut read = schedule(&json!({
            "record": {"detail": {"data": {"broadcast": {"network": "One"}}}},
            "season_lists": [
                {"number": 0, "episodes": [{"number": 1, "date": "2027-01-04"}]},
                {"number": 2, "episodes": [
                    {"number": 1, "date": "2027-01-01", "title": "First"},
                    {"number": 2, "date": "2027-01-08"},
                    {"number": 3, "date": "2027-01-15"}
                ]}
            ]
        }));
        read.follow_lists("2027-01-08".parse().unwrap());
        let previous = read.previous.unwrap();
        assert_eq!((previous.season, previous.number), (Some(2), Some(1)));
        assert_eq!(previous.name.as_deref(), Some("First"));
        let next = read.next.unwrap();
        assert_eq!((next.season, next.number), (Some(2), Some(2)));
        assert_eq!(next.channel.as_deref(), Some("One"));
    }
}
