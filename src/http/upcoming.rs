//! Coming and recent episodes of the library's running series, from the
//! broadcast details in each series' metadata document. The calendar and the
//! missing episodes also read the season lists in that document.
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
    /// The number of seasons, from a series document.
    seasons: Option<i32>,
    /// The number of episodes, from a season document.
    episode_count: Option<i32>,
    /// The episode lists, from a series document.
    lists: Arc<Lists>,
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
        seasons: number(&data["seasons"]),
        episode_count: number(&data["episode_count"]).filter(|n| *n > 0),
    }
}

/// Each document is immutable, so its schedule is read once.
static SCHEDULES: LazyLock<Mutex<HashMap<String, Schedule>>> = LazyLock::new(Mutex::default);

async fn schedules(keys: Vec<String>) -> HashMap<String, Schedule> {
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

#[derive(sqlx::FromRow)]
struct Series {
    id: Uuid,
    title: String,
    document_key: String,
    started: bool,
}

async fn upcoming(
    session: Session,
    State(pool): State<PgPool>,
) -> Result<Json<Upcoming>, ApiError> {
    let series: Vec<Series> = sqlx::query_as(concat!(
        "SELECT e.id,e.display_title AS title,m.document_key,EXISTS(
            SELECT FROM entities season JOIN entities episode ON episode.parent_id=season.id
            JOIN entity_progress p ON p.entity_id=episode.id AND p.account_id=$1
            WHERE season.parent_id=e.id AND (p.finished OR p.position>0)) AS started
         FROM tv_series t JOIN entities e ON e.id=t.id
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
         JOIN entity_metadata m ON m.entity_id=e.id AND m.document_key IS NOT NULL
         WHERE e.available AND coalesce(t.status,'') NOT IN ('Ended','Canceled')",
        crate::rights::age_open!("e", "$1")
    ))
    .bind(session.user)
    .fetch_all(&pool)
    .await?;
    let schedules = schedules(series.iter().map(|s| s.document_key.clone()).collect()).await;
    let now = Utc::now();
    // Yesterday in UTC is still today in the west.
    let today = now.date_naive() - Days::new(1);
    let recent = today - Days::new(RECENT_DAYS);
    let aired = |episode: &Broadcast| match episode.airs_at {
        Some(at) => at <= now,
        None => episode.date < today,
    };
    let (mut coming, mut missing) = (Vec::new(), Vec::new());
    for series in series {
        let Some(schedule) = schedules.get(&series.document_key).cloned() else {
            continue;
        };
        for episode in [schedule.previous, schedule.next].into_iter().flatten() {
            let past = aired(&episode);
            if past && (episode.date < recent || episode.number.is_none()) {
                continue;
            }
            let list = if past { &mut missing } else { &mut coming };
            list.push(Airing {
                series_id: series.id,
                title: series.title.clone(),
                started: series.started,
                episode,
            });
        }
    }
    let present = present(&pool, &missing).await?;
    missing.retain(|airing| !present.contains(&(airing.series_id, airing.episode.date)));
    coming.sort_by_cached_key(|a| (a.episode.date, a.episode.airs_at, a.title.to_lowercase()));
    missing.sort_by_cached_key(|a| (std::cmp::Reverse(a.episode.date), a.title.to_lowercase()));
    coming.truncate(LIMIT);
    missing.truncate(LIMIT);
    Ok(Json(Upcoming { coming, missing }))
}

/// The aired episodes that the server has, by number or by a date at most a
/// day apart, because numbering differs between sources.
async fn present(pool: &PgPool, aired: &[Airing]) -> sqlx::Result<HashSet<(Uuid, NaiveDate)>> {
    if aired.is_empty() {
        return Ok(HashSet::new());
    }
    let ids: Vec<_> = aired.iter().map(|a| a.series_id).collect();
    let dates: Vec<_> = aired.iter().map(|a| a.episode.date).collect();
    let seasons: Vec<_> = aired.iter().map(|a| a.episode.season).collect();
    let numbers: Vec<_> = aired.iter().map(|a| a.episode.number).collect();
    Ok(sqlx::query_as(
        "SELECT DISTINCT wanted.series,wanted.day
         FROM unnest($1::uuid[],$2::date[],$3::int[],$4::int[]) AS wanted(series,day,season,number)
         JOIN entities season ON season.parent_id=wanted.series
         JOIN tv_seasons s ON s.id=season.id
         JOIN entities episode ON episode.parent_id=season.id AND episode.available
         JOIN tv_episodes n ON n.id=episode.id
         WHERE (s.season_number=wanted.season AND n.episode_number=wanted.number)
            OR abs(episode.release_date-wanted.day)<=1",
    )
    .bind(ids)
    .bind(dates)
    .bind(seasons)
    .bind(numbers)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect())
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
}
