//! Keep the episode list of every season in the series document, including
//! seasons without a file, for the calendar and the missing episodes. The
//! metadata service returns a series with its seasons in one saved read. The
//! sync consumer fills the lists a few series at a time.
use super::{checks, documents, work::ACTIVE};
use anyhow::Result;
use heya_metadata_client::{
    Client,
    api::{self, CatalogBulk, CatalogBulkPage, CatalogBundle, Detail, Link},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// The series document field that holds the lists.
pub(super) const FIELD: &str = "season_lists";

/// Series read from the service in one pass, and the pause between passes.
const BATCH: usize = 4;
const PAUSE: Duration = Duration::from_secs(10);
const IDLE: Duration = Duration::from_secs(300);
/// Saved documents looked at in one pass.
const SCANNED: i64 = 32;
/// A running series gains episodes and dates. An ended one rarely changes.
const RUNNING: Duration = Duration::from_secs(24 * 60 * 60);
const ENDED: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const RETRY: Duration = Duration::from_secs(10 * 60);
/// Seasons of one series that the service may be asked to fetch at once.
const FETCHED: usize = 2;

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct SeasonList {
    pub number: i32,
    pub episodes: Vec<ListedEpisode>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct ListedEpisode {
    pub number: i32,
    pub date: Option<chrono::NaiveDate>,
    pub title: Option<String>,
    /// The episode in the shared catalog.
    pub id: Option<Uuid>,
}

const JOB: &str = "episode_lists:1";

#[derive(Default)]
pub(super) struct Fill {
    next: Option<Instant>,
    after: Uuid,
    /// When each series was read, and the document that the read produced.
    read: HashMap<Uuid, (String, Instant)>,
    /// The reads of earlier runs of the server are in `read`.
    loaded: bool,
}

#[derive(sqlx::FromRow)]
struct Series {
    id: Uuid,
    provider: Uuid,
    language: Option<String>,
    document_key: String,
    version: String,
    status: Option<String>,
}

/// One source numbers a season. Mixing sources could list an episode twice.
fn episodes(links: &[Link]) -> Vec<ListedEpisode> {
    let listed = || links.iter().filter(|link| link.relation == "episode");
    let Some(source) = ["tmdb", "tvdb"]
        .into_iter()
        .find(|name| listed().any(|link| link.source.as_deref() == Some(*name)))
        .or_else(|| listed().find_map(|link| link.source.as_deref()))
    else {
        return Vec::new();
    };
    let mut episodes = BTreeMap::new();
    for link in listed().filter(|link| link.source.as_deref() == Some(source)) {
        let Some(number) = link.position.filter(|&n| n > 0) else {
            continue;
        };
        episodes.entry(number).or_insert_with(|| ListedEpisode {
            number,
            date: link.date.as_deref().and_then(|date| date.parse().ok()),
            title: Some(link.title.trim().to_owned()).filter(|t| !t.is_empty() && t != "TBA"),
            id: link.entity_id.filter(|id| !id.is_nil()),
        });
    }
    episodes.into_values().collect()
}

/// The season records that a series links to, by season number.
fn seasons(series: &CatalogBundle) -> BTreeMap<i32, Uuid> {
    let mut found = BTreeMap::new();
    let mut links: Vec<_> = series
        .links
        .iter()
        .filter(|link| link.relation == "season")
        .collect();
    links.sort_by_key(|link| link.source.as_deref() != Some("tmdb"));
    for link in links {
        if let (Some(number), Some(id)) = (link.position.filter(|&n| n >= 0), link.entity_id)
            && !id.is_nil()
        {
            found.entry(number).or_insert(id);
        }
    }
    found
}

async fn bulk(
    client: &Client,
    ids: Vec<Uuid>,
    language: Option<&str>,
    depth: u8,
    queue_missing: bool,
) -> Result<CatalogBulkPage> {
    Ok(client
        .bulk(&CatalogBulk {
            ids,
            language: language.map(str::to_owned),
            depth,
            queue_missing,
        })
        .await?)
}

/// The season lists of one series, and whether the service is still fetching
/// some of them.
async fn read(
    client: &Client,
    target: Uuid,
    language: Option<&str>,
) -> Result<Option<(Vec<SeasonList>, bool)>> {
    let page = bulk(client, vec![target], language, 1, false).await?;
    let mut records: HashMap<_, _> = page
        .items
        .into_iter()
        .map(|item| (item.edition.record.id, item))
        .collect();
    let Some(seasons) = records.get(&target).map(seasons) else {
        return Ok(None);
    };
    // A long series does not fit in one answer.
    let mut waiting: Vec<_> = seasons
        .values()
        .copied()
        .filter(|id| page.deferred.contains(id))
        .collect();
    for _ in 0..4 {
        if waiting.is_empty() {
            break;
        }
        let ids = waiting.drain(..waiting.len().min(32)).collect();
        let page = bulk(client, ids, language, 0, false).await?;
        records.extend(page.items.into_iter().map(|i| (i.edition.record.id, i)));
        waiting.extend(page.deferred);
    }
    // Ask the service to fetch the newest seasons that it has not saved. The
    // others follow on later reads.
    let absent: Vec<_> = seasons
        .iter()
        .rev()
        .filter(|&(&number, id)| number > 0 && !records.contains_key(id))
        .map(|(_, &id)| id)
        .take(FETCHED)
        .collect();
    let mut pending = false;
    if !absent.is_empty() {
        let page = bulk(client, absent, language, 0, true).await?;
        pending = !page.pending.is_empty() || !page.busy.is_empty();
        records.extend(page.items.into_iter().map(|i| (i.edition.record.id, i)));
    }
    let lists = seasons
        .into_iter()
        .filter_map(|(number, id)| {
            let item = records.get(&id)?;
            matches!(
                item.edition.record.detail,
                Detail::Season(_) | Detail::AnimeSeason(_)
            )
            .then(|| SeasonList {
                number,
                episodes: episodes(&item.links),
            })
        })
        .filter(|list| !list.episodes.is_empty())
        .collect();
    Ok(Some((lists, pending)))
}

/// Read one series and publish a new document if its lists changed. Returns
/// the current document and whether to read it again soon.
async fn save(pool: &PgPool, client: &Client, series: &Series) -> Result<(String, bool)> {
    let unchanged = |soon| Ok((series.document_key.clone(), soon));
    let language = api::locale(series.language.as_deref());
    let Some((mut lists, pending)) = read(client, series.provider, language).await? else {
        return unchanged(false);
    };
    let mut document = documents::document(&series.document_key).await?;
    let saved: Vec<SeasonList> =
        serde_json::from_value(document[FIELD].clone()).unwrap_or_default();
    // A season that the service cannot give now keeps its earlier list.
    for season in saved {
        if !lists.iter().any(|list| list.number == season.number) {
            lists.push(season);
        }
    }
    lists.sort_by_key(|list| list.number);
    let value = serde_json::to_value(lists)?;
    if document[FIELD] == value || !document.is_object() {
        return unchanged(pending);
    }
    document[FIELD] = value;
    let mut tx = pool.begin().await?;
    let key = documents::write(&mut tx, document).await?;
    // A refresh that ran since the row was read wins.
    let published = sqlx::query(
        "UPDATE entity_metadata SET document_key=$2
         WHERE entity_id=$1 AND document_key=$3 AND xmin::text=$4",
    )
    .bind(series.id)
    .bind(&key)
    .bind(&series.document_key)
    .bind(&series.version)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if published == 0 {
        return unchanged(true);
    }
    tx.commit().await?;
    Ok((key, pending))
}

/// Keep the lists when a refresh replaces the document of the same series.
pub(super) async fn keep(document: &mut Value, previous: &str) {
    let Ok(mut old) = documents::document(previous).await else {
        return;
    };
    if old["record"]["id"] == document["record"]["id"] && old[FIELD].is_array() {
        document[FIELD] = old[FIELD].take();
    }
}

/// Fill or renew the lists of at most a few series.
pub(super) async fn pass(pool: &PgPool, client: &Client, state: &mut Fill) -> Result<()> {
    let now = Instant::now();
    if state.next.is_some_and(|next| next > now) {
        return Ok(());
    }
    state.next = Some(now + PAUSE);
    if !state.loaded {
        state.read = checks::load(pool, JOB)
            .await?
            .into_iter()
            .map(|(series, (document, left))| (series, (document, now + left)))
            .collect();
        state.after = checks::last(pool, JOB).await?.unwrap_or_default();
        state.loaded = true;
    }
    // Anime and other episode orders are not compared, so they need no lists.
    let sql = format!(
        "SELECT m.entity_id AS id,m.provider_entity_key AS provider,m.language,m.document_key,
            m.xmin::text AS version,t.status
         FROM entity_metadata m {ACTIVE}
         JOIN tv_series t ON t.id=m.entity_id AND NOT t.anime AND t.episode_order IS NULL
         WHERE e.available AND m.match_state='ready' AND m.provider_entity_key IS NOT NULL
           AND m.document_key IS NOT NULL AND m.season_order IS NULL AND m.entity_id>$1
         ORDER BY m.entity_id LIMIT $2"
    );
    let rows: Vec<Series> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(state.after)
        .bind(SCANNED)
        .fetch_all(pool)
        .await?;
    let mut examined = 0;
    let mut reads = 0;
    let mut changed = Vec::new();
    for series in &rows {
        let age = match series.status.as_deref() {
            Some("Ended" | "Canceled") => ENDED,
            _ => RUNNING,
        };
        let fresh = state
            .read
            .get(&series.id)
            .is_some_and(|(key, at)| *key == series.document_key && now < *at);
        if !fresh {
            if reads == BATCH {
                break;
            }
            reads += 1;
            let result = tokio::time::timeout(Duration::from_secs(20), save(pool, client, series));
            let (key, wait) = match result.await {
                Ok(Ok((key, false))) => (key, age),
                Ok(Ok((key, true))) => (key, RETRY),
                Ok(Err(error)) => {
                    tracing::warn!(item=%series.id, %error, "could not save episode lists");
                    (series.document_key.clone(), RETRY)
                }
                Err(_) => {
                    tracing::warn!(item=%series.id, "timed out saving episode lists");
                    (series.document_key.clone(), RETRY)
                }
            };
            if key != series.document_key {
                changed.push(series.id);
            }
            checks::save(pool, JOB, &[(series.id, key.clone())], wait).await?;
            state.read.insert(series.id, (key, now + wait));
        }
        state.after = series.id;
        examined += 1;
    }
    // Files named by an air date can find their episode in a new list.
    if !changed.is_empty() {
        let libraries: Vec<Uuid> =
            sqlx::query_scalar("SELECT DISTINCT library_id FROM entities WHERE id=ANY($1)")
                .bind(&changed)
                .fetch_all(pool)
                .await?;
        crate::library::retry_aired(pool, &libraries).await?;
    }
    if examined == rows.len() && rows.len() < SCANNED as usize {
        state.after = Uuid::nil();
        if reads == 0 {
            state.next = Some(now + IDLE);
        }
    }
    Ok(())
}
