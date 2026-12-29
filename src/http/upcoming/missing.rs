//! Aired episodes of a series that the server does not have, from the saved
//! episode list of each season. A season without a saved list falls back to
//! the episodes on the server, the season's episode count and the last
//! broadcast. A series or season that numbers its episodes in another way is
//! left out instead of guessed at.
use std::collections::{BTreeMap, BTreeSet, HashMap};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Days, NaiveDate, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    super::{
        ApiError,
        client::{Session, hidden},
    },
    Broadcast, Lists, Schedule, schedules,
};

/// One page of a library reads at most this many series.
const SCANNED: i64 = 200;

#[derive(sqlx::FromRow)]
pub(super) struct Series {
    pub id: Uuid,
    pub library_id: Uuid,
    pub title: String,
    pub anime: bool,
    pub status: Option<String>,
    pub episode_order: Option<String>,
    pub document_key: Option<String>,
    /// The same series in two libraries has one value.
    pub work: Uuid,
    pub ordered: bool,
    pub started: bool,
}

#[derive(sqlx::FromRow)]
pub(super) struct Owned {
    pub series: Uuid,
    /// The numbers that a broadcast and a saved list count by.
    pub season: i32,
    pub number: i32,
    /// The numbers that the server shows.
    shown_season: i32,
    shown_number: i32,
    pub id: Uuid,
    pub title: String,
    pub date: Option<NaiveDate>,
    duration_ms: Option<i64>,
    pub season_key: Option<String>,
    ordered: bool,
}

macro_rules! series_sql {
    ($filter:literal) => {
        concat!(
            "SELECT e.id,e.library_id,e.display_title AS title,t.anime,t.status,t.episode_order,
                m.document_key,coalesce(m.provider_entity_key,e.id) AS work,
                m.season_order IS NOT NULL AS ordered,
                -- From the few seasons with a place, read once. From the shows, it
                -- asked for every episode that was never begun.
                e.id IN (SELECT season.parent_id FROM (
                        SELECT DISTINCT p.season_id FROM account_items p
                        WHERE p.position_unit IS NOT NULL AND p.account_id=$1 AND p.season_id IS NOT NULL AND NOT p.of_song
                          -- The index `entity_progress_watched`.
                          AND (p.finished OR p.position>0 OR p.reading_progression>0)
                          AND (p.finished OR p.position>0) OFFSET 0) p
                    JOIN entities season ON season.id=p.season_id
                    WHERE season.parent_id IS NOT NULL OFFSET 0) AS started
             FROM entities e JOIN entity_specs t ON t.kind='series' AND t.id=e.id
             JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
             JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
             LEFT JOIN entity_metadata m ON m.entity_id=e.id
             WHERE e.kind='series' AND e.available",
            crate::rights::age_open!("e", "$1"),
            $filter
        )
    };
}

/// The series that the account can see, in all or one of its libraries.
pub(super) async fn visible(
    pool: &PgPool,
    user: Uuid,
    library: Option<Uuid>,
) -> sqlx::Result<Vec<Series>> {
    sqlx::query_as(series_sql!("AND ($2::uuid IS NULL OR e.library_id=$2)"))
        .bind(user)
        .bind(library)
        .fetch_all(pool)
        .await
}

pub(super) async fn episodes(pool: &PgPool, series: &[Uuid]) -> sqlx::Result<Vec<Owned>> {
    if series.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as(
        "SELECT season.parent_id AS series,tvdb.season,tvdb.number,
            s.season_number AS shown_season,n.episode_number AS shown_number,
            e.id,e.display_title AS title,e.release_date AS date,e.duration_ms,
            CASE WHEN tvdb.season=s.season_number
                THEN m.document_key END AS season_key,m.season_order IS NOT NULL AS ordered
         FROM entities season JOIN entity_specs s ON s.kind='season' AND s.id=season.id
         JOIN entities e ON e.parent_id=season.id AND e.kind='episode' AND e.available
         JOIN entity_specs n ON n.kind='episode' AND n.id=e.id
         JOIN tvdb_episodes tvdb ON tvdb.id=e.id
         LEFT JOIN entity_metadata m ON m.entity_id=season.id
         WHERE season.parent_id=ANY($1) AND season.kind='season' AND season.available",
    )
    .bind(series)
    .fetch_all(pool)
    .await
}

/// Where the server shows an episode of this broadcast number, or would show
/// it: as far from its number as the nearest one that it has, of the same
/// season or else of the last one before it.
pub(super) fn place(season: i32, number: i32, owned: &[&Owned]) -> (i32, i32) {
    let near = owned
        .iter()
        .filter(|e| e.season == season)
        .min_by_key(|e| ((e.number - number).abs(), e.number));
    if let Some(near) = near {
        return (
            near.shown_season,
            (near.shown_number + number - near.number).max(0),
        );
    }
    let before = owned
        .iter()
        .filter(|e| (1..season).contains(&e.season) && e.number == e.shown_number)
        .max_by_key(|e| (e.season, e.number));
    match before {
        Some(before) => (before.shown_season + season - before.season, number),
        None => (season, number),
    }
}

/// Yesterday in UTC is still today in the west.
pub(super) fn aired(episode: &Broadcast, now: DateTime<Utc>) -> bool {
    match episode.airs_at {
        Some(at) => at <= now,
        None => episode.date < now.date_naive() - Days::new(1),
    }
}

/// Whether the seasons on the server and the broadcast count alike.
pub(super) fn aligned(series: &Series, schedule: &Schedule, owned: &[&Owned]) -> bool {
    !series.anime
        && !series.ordered
        && schedule.seasons.is_some_and(|seasons| {
            owned.iter().all(|e| {
                !e.ordered && (e.season <= seasons || schedule.lists.contains_key(&e.season))
            })
        })
}

/// A title in a comparable form. Placeholder titles compare to nothing.
fn title(value: &str) -> Option<String> {
    let title: String = value
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    let number = title.strip_prefix("episode").unwrap_or(&title);
    (!number.chars().all(|c| c.is_ascii_digit()) && title != "tba").then_some(title)
}

/// The episode on the server that a list entry names: by number, or by a title
/// that another order files elsewhere, such as a special.
pub(super) fn listed<'a>(
    season: i32,
    number: i32,
    name: Option<&str>,
    owned: &[&'a Owned],
) -> Option<&'a Owned> {
    let numbered = owned
        .iter()
        .find(|e| e.season == season && e.number == number);
    numbered.copied().or_else(|| {
        let name = title(name?)?;
        owned
            .iter()
            .find(|e| title(&e.title).as_ref() == Some(&name))
            .copied()
    })
}

/// The seasons whose files follow another order than the saved lists: a number
/// that the list does not have, or the title of another entry.
pub(super) fn misfits(lists: &Lists, owned: &[&Owned]) -> BTreeSet<i32> {
    let titles: BTreeSet<_> = lists
        .values()
        .flat_map(BTreeMap::values)
        .filter_map(|e| title(e.title.as_deref()?))
        .collect();
    owned
        .iter()
        .filter(|e| e.season > 0)
        .filter(|e| {
            let Some(season) = lists.get(&e.season) else {
                return false;
            };
            let Some(entry) = season.get(&e.number) else {
                return true;
            };
            let own = entry.title.as_deref().and_then(title);
            title(&e.title)
                .is_some_and(|name| own.as_ref() != Some(&name) && titles.contains(&name))
        })
        .map(|e| e.season)
        .collect()
}

/// The episode on the server that is this broadcast. Sources number some
/// episodes differently, so a date at most a day apart counts too, unless a
/// whole season has that date.
pub(super) fn matching<'a>(episode: &Broadcast, owned: &[&'a Owned]) -> Option<&'a Owned> {
    let numbered = owned
        .iter()
        .find(|e| Some(e.season) == episode.season && Some(e.number) == episode.number);
    numbered.copied().or_else(|| {
        let mut near = owned.iter().filter(|e| {
            e.season != 0
                && e.date
                    .is_some_and(|date| (date - episode.date).num_days().abs() <= 1)
        });
        let first = near.next()?;
        near.all(|other| other.season != first.season)
            .then_some(*first)
    })
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "MissingEpisodesState")]
enum Availability {
    Ready,
    /// The series has no broadcast details, or it numbers its episodes in
    /// another way than the files on the server.
    Unavailable,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "SeriesMissingEpisodes")]
pub struct Report {
    series_id: Uuid,
    title: String,
    state: Availability,
    /// Aired episodes with a known air date, oldest first.
    parts: Vec<Part>,
    /// Aired episodes by number, for which the server keeps no air date.
    gaps: Vec<Gap>,
    /// Aired seasons without an episode on the server and without a saved list.
    absent_seasons: Vec<i32>,
    /// Seasons whose files follow another order than the saved list.
    unavailable_seasons: Vec<i32>,
}

impl Report {
    /// Give everything the numbers that the server shows.
    fn show(&mut self, owned: &[&Owned]) {
        for part in &mut self.parts {
            (part.season, part.number) = place(part.season, part.number, owned);
        }
        let mut gaps = BTreeMap::<i32, BTreeSet<i32>>::new();
        for gap in self.gaps.drain(..) {
            for number in gap.numbers {
                let (season, number) = place(gap.season, number, owned);
                gaps.entry(season).or_default().insert(number);
            }
        }
        self.gaps = gaps
            .into_iter()
            .map(|(season, numbers)| Gap {
                season,
                numbers: numbers.into_iter().collect(),
            })
            .collect();
        for seasons in [&mut self.absent_seasons, &mut self.unavailable_seasons] {
            let shown: BTreeSet<_> = seasons.iter().map(|&s| place(s, 1, owned).0).collect();
            *seasons = shown.into_iter().collect();
        }
    }

    fn empty(&self) -> bool {
        self.parts.is_empty() && self.gaps.is_empty() && self.absent_seasons.is_empty()
    }
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "MissingEpisode")]
struct Part {
    season: i32,
    number: i32,
    name: Option<String>,
    date: NaiveDate,
    airs_at: Option<DateTime<Utc>>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "MissingEpisodeNumbers")]
struct Gap {
    season: i32,
    numbers: Vec<i32>,
}

/// An episode that runs this much longer than its season's middle one may hold
/// the next episode too.
fn double(episode: &Owned, season: &[&Owned]) -> bool {
    let Some(duration) = episode.duration_ms else {
        return false;
    };
    let mut others: Vec<_> = season.iter().filter_map(|e| e.duration_ms).collect();
    others.sort_unstable();
    let middle = others.get(others.len().saturating_sub(1) / 2).copied();
    middle.is_some_and(|middle| middle > 0 && duration * 10 >= middle * 17)
        && others.iter().filter(|&&other| other == duration).count() == 1
}

fn report(
    series: &Series,
    owned: &[&Owned],
    documents: &HashMap<String, Schedule>,
    now: DateTime<Utc>,
) -> Report {
    let mut report = Report {
        series_id: series.id,
        title: series.title.clone(),
        state: Availability::Unavailable,
        parts: Vec::new(),
        gaps: Vec::new(),
        absent_seasons: Vec::new(),
        unavailable_seasons: Vec::new(),
    };
    let Some(schedule) = series
        .document_key
        .as_ref()
        .and_then(|key| documents.get(key))
        .filter(|schedule| aligned(series, schedule, owned))
    else {
        return report;
    };
    report.state = Availability::Ready;
    let broadcasts: Vec<_> = [&schedule.previous, &schedule.next]
        .into_iter()
        .flatten()
        .filter(|e| aired(e, now))
        .filter_map(|e| {
            let season = e.season.filter(|&s| s > 0 && Some(s) <= schedule.seasons)?;
            Some((season, e.number?, e))
        })
        .collect();
    let frontier = broadcasts.iter().map(|&(s, n, _)| (s, n)).max();
    let yesterday = now.date_naive() - Days::new(1);

    let mut seasons = BTreeMap::<i32, Vec<&Owned>>::new();
    for &episode in owned.iter().filter(|e| e.season > 0) {
        seasons.entry(episode.season).or_default().push(episode);
    }
    let lists = &schedule.lists;
    let misfits = misfits(lists, owned);
    report.unavailable_seasons = misfits.iter().copied().collect();
    let mut counts = HashMap::new();
    let mut checked = misfits.is_empty();
    for (&season, episodes) in &seasons {
        if lists.contains_key(&season) {
            continue;
        }
        let count = episodes
            .iter()
            .filter_map(|e| documents.get(e.season_key.as_ref()?)?.episode_count)
            .max();
        let numbers: BTreeSet<_> = episodes.iter().map(|e| e.number).collect();
        let Some(count) = count.filter(|&count| numbers.last() <= Some(&count)) else {
            checked = false;
            continue;
        };
        counts.insert(season, count);
        // An episode that aired proves that the ones before it aired.
        let held = episodes
            .iter()
            .filter(|e| e.date.is_some_and(|date| date < yesterday))
            .map(|e| e.number)
            .max()
            .unwrap_or(0);
        let broadcast = match frontier {
            Some((last, _)) if season < last => count,
            Some((last, number)) if season == last => number.min(count),
            _ => 0,
        };
        let doubled: BTreeSet<_> = episodes
            .iter()
            .filter(|e| double(e, episodes))
            .map(|e| e.number + 1)
            .collect();
        let gaps: Vec<_> = (1..=held.max(broadcast))
            .filter(|n| !numbers.contains(n) && !doubled.contains(n))
            .collect();
        if !gaps.is_empty() {
            report.gaps.push(Gap {
                season,
                numbers: gaps,
            });
        }
    }

    for (&season, entries) in lists.iter().filter(|&(&season, _)| season > 0) {
        let held = seasons.get(&season).map_or(&[][..], Vec::as_slice);
        // Files of a misfit season may hold the episodes of another season.
        if misfits.contains(&season) || held.is_empty() && !misfits.is_empty() {
            continue;
        }
        let doubled: BTreeSet<_> = held
            .iter()
            .filter(|e| double(e, held))
            .map(|e| e.number + 1)
            .collect();
        for entry in entries.values() {
            let Some(date) = entry.date.filter(|&date| date < yesterday) else {
                continue;
            };
            if doubled.contains(&entry.number)
                || listed(season, entry.number, entry.title.as_deref(), owned).is_some()
            {
                continue;
            }
            report.parts.push(Part {
                season,
                number: entry.number,
                name: entry.title.clone(),
                date,
                airs_at: None,
            });
        }
    }

    for (season, number, episode) in broadcasts {
        if lists.contains_key(&season)
            || matching(episode, owned).is_some()
            || counts.get(&season).is_some_and(|&count| number > count)
            || report
                .parts
                .iter()
                .any(|p| p.season == season && p.number == number)
        {
            continue;
        }
        report.parts.push(Part {
            season,
            number,
            name: episode.name.clone(),
            date: episode.date,
            airs_at: episode.airs_at,
        });
    }
    report.parts.sort_by_key(|p| (p.date, p.season, p.number));
    for part in &report.parts {
        for gap in report.gaps.iter_mut().filter(|g| g.season == part.season) {
            gap.numbers.retain(|&n| n != part.number);
        }
    }
    report.gaps.retain(|gap| !gap.numbers.is_empty());
    // A season that does not count like the broadcast may hold the others.
    if checked && let Some((last, _)) = frontier {
        report.absent_seasons = (1..=last)
            .filter(|s| !seasons.contains_key(s) && !lists.contains_key(s))
            .collect();
    }
    if series.episode_order.is_some() {
        report.show(owned);
    }
    report
}

/// Report on each series. An episode in any copy of a series that the account
/// can see counts as present.
async fn reports(pool: &PgPool, user: Uuid, series: &[Series]) -> sqlx::Result<Vec<Report>> {
    let works: Vec<_> = series.iter().map(|s| s.work).collect();
    let copies: Vec<(Uuid, Uuid)> = sqlx::query_as(concat!(
        "SELECT e.id,m.provider_entity_key FROM entity_metadata m
         JOIN entities e ON e.id=m.entity_id AND e.kind='series' AND e.available
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
         WHERE m.provider_entity_key=ANY($2)",
        crate::rights::age_open!("e", "$1")
    ))
    .bind(user)
    .bind(&works)
    .fetch_all(pool)
    .await?;
    let mut work: HashMap<_, _> = series.iter().map(|s| (s.id, s.work)).collect();
    work.extend(copies);
    let owned = episodes(pool, &work.keys().copied().collect::<Vec<_>>()).await?;
    let mut held = HashMap::<Uuid, Vec<&Owned>>::new();
    for episode in &owned {
        held.entry(work[&episode.series]).or_default().push(episode);
    }
    let mut keys: BTreeSet<_> = series
        .iter()
        .filter_map(|s| s.document_key.clone())
        .collect();
    keys.extend(owned.iter().filter_map(|e| e.season_key.clone()));
    let documents = schedules(keys.into_iter().collect()).await;
    let now = Utc::now();
    Ok(series
        .iter()
        .map(|s| {
            let owned = held.get(&s.work).map_or(&[][..], Vec::as_slice);
            report(s, owned, &documents, now)
        })
        .collect())
}

#[derive(Deserialize, JsonSchema)]
pub struct Id {
    id: Uuid,
}

pub async fn series(
    session: Session,
    State(pool): State<PgPool>,
    Path(Id { id }): Path<Id>,
) -> Result<Json<Report>, ApiError> {
    let found: Series = sqlx::query_as(series_sql!("AND e.id=$2"))
        .bind(session.user)
        .bind(id)
        .fetch_optional(&pool)
        .await?
        .ok_or_else(hidden)?;
    let report = reports(&pool, session.user, &[found])
        .await?
        .pop()
        .ok_or_else(hidden)?;
    Ok(Json(report))
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "MissingPage")]
pub struct Page {
    #[serde(default)]
    offset: u32,
    limit: Option<u32>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "LibraryMissingEpisodes")]
pub struct Listing {
    /// Series that miss episodes, in title order.
    items: Vec<Report>,
    /// Pass as `offset` to read on. Null at the end of the library.
    next_offset: Option<u32>,
}

pub async fn library(
    session: Session,
    State(pool): State<PgPool>,
    Path(Id { id }): Path<Id>,
    Query(page): Query<Page>,
) -> Result<Json<Listing>, ApiError> {
    let limit = page.limit.unwrap_or(30);
    if !(1..=100).contains(&limit) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_page"));
    }
    granted(&pool, session.user, id).await?;
    let found: Vec<Series> = sqlx::query_as(series_sql!(
        "AND e.library_id=$2 ORDER BY e.sort_title,e.id OFFSET $3 LIMIT $4"
    ))
    .bind(session.user)
    .bind(id)
    .bind(i64::from(page.offset))
    .bind(SCANNED + 1)
    .fetch_all(&pool)
    .await?;
    let more = found.len() as i64 > SCANNED;
    let found = &found[..found.len().min(SCANNED as usize)];
    let mut items = Vec::new();
    let mut read = 0;
    for report in reports(&pool, session.user, found).await? {
        if items.len() == limit as usize {
            break;
        }
        read += 1;
        if !report.empty() {
            items.push(report);
        }
    }
    let next_offset =
        (more || (read as usize) < found.len()).then(|| page.offset.saturating_add(read));
    Ok(Json(Listing { items, next_offset }))
}

pub(super) async fn granted(pool: &PgPool, user: Uuid, library: Uuid) -> Result<(), ApiError> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT l.id FROM libraries l JOIN library_access a ON a.library_id=l.id
         WHERE a.account_id=$1 AND l.id=$2 AND l.removed_at IS NULL",
    )
    .bind(user)
    .bind(library)
    .fetch_optional(pool)
    .await?
    .ok_or_else(hidden)?;
    Ok(())
}
