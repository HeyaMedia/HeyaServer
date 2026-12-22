//! The episodes of a date window: those on the server with their release date,
//! and the previous and next broadcast of each series. Metadata keeps no other
//! air dates, so an episode that is neither is not listed.
use std::collections::{BTreeSet, HashMap};

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use chrono::{DateTime, NaiveDate, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    super::{ApiError, client::Session},
    Schedule,
    missing::{self, Owned, Series},
    schedules,
};

const MAX_DAYS: i64 = 93;
const LIMIT: usize = 2000;

#[derive(Deserialize, JsonSchema)]
pub(super) struct Window {
    from: NaiveDate,
    /// The last day, which counts. A window has at most 93 days.
    to: NaiveDate,
    library_id: Option<Uuid>,
    #[serde(default)]
    specials: bool,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "EpisodeCalendar")]
pub(super) struct Calendar {
    /// By date, then time and series title.
    episodes: Vec<Entry>,
    /// The window holds more episodes than one answer.
    truncated: bool,
}

#[derive(Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Milestone {
    SeriesPremiere,
    SeasonPremiere,
    SeasonFinale,
    SeriesFinale,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "CalendarEpisode")]
struct Entry {
    series_id: Uuid,
    library_id: Uuid,
    title: String,
    /// The account started the series.
    started: bool,
    season: i32,
    number: i32,
    name: Option<String>,
    date: NaiveDate,
    airs_at: Option<DateTime<Utc>>,
    channel: Option<String>,
    /// The episode on the server.
    episode_id: Option<Uuid>,
    on_server: bool,
    milestone: Option<Milestone>,
}

fn milestone(
    series: &Series,
    schedule: Option<&Schedule>,
    season: i32,
    number: i32,
    count: Option<i32>,
) -> Option<Milestone> {
    if season == 0 {
        return None;
    }
    if number == 1 {
        return Some(if season == 1 {
            Milestone::SeriesPremiere
        } else {
            Milestone::SeasonPremiere
        });
    }
    // Other numberings do not end where the season's count does.
    if series.anime || series.episode_order.is_some() || count != Some(number) {
        return None;
    }
    let ended = matches!(series.status.as_deref(), Some("Ended" | "Canceled"));
    let last = schedule.and_then(|s| s.seasons) == Some(season);
    Some(if ended && last {
        Milestone::SeriesFinale
    } else {
        Milestone::SeasonFinale
    })
}

/// The episodes of these libraries that were released in the window.
async fn released(pool: &PgPool, libraries: &[Uuid], window: &Window) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT season.parent_id FROM entities e
         JOIN entities season ON season.id=e.parent_id AND season.available
         WHERE e.library_id=ANY($1) AND e.kind='episode' AND e.available
           AND e.release_date BETWEEN $2 AND $3",
    )
    .bind(libraries)
    .bind(window.from)
    .bind(window.to)
    .fetch_all(pool)
    .await
}

pub(super) async fn calendar(
    session: Session,
    State(pool): State<PgPool>,
    Query(window): Query<Window>,
) -> Result<Json<Calendar>, ApiError> {
    let days = (window.to - window.from).num_days();
    if !(0..MAX_DAYS).contains(&days) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_window"));
    }
    if let Some(library) = window.library_id {
        missing::granted(&pool, session.user, library).await?;
    }
    let series = missing::visible(&pool, session.user, window.library_id).await?;
    let documents = schedules(
        series
            .iter()
            .filter_map(|s| s.document_key.clone())
            .collect(),
    )
    .await;
    let schedule = |s: &Series| s.document_key.as_ref().and_then(|key| documents.get(key));
    let within = |date: NaiveDate| (window.from..=window.to).contains(&date);
    let shown = |season: i32| window.specials || season != 0;

    // Read the episodes only of series that have one in the window.
    let libraries: BTreeSet<_> = series.iter().map(|s| s.library_id).collect();
    let mut wanted: BTreeSet<Uuid> =
        released(&pool, &libraries.into_iter().collect::<Vec<_>>(), &window)
            .await?
            .into_iter()
            .collect();
    wanted.extend(series.iter().filter_map(|s| {
        let schedule = schedule(s)?;
        [&schedule.previous, &schedule.next]
            .into_iter()
            .flatten()
            .any(|e| within(e.date))
            .then_some(s.id)
    }));
    let works: BTreeSet<_> = series
        .iter()
        .filter(|s| wanted.contains(&s.id))
        .map(|s| s.work)
        .collect();
    let copies: HashMap<_, _> = series
        .iter()
        .filter(|s| works.contains(&s.work))
        .map(|s| (s.id, s))
        .collect();
    let owned = missing::episodes(&pool, &copies.keys().copied().collect::<Vec<_>>()).await?;
    let mut held = HashMap::<Uuid, Vec<&Owned>>::new();
    for episode in &owned {
        held.entry(copies[&episode.series].work)
            .or_default()
            .push(episode);
    }
    let counted = |e: &&Owned| shown(e.season) && e.date.is_some_and(within);
    let seasons = schedules(
        owned
            .iter()
            .filter(counted)
            .filter_map(|e| e.season_key.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
    )
    .await;
    let count = |held: &[&Owned], season: i32| {
        held.iter()
            .filter(|e| e.season == season)
            .filter_map(|e| seasons.get(e.season_key.as_ref()?)?.episode_count)
            .max()
    };

    // A series in two libraries is listed once.
    let mut entries = HashMap::<(Uuid, i32, i32), Entry>::new();
    for episode in owned.iter().filter(counted) {
        let series = copies[&episode.series];
        let Some(date) = episode.date else { continue };
        entries
            .entry((series.work, episode.season, episode.number))
            .or_insert_with(|| Entry {
                series_id: series.id,
                library_id: series.library_id,
                title: series.title.clone(),
                started: series.started,
                season: episode.season,
                number: episode.number,
                name: Some(episode.title.clone()),
                date,
                airs_at: None,
                channel: None,
                episode_id: Some(episode.id),
                on_server: true,
                milestone: milestone(
                    series,
                    schedule(series),
                    episode.season,
                    episode.number,
                    count(&held[&series.work], episode.season),
                ),
            });
    }
    for series in copies.values() {
        let Some(schedule) = schedule(series) else {
            continue;
        };
        let held = held.get(&series.work).map_or(&[][..], Vec::as_slice);
        let numbered = missing::aligned(series, schedule, held);
        for broadcast in [&schedule.previous, &schedule.next].into_iter().flatten() {
            let (Some(season), Some(number)) = (broadcast.season, broadcast.number) else {
                continue;
            };
            if !within(broadcast.date) || !shown(season) {
                continue;
            }
            let found = missing::matching(broadcast, held);
            let slot = found.map_or((season, number), |e| (e.season, e.number));
            let entry = entries
                .entry((series.work, slot.0, slot.1))
                .or_insert_with(|| Entry {
                    series_id: series.id,
                    library_id: series.library_id,
                    title: series.title.clone(),
                    started: series.started,
                    season: slot.0,
                    number: slot.1,
                    name: found.map(|e| e.title.clone()).or(broadcast.name.clone()),
                    date: broadcast.date,
                    airs_at: None,
                    channel: None,
                    episode_id: found.map(|e| e.id),
                    on_server: found.is_some(),
                    milestone: milestone(
                        series,
                        Some(schedule),
                        slot.0,
                        slot.1,
                        numbered.then(|| count(held, slot.0)).flatten(),
                    ),
                });
            if entry.date == broadcast.date {
                entry.airs_at = broadcast.airs_at;
            }
            entry.channel.clone_from(&broadcast.channel);
        }
    }
    let mut episodes: Vec<_> = entries.into_values().collect();
    episodes.sort_by_cached_key(|e| {
        (
            e.date,
            e.airs_at,
            e.title.to_lowercase(),
            e.series_id,
            e.season,
            e.number,
        )
    });
    let truncated = episodes.len() > LIMIT;
    episodes.truncate(LIMIT);
    Ok(Json(Calendar {
        episodes,
        truncated,
    }))
}
