//! Fetch and publish immutable editions. HTTP never spans a database transaction.
use super::{
    Tx, collections, credits, display_links, documents, episodes, evidence, hierarchy,
    work::{self, ACTIVE, Job},
    writer,
};
use anyhow::{Context, Result, ensure};
use heya_metadata_client::{
    Client, Error, Read,
    api::{CatalogBundle, Change, Detail, Discovery, Edition},
};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use std::{collections::HashSet, time::Duration};
use uuid::Uuid;

pub enum Recheck {
    Item(Uuid),
    Library(Uuid),
    Scheduled,
}

/// Queue conditional reads. Existing work keeps its receipt and backoff.
pub async fn recheck(conn: &mut PgConnection, scope: Recheck) -> sqlx::Result<i64> {
    let (library, item, scheduled) = match scope {
        Recheck::Item(id) => (None, Some(id), false),
        Recheck::Library(id) => (Some(id), None, false),
        Recheck::Scheduled => (None, None, true),
    };
    let sql = format!("WITH due AS (
        SELECT m.entity_id FROM entity_metadata m {ACTIVE} WHERE e.available
        AND m.match_state='ready' AND m.provider_entity_key IS NOT NULL AND m.next_retry_at IS NULL
        AND ($1::uuid IS NULL OR e.library_id=$1) AND ($2::uuid IS NULL OR e.id=$2)
        AND (NOT $3 OR (m.last_error IS NULL AND EXISTS (
            SELECT FROM libraries_config c WHERE c.library_id=e.library_id AND c.library_path_id IS NULL
              AND c.key='metadata_refresh_days' AND m.refreshed_at<=now()-CASE c.value
                  WHEN '30' THEN interval '30 days' WHEN '60' THEN interval '60 days'
                  WHEN '90' THEN interval '90 days' END)))
        ORDER BY m.refreshed_at NULLS FIRST,m.entity_id LIMIT CASE WHEN $3 THEN 500 END
        FOR UPDATE OF m SKIP LOCKED)
        UPDATE entity_metadata m SET next_retry_at=now(),attempts=0,last_error=NULL
        FROM due WHERE m.entity_id=due.entity_id");
    let queued = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(library)
        .bind(item)
        .bind(scheduled)
        .execute(conn)
        .await?;
    Ok(queued.rows_affected() as i64)
}

/// Ask for the items of a library in another language. Matched items are read
/// again, parents first, a few each second, so other work keeps its turn.
pub(crate) async fn relanguage(
    conn: &mut PgConnection,
    library: Uuid,
    language: &str,
) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "WITH due AS (
            SELECT m.entity_id,row_number() OVER (ORDER BY e.parent_id IS NOT NULL,
                       p.parent_id IS NOT NULL,e.id)-1 AS place
            FROM entity_metadata m JOIN entities e ON e.id=m.entity_id
            LEFT JOIN entities p ON p.id=e.parent_id
            WHERE e.library_id=$1 AND m.language IS NOT NULL AND m.language<>$2)
        UPDATE entity_metadata m SET language=$2,
            next_retry_at=CASE WHEN m.match_state='ready' AND m.provider_entity_key IS NOT NULL
                THEN now()+due.place*interval '300 milliseconds' ELSE m.next_retry_at END,
            attempts=CASE WHEN m.match_state='ready' THEN 0 ELSE m.attempts END,
            last_error=CASE WHEN m.match_state<>'ready' THEN m.last_error END,
            refresh_request_key=CASE WHEN m.match_state<>'ready' THEN m.refresh_request_key END
        FROM due WHERE m.entity_id=due.entity_id",
    )
    .bind(library)
    .bind(language)
    .execute(conn)
    .await?
    .rows_affected())
}

pub(super) async fn queue_page(
    conn: &mut PgConnection,
    library: Option<&str>,
    item: Option<Uuid>,
    limit: i64,
    retry_errors: bool,
    display_only: bool,
) -> Result<u64> {
    let sql = format!(
        "WITH due AS (
        SELECT m.entity_id FROM entity_metadata m {ACTIVE} WHERE e.available
          AND m.match_state='ready' AND m.next_retry_at IS NULL
          AND ($1::text IS NULL OR l.name=$1) AND ($2::uuid IS NULL OR e.id=$2)
          AND ($4 OR m.last_error IS NULL)
          AND (CASE WHEN $5 THEN e.kind IN ('movie','series','episode','artist','album')
                    ELSE e.kind IN ('series','season','artist','album') END)
        ORDER BY m.refreshed_at NULLS FIRST,m.entity_id LIMIT $3 FOR UPDATE OF m SKIP LOCKED)
        UPDATE entity_metadata m SET next_retry_at=now(),attempts=0,last_error=NULL
        FROM due WHERE m.entity_id=due.entity_id"
    );
    Ok(sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(library)
        .bind(item)
        .bind(limit)
        .bind(retry_errors)
        .bind(display_only)
        .execute(conn)
        .await?
        .rows_affected())
}

pub(super) async fn change(tx: &mut Tx<'_>, changes: &[Change]) -> Result<usize> {
    if changes.is_empty() {
        return Ok(0);
    }
    let mut latest = std::collections::BTreeMap::new();
    for event in changes {
        ensure!(
            matches!(event.action.as_str(), "upsert" | "redirect" | "delete"),
            "unknown metadata event action"
        );
        ensure!(
            event.action != "redirect"
                || event
                    .target
                    .is_some_and(|id| !id.is_nil() && id != event.entity_id),
            "invalid metadata redirect"
        );
        // Only same-language upserts can supersede each other locally. A
        // redirect, withdrawal or language change always needs revalidation.
        let current = (event.action == "upsert" && event.revision > 0).then_some(event);
        latest
            .entry(event.entity_id)
            .and_modify(|previous: &mut Option<&Change>| {
                if previous.is_some_and(|old| old.language == event.language) {
                    *previous = current;
                } else {
                    *previous = None;
                }
            })
            .or_insert(current);
    }
    // Two people can have become one. This goes with the feed's cursor.
    // During a scan the receipt often publishes the edition before the feed
    // reaches it. Compare the immutable document, never a wall-clock timestamp.
    let ids: Vec<_> = latest.keys().copied().collect();
    let saved: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT provider_entity_key,document_key FROM entity_metadata
         WHERE provider_entity_key=ANY($1) AND match_state='ready' AND next_retry_at IS NULL
           AND document_key IS NOT NULL AND last_error IS NULL",
    )
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await?;
    let mut current = Vec::new();
    for (id, key) in saved {
        let Some(Some(event)) = latest.get(&id) else {
            continue;
        };
        if let Ok(doc) = documents::document(&key).await
            && doc["revision"].as_i64() == Some(event.revision)
            && doc["record"]["id"]
                .as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                == Some(id)
            // "und" stands for every language, and the revision counts for all.
            && (event.language == "und"
                || doc["record"]["language"].as_str() == Some(event.language.as_str()))
        {
            current.push(key);
        }
    }
    // The cursor advances in this transaction. A concurrent replacement gets
    // a different key and therefore cannot be skipped by an older observation.
    let count: i64 = sqlx::query_scalar(
        "WITH changed AS (
           UPDATE entity_metadata SET next_retry_at=now(),attempts=0,last_error=NULL
           WHERE provider_entity_key=ANY($1) AND match_state='ready' AND next_retry_at IS NULL
             AND (document_key IS NULL OR last_error IS NOT NULL OR document_key<>ALL($2::text[]))
           RETURNING provider_entity_key
         ) SELECT count(DISTINCT provider_entity_key) FROM changed",
    )
    .bind(&ids)
    .bind(current)
    .fetch_one(&mut **tx)
    .await?;
    Ok(count as usize)
}

pub(super) async fn refresh(
    pool: &PgPool,
    client: &Client,
    cache: &mut hierarchy::EditionCache,
) -> Result<usize> {
    use work::Lane;
    const BATCH: usize = 160;
    // The most that one status request takes.
    const RECEIPTS: usize = 32;
    let due = |limit: usize, lane| Job::due_in_lane(pool, "ready", limit as i64, lane);
    // Collect one status page first. Only committed publications release slots.
    // The following read page can refill them immediately, even after a restart.
    let (waiting, mut reads) =
        tokio::try_join!(due(RECEIPTS, Lane::Receipt), due(BATCH, Lane::Update),)?;
    let checked = waiting.len();
    if !waiting.is_empty() {
        let mut receipts = hierarchy::EditionCache::default();
        refresh_receipts(pool, client, waiting, &mut receipts).await?;
    }
    // A single season supplies previews for all its episodes. Keep it moving
    // even when an older series added thousands of individual episode jobs.
    // A scheduled receipt still occupies a provider slot between polls. Count
    // those rows too, leaving headroom in the service's 100-job client quota
    // for interactive lookups and enrichment. Never block existing receipts.
    const WINDOW: usize = 64;
    let sql = format!(
        "SELECT count(*) FROM (
        SELECT FROM entity_metadata m {ACTIVE} WHERE e.available
          AND m.match_state='ready' AND m.refresh_request_key IS NOT NULL
          AND m.next_retry_at IS NOT NULL LIMIT $1
    ) outstanding"
    );
    let outstanding: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(WINDOW as i64)
        .fetch_one(pool)
        .await?;
    let available = (BATCH - reads.len().min(BATCH / 4)).min(WINDOW - outstanding as usize);
    let mut seasons = due(available, Lane::Season).await?;
    let slots = available - seasons.len().min(available / 2);
    // Keep an unrelated album or track from sitting behind an entire TV scan.
    let mut initial = due(slots, Lane::Other).await?;
    let episodes = due(slots - initial.len().min(1), Lane::Episode).await?;
    initial.truncate(slots - episodes.len());
    initial.extend(episodes);
    seasons.truncate(available - initial.len());
    reads.truncate(BATCH - initial.len() - seasons.len());
    let count = checked + reads.len() + seasons.len() + initial.len();
    if count == checked {
        return Ok(count);
    }
    let mut updates = hierarchy::EditionCache::default();
    let mut parents = hierarchy::EditionCache::default();
    let changed = async {
        if let Some((lang, ids)) = largest_language(reads.iter()) {
            updates.prefetch_changed(client, ids, lang, true).await;
        }
        refresh_batch(pool, client, reads, &mut updates).await
    };
    let new = async {
        prefetch_jobs(client, cache, seasons.iter().chain(&initial), true).await;
        parents.batch = cache.batch.clone();
        parents.batch_language = cache.batch_language.clone();
        parents.pending.clone_from(&cache.pending);
        parents.busy.clone_from(&cache.busy);
        parents.deferred.clone_from(&cache.deferred);
        let (expanded, started) = tokio::join!(
            refresh_batch(pool, client, seasons, &mut parents),
            refresh_batch(pool, client, initial, cache),
        );
        cache.clear_batch();
        expanded.and(started)
    };
    let (changed, new) = tokio::join!(changed, new);
    changed?;
    new?;
    Ok(count)
}

async fn refresh_receipts(
    pool: &PgPool,
    client: &Client,
    waiting: Vec<Job>,
    cache: &mut hierarchy::EditionCache,
) -> Result<()> {
    if waiting.is_empty() {
        return Ok(());
    }
    let ids: Vec<_> = waiting
        .iter()
        .filter_map(|job| job.refresh_request_key)
        .collect();
    let statuses = match client.statuses(&ids).await {
        Ok(page) => page,
        // Older metadata servers only have the individual receipt endpoint.
        Err(Error::Service {
            status: 404 | 405, ..
        }) => {
            return refresh_batch(pool, client, waiting, cache).await;
        }
        Err(error) => {
            for job in &waiting {
                work::failure(pool, job, work::code(&error), work::transient(&error)).await?;
            }
            return Ok(());
        }
    };
    let mut ready = Vec::new();
    for mut job in waiting {
        let Some(id) = job.refresh_request_key else {
            continue;
        };
        let status = statuses.get(&id);
        if job.document_key.is_none()
            && job.attempts <= 3
            && status.is_some_and(|s| matches!(s.state.as_str(), "queued" | "running"))
        {
            // New editions share a ten-second poll boundary. Slow providers
            // fall back to the ordinary exponential schedule after three polls.
            defer(pool, &job, Some(id), Duration::from_secs(10)).await?;
        } else if receipt_ready(pool, &job, id, status).await? {
            // Only clear the in-memory copy. Publishing still checks the row
            // version and commits the edition and receipt removal atomically.
            job.refresh_request_key = None;
            ready.push(job);
        }
    }
    prefetch_jobs(client, cache, ready.iter(), false).await;
    refresh_batch(pool, client, ready, cache).await
}

async fn receipt_ready(
    pool: &PgPool,
    job: &Job,
    id: Uuid,
    status: Option<&heya_metadata_client::api::Progress>,
) -> Result<bool> {
    match status.map(|item| item.state.as_str()) {
        Some("ready") => return Ok(true),
        Some("queued" | "running") => {
            defer(pool, job, Some(id), Duration::from_secs(30)).await?;
        }
        Some("failed")
            if status
                .is_some_and(|s| s.attempts == 0 && s.error_code.as_deref() == Some("expired")) =>
        {
            // The upstream lease ended before any provider call. Drop this
            // receipt and let the normal bounded admission path retry later.
            defer(pool, job, None, Duration::from_secs(60)).await?;
        }
        Some("missing" | "failed") => {
            let code = status
                .and_then(|s| s.error_code.as_deref())
                .unwrap_or("request_failed");
            work::failure(pool, job, code, false).await?;
        }
        None => defer(pool, job, None, Duration::from_secs(30)).await?,
        Some(_) => work::failure(pool, job, "invalid_response", false).await?,
    }
    Ok(false)
}

/// The language that most of these jobs share, and their records.
fn largest_language<'a>(jobs: impl Iterator<Item = &'a Job>) -> Option<(&'static str, Vec<Uuid>)> {
    let mut groups = std::collections::BTreeMap::<_, std::collections::BTreeSet<_>>::new();
    for job in jobs {
        let language = heya_metadata_client::api::locale(job.language.as_deref());
        if let (Some(id), Some(lang)) = (job.provider, language) {
            groups.entry(lang).or_default().insert(id);
        }
    }
    let (lang, ids) = groups.into_iter().max_by_key(|(_, ids)| ids.len())?;
    Some((lang, ids.into_iter().collect()))
}

async fn prefetch_jobs<'a>(
    client: &Client,
    cache: &mut hierarchy::EditionCache,
    jobs: impl Iterator<Item = &'a Job>,
    queue_missing: bool,
) {
    cache.clear_batch();
    if let Some((lang, ids)) = largest_language(jobs) {
        cache.prefetch(client, ids, lang, 0, queue_missing).await;
    }
}

/// Consume a newly matched hierarchy in parent order. Each level goes through
/// normal identity checks and commits before its children's jobs are read.
pub(super) async fn initial(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    target: Uuid,
    evidence: &Discovery,
    cache: &mut hierarchy::EditionCache,
) -> Result<()> {
    let depth = match evidence.kind.as_str() {
        "tv" | "anime" => 2,
        "artist" | "release_group" | "release" | "season" | "anime_season" => 1,
        _ => return Box::pin(fetch(pool, client, job, target, Some(evidence), cache)).await,
    };
    let Some(lang) = heya_metadata_client::api::locale(job.language.as_deref()) else {
        return Box::pin(fetch(pool, client, job, target, Some(evidence), cache)).await;
    };
    cache
        .prefetch(client, vec![target], lang, depth, false)
        .await;
    let result = async {
        Box::pin(fetch(pool, client, job, target, Some(evidence), cache)).await?;
        if !cache.batch.contains_key(&target) || cache.batch.len() < 2 {
            return Ok(());
        }
        let published: Vec<_> = cache.batch.keys().copied().collect();
        let mut parents = vec![job.id];
        for _ in 0..depth {
            let mut children = Job::bound_children(pool, &parents, &published).await?;
            children.retain(|child| {
                heya_metadata_client::api::locale(child.language.as_deref()) == Some(lang)
            });
            if children.is_empty() {
                break;
            }
            parents = children.iter().map(|child| child.id).collect();
            refresh_batch(pool, client, children, cache).await?;
        }
        Ok(())
    }
    .await;
    cache.clear_batch();
    result
}

async fn refresh_batch(
    pool: &PgPool,
    client: &Client,
    jobs: Vec<Job>,
    cache: &mut hierarchy::EditionCache,
) -> Result<()> {
    let mut deferred = std::collections::VecDeque::new();
    let mut ready = Vec::new();
    for job in jobs {
        if job.refresh_request_key.is_none()
            && heya_metadata_client::api::locale(job.language.as_deref())
                == cache.batch_language.as_deref()
            && job.provider.is_some_and(|id| cache.deferred.contains(&id))
        {
            deferred.push_back(job);
        } else {
            ready.push(job);
        }
    }
    refresh_side_by_side(pool, client, ready, cache).await?;
    // Large casts can fill the 4 MiB response with only a few series. Keep
    // one extra page in memory and never resubmit missing roots. Each pass
    // must consume at least one job, even for an oversized single record.
    let mut smaller = hierarchy::EditionCache::default();
    while !deferred.is_empty() {
        let chunk: Vec<_> = deferred.drain(..deferred.len().min(8)).collect();
        prefetch_jobs(client, &mut smaller, chunk.iter(), false).await;
        let progress = chunk.iter().any(|job| {
            job.provider
                .is_some_and(|id| smaller.batch.contains_key(&id))
        });
        let mut ready = Vec::new();
        for job in chunk {
            if progress
                && job
                    .provider
                    .is_some_and(|id| smaller.deferred.contains(&id))
            {
                deferred.push_back(job);
            } else {
                ready.push(job);
            }
        }
        refresh_side_by_side(pool, client, ready, &smaller).await?;
    }
    Ok(())
}

/// Songs, albums, artists or series that one lane reads at once.
const LANE_WIDTH: usize = 12;

async fn refresh_side_by_side(
    pool: &PgPool,
    client: &Client,
    jobs: Vec<Job>,
    cache: &hierarchy::EditionCache,
) -> Result<()> {
    let runs = work::families(pool, jobs, |job| job.id)
        .await?
        .into_iter()
        .map(|group| {
            let mut cache = cache.fork();
            async move {
                for job in group {
                    crate::http::give_way().await;
                    refresh_or_record(pool, client, &job, &mut cache).await?;
                }
                Ok(())
            }
        })
        .collect();
    work::run_groups(runs, LANE_WIDTH).await
}

/// A record that the service refuses must not hold back the jobs behind it.
/// An unreachable service still ends the batch.
async fn refresh_or_record(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    cache: &mut hierarchy::EditionCache,
) -> Result<()> {
    let Err(error) = refresh_one(pool, client, job, cache).await else {
        return Ok(());
    };
    match error.downcast_ref::<Error>() {
        Some(refused @ Error::Service { status, .. })
            if (400..500).contains(status) && !matches!(status, 401 | 403 | 429) =>
        {
            // The service can fetch a missing record later.
            let retry = *status == 404 || work::transient(refused);
            work::failure(pool, job, work::code(refused), retry).await?;
            Ok(())
        }
        _ => Err(error),
    }
}

pub(super) async fn refresh_one(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    cache: &mut hierarchy::EditionCache,
) -> Result<()> {
    let Some(target) = job.provider else {
        return Ok(());
    };
    if job.refresh_request_key.is_none()
        && heya_metadata_client::api::locale(job.language.as_deref())
            == cache.batch_language.as_deref()
    {
        if let Some(&receipt) = cache.pending.get(&target) {
            let delay = if job.document_key.is_none() { 10 } else { 20 };
            return defer(pool, job, Some(receipt), Duration::from_secs(delay)).await;
        }
        if cache.busy.contains(&target) {
            work::failure(pool, job, "queue_full", true).await?;
            return Ok(());
        }
    }
    let mut discovery =
        evidence::load(&mut *pool.acquire().await?, job.id, job.language.as_deref()).await?;
    if job.review_choice_key.is_some()
        && let Some(input) = &mut discovery
    {
        // A successful explicit choice supersedes conflicting scanner claims.
        input.ids.clear();
    }
    Box::pin(fetch(pool, client, job, target, discovery.as_ref(), cache)).await
}

/// What a batch read gave of a record, where that can stand for the record. A
/// release or artist that is only a name from a list is read by itself, which
/// asks its shop: it has a page here. Other kinds are not: songs and people are
/// mostly such names, and a shop request for each would gain nothing that was
/// not saved before.
fn batched(cache: &hierarchy::EditionCache, id: Uuid) -> Option<&CatalogBundle> {
    cache.batch.get(&id).filter(|item| {
        let record = &item.edition.record;
        !(record.listed && matches!(record.detail, Detail::Release(_) | Detail::Artist(_)))
    })
}

pub(super) async fn fetch(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    target: Uuid,
    discovery: Option<&Discovery>,
    cache: &mut hierarchy::EditionCache,
) -> Result<()> {
    // A verified first edition can arrive before its private receipt is
    // polled. A refresh of a previously saved edition still needs the receipt.
    let published = job.document_key.is_none()
        && batched(cache, target).is_some()
        && heya_metadata_client::api::locale(job.language.as_deref())
            == cache.batch_language.as_deref();
    if let Some(receipt) = job.refresh_request_key.filter(|_| !published) {
        let status = match client.status(receipt).await {
            Ok(status) => Some(status),
            Err(Error::Service {
                status: 404 | 410, ..
            }) => None,
            Err(error) => {
                work::failure(pool, job, work::code(&error), work::transient(&error)).await?;
                return Ok(());
            }
        };
        if !receipt_ready(pool, job, receipt, status.as_ref()).await? {
            return Ok(());
        }
    }
    let saved = match job.document_key.as_deref() {
        Some(key) if job.provider == Some(target) && job.match_state == "ready"
            && job.last_error.as_deref() != Some("catalog_stream_reset") => documents::document(key).await.unwrap_or_else(|error| {
            tracing::warn!(item=%job.id, error=%error, "metadata document revalidation requires a full read");
            Value::Null
        }),
        _ => Value::Null,
    };
    let language = heya_metadata_client::api::locale(job.language.as_deref());
    let mut tag = saved["etag"].as_str();
    let mut seen = HashSet::new();
    let mut id = target;
    loop {
        if id.is_nil() || seen.len() >= 8 || !seen.insert(id) {
            work::failure(pool, job, "invalid_redirect", false).await?;
            return Ok(());
        }
        let response = if language == cache.batch_language.as_deref()
            && id == target
            // What is here already does not wait for a shop to be asked again.
            && let Some(item) = match saved {
                Value::Null => batched(cache, id),
                _ => cache.batch.get(&id),
            } {
            let etag = item.etag.clone();
            if tag == Some(&etag) {
                Ok(Read::Unchanged { etag, fresh: false })
            } else {
                Ok(Read::Found {
                    value: item.edition.clone(),
                    etag,
                    fresh: false,
                })
            }
        } else {
            client.record(id, language, tag).await
        };
        match response {
            Ok(Read::Found { value, etag, .. }) => {
                let same =
                    saved["record"]["language"].as_str() == Some(value.record.language.as_str());
                if value.record.id != id
                    || value.revision <= 0
                    || value.record.language.is_empty()
                    || (id == target
                        && same
                        && saved["revision"]
                            .as_i64()
                            .is_some_and(|rev| rev > value.revision))
                {
                    work::failure(pool, job, "invalid_edition", false).await?;
                    return Ok(());
                }
                // A name from a list is not the record, whether the shop
                // cannot answer now or no longer has it: what was saved of
                // it stays.
                if value.record.listed
                    && saved["record"]["id"].as_str() == Some(&value.record.id.to_string())
                    && saved["record"]["listed"] != true
                {
                    let mut tx = pool.begin().await?;
                    if job.lock(&mut tx).await? {
                        sqlx::query("UPDATE entity_metadata SET refreshed_at=now(),next_retry_at=NULL,attempts=0,last_error=NULL,refresh_request_key=NULL WHERE entity_id=$1")
                            .bind(job.id).execute(&mut *tx).await?;
                        tx.commit().await?;
                    }
                    return Ok(());
                }
                return Box::pin(publish(
                    pool,
                    client,
                    job,
                    (value, &etag),
                    discovery,
                    cache,
                    None,
                ))
                .await;
            }
            Ok(Read::Unchanged { .. }) if tag.is_some() => {
                let edition: Edition = serde_json::from_value(saved.clone())?;
                let Some(children) = children(pool, client, job, &edition, cache).await? else {
                    return Ok(());
                };
                let mut tx = pool.begin().await?;
                if job.lock(&mut tx).await? {
                    hierarchy::apply(&mut tx, job.id, children).await?;
                    sqlx::query("UPDATE entity_metadata SET refreshed_at=now(),next_retry_at=NULL,attempts=0,last_error=NULL,refresh_request_key=NULL WHERE entity_id=$1")
                        .bind(job.id).execute(&mut *tx).await?;
                    tx.commit().await?;
                }
                return Ok(());
            }
            Ok(Read::Unchanged { .. }) => {
                work::failure(pool, job, "invalid_response", false).await?;
                return Ok(());
            }
            Ok(Read::Redirect(next)) => {
                id = next;
                // Ask for it: an edition of it that is already held can be
                // older than what was just merged into it.
                tag = Some("\"\"");
            }
            Ok(Read::Pending(receipt)) => {
                defer(pool, job, Some(receipt.id), receipt.retry_after).await?;
                return Ok(());
            }
            // A record that a person chose just now is reported to them instead.
            Err(Error::Service { status: 410, .. })
                if job.match_state == "ready" || job.review_choice_key.is_none() =>
            {
                return clear(pool, job).await;
            }
            Err(error) => {
                work::failure(pool, job, work::code(&error), work::transient(&error)).await?;
                return Ok(());
            }
        }
    }
}

async fn defer(pool: &PgPool, job: &Job, receipt: Option<Uuid>, delay: Duration) -> Result<()> {
    if job.attempts >= 12 {
        work::failure(pool, job, "receipt_timeout", false).await?;
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    if job.lock(&mut tx).await? {
        // Round longer waits up to a shared polling boundary. Otherwise each
        // tick fills a few vacancies and creates another tiny batch forever.
        sqlx::query("UPDATE entity_metadata SET
            attempts=CASE WHEN last_error='queue_full' AND refresh_request_key IS NULL
                          AND $3::uuid IS NOT NULL THEN 1 ELSE attempts+1 END,
            last_error=CASE WHEN last_error IN ('catalog_stream_reset','store_id_gone') THEN last_error END,
            refresh_request_key=$3,
            next_retry_at=date_bin(
                interval '10 seconds',
                now()+make_interval(secs=>greatest($2::double precision,least(300,2*(1<<least(attempts,8))))),
                timestamptz 'epoch'
            ) + interval '10 seconds'
            WHERE entity_id=$1")
            .bind(job.id).bind(delay.as_secs_f64().clamp(1.0,3600.0)).bind(receipt).execute(&mut *tx).await?;
        tx.commit().await?;
    }
    Ok(())
}

// An NFO can carry the IMDb ID of an episode or a TVmaze spin-off.
// Require both primary series IDs, a third ID, the title and the premiere
// year before discounting a single conflicting secondary identifier.
fn corroborated_series(
    wanted: &Discovery,
    record: &heya_metadata_client::api::Record,
    conflict: &str,
) -> bool {
    let third = match conflict {
        "tvmaze" => "imdb",
        "imdb" => "tvmaze",
        _ => return false,
    };
    matches!(wanted.kind.as_str(), "tv" | "anime")
        && evidence::detail_kind(&record.detail) == wanted.kind
        && ["tvdb", "tmdb", third].iter().all(|&key| {
            wanted.ids.get(key).is_some_and(|id| {
                let digits = if key == "imdb" {
                    id.strip_prefix("tt").unwrap_or_default()
                } else {
                    id
                };
                digits.parse::<u64>().is_ok_and(|n| n > 0) && record.ids.get(key) == Some(id)
            })
        })
        && wanted.year.is_some_and(|year| {
            record.date.as_deref().and_then(|date| date.get(..4)) == Some(&year.to_string())
        })
        && wanted.query.as_deref().is_some_and(|title| {
            !title.trim().is_empty()
                && title.trim().to_lowercase() == record.title.trim().to_lowercase()
        })
}

// Resolve only a single public candidate and publish the exact revision checked.
pub(super) async fn confirm_series(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    target: Uuid,
    kind: &str,
    cache: &mut hierarchy::EditionCache,
) -> Result<bool> {
    let evidence =
        evidence::load(&mut *pool.acquire().await?, job.id, job.language.as_deref()).await?;
    let Some(wanted) = evidence else {
        return Ok(false);
    };
    if wanted.kind != kind
        || !["tmdb", "tvdb"].iter().all(|key| {
            wanted
                .ids
                .get(*key)
                .is_some_and(|id| id.parse::<u64>().is_ok_and(|n| n > 0))
        })
    {
        return Ok(false);
    }
    let language = heya_metadata_client::api::locale(job.language.as_deref());
    let Ok(Read::Found { value, etag, .. }) = client.record(target, language, None).await else {
        return Ok(false);
    };
    let record = &value.record;
    if record.id != target
        || value.revision <= 0
        || record.language.is_empty()
        || evidence::detail_kind(&record.detail) != kind
        || !wanted
            .ids
            .iter()
            .all(|(key, local)| match record.ids.get(key) {
                Some(remote) => remote == local || corroborated_series(&wanted, record, key),
                None => key == "tvmaze",
            })
    {
        return Ok(false);
    }
    publish(
        pool,
        client,
        job,
        (value, &etag),
        Some(&wanted),
        cache,
        None,
    )
    .await?;
    Ok(true)
}

pub(super) async fn confirm_artist(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    target: Uuid,
    mbid: Uuid,
    cache: &mut hierarchy::EditionCache,
) -> Result<Proof> {
    let Some(wanted) =
        evidence::load(&mut *pool.acquire().await?, job.id, job.language.as_deref()).await?
    else {
        return Ok(Proof::No);
    };
    if wanted.kind != "artist" || !wanted.ids.is_empty() || mbid.is_nil() {
        return Ok(Proof::No);
    }
    let (value, etag) = match open(client, target, wanted.language.as_deref()).await {
        Ok(found) => found,
        Err(proof) => return Ok(proof),
    };
    let record = &value.record;
    if record.id != target
        || value.revision <= 0
        || record.language.is_empty()
        || evidence::detail_kind(&record.detail) != "artist"
        || record.ids.get("musicbrainz") != Some(&mbid.to_string())
    {
        return Ok(Proof::No);
    }
    let tagged = evidence::performer(pool, job.id).await?;
    let Some(name) = wanted.query.as_deref() else {
        return Ok(Proof::No);
    };
    let canonical = |s: &str| s.trim().replace(['‐', '‑'], "-").to_lowercase();
    if let Some(tag) = tagged {
        if tag != mbid
            || !std::iter::once(&record.title)
                .chain(record.original_title.iter())
                .chain(&record.aliases)
                .any(|candidate| canonical(candidate) == canonical(name))
        {
            return Ok(Proof::No);
        }
    } else if canonical(name) != canonical(&record.title) {
        return Ok(Proof::No);
    }
    let children = Box::pin(hierarchy::prepare(pool, client, job.id, &value, cache)).await?;
    if tagged.is_none() && !children.confirms_artist() {
        return Ok(Proof::No);
    }
    publish(
        pool,
        client,
        job,
        (value, &etag),
        Some(&wanted),
        cache,
        Some(children),
    )
    .await?;
    Ok(Proof::Bound)
}

/// Bind an artist without a match to the one record that its matched albums
/// credit. The record must be an artist of this name, but for accents and
/// punctuation, and when the tags give IDs, its own must be among them.
pub(super) async fn bind_credited(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    target: Uuid,
    name: &str,
    cache: &mut hierarchy::EditionCache,
) -> Result<Proof> {
    let language = heya_metadata_client::api::locale(job.language.as_deref());
    let (value, etag) = match open(client, target, language).await {
        Ok(found) => found,
        Err(proof) => return Ok(proof),
    };
    let record = &value.record;
    // The caller found this record in the credits of the artist's own work, so
    // accents and punctuation make no other artist of it.
    let canonical = super::wrong_artists::plain;
    if record.id != target
        || value.revision <= 0
        || record.language.is_empty()
        || evidence::detail_kind(&record.detail) != "artist"
        || !std::iter::once(&record.title)
            .chain(record.original_title.iter())
            .chain(&record.aliases)
            .any(|candidate| canonical(candidate) == canonical(name))
    {
        return Ok(Proof::No);
    }
    // IDs on the artist, and album artist IDs in the files of its albums.
    let tagged: Vec<(String, String)> = sqlx::query_as(
        "SELECT key,lower(value) FROM entities_details
         WHERE entity_id=$1 AND key IN ('musicbrainz','apple','deezer','musicbrainz_rejected')
         UNION
         SELECT 'musicbrainz',lower(btrim(d.value)) FROM entities a
         JOIN entities t ON t.parent_id=a.id
         JOIN entity_files x ON x.entity_id=t.id
         JOIN library_files_details d ON d.file_id=x.file_id
           AND d.key='probe_music_tag_musicbrainz_albumartistid'
         WHERE a.parent_id=$1 AND NOT EXISTS (SELECT FROM entities_details r
             WHERE r.entity_id=$1 AND r.key='musicbrainz_rejected'
               AND r.value=lower(btrim(d.value)))",
    )
    .bind(job.id)
    .fetch_all(pool)
    .await?;
    let refused = tagged.iter().any(|(key, id)| {
        let own = record.ids.get(key.trim_end_matches("_rejected"));
        if key == "musicbrainz_rejected" {
            own == Some(id)
        } else {
            // An album by several artists carries the ID of each.
            own != Some(id) && !tagged.iter().any(|(k, id)| k == key && own == Some(id))
        }
    });
    // The one performer that the tags of its songs name, if they name one.
    let performer = evidence::performer(pool, job.id).await?;
    if refused
        || performer.is_some_and(|tag| record.ids.get("musicbrainz") != Some(&tag.to_string()))
    {
        return Ok(Proof::No);
    }
    Box::pin(publish(
        pool,
        client,
        job,
        (value, &etag),
        None,
        cache,
        None,
    ))
    .await?;
    let bound: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM entity_metadata
             WHERE entity_id=$1 AND provider_entity_key=$2 AND match_state='ready')",
    )
    .bind(job.id)
    .bind(target)
    .fetch_one(pool)
    .await?;
    Ok(if bound { Proof::Bound } else { Proof::No })
}

/// Move an artist from the record that a wrong tag chose to `target`. The
/// wrong ID is remembered, so that the next scan does not restore it.
pub(super) async fn rebind_artist(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    target: Uuid,
    mbid: Uuid,
    cache: &mut hierarchy::EditionCache,
) -> Result<Proof> {
    let language = heya_metadata_client::api::locale(job.language.as_deref());
    let (value, etag) = match open(client, target, language).await {
        Ok(found) => found,
        Err(proof) => return Ok(proof),
    };
    let record = &value.record;
    if record.id != target
        || value.revision <= 0
        || record.language.is_empty()
        || evidence::detail_kind(&record.detail) != "artist"
        || record.ids.get("musicbrainz") != Some(&mbid.to_string())
    {
        return Ok(Proof::No);
    }
    // A credit can name several people and carry the ID of one of them, who is
    // not the artist of this name.
    let name: String = sqlx::query_scalar("SELECT title FROM entities WHERE id=$1")
        .bind(job.id)
        .fetch_one(pool)
        .await?;
    let canonical = super::wrong_artists::plain;
    if !std::iter::once(&record.title)
        .chain(record.original_title.iter())
        .chain(&record.aliases)
        .any(|candidate| canonical(candidate) == canonical(&name))
    {
        return Ok(Proof::No);
    }
    let mut tx = pool.begin().await?;
    if !job.lock(&mut tx).await? {
        return Ok(Proof::No);
    }
    sqlx::query(
        "WITH wrong AS (
             SELECT DISTINCT lower(value) AS value FROM entities_details
             WHERE entity_id=$1 AND key='musicbrainz' AND lower(value)<>$2
         ), dropped AS (
             DELETE FROM entities_details
             WHERE entity_id=$1 AND key='musicbrainz' AND ordinal=0 AND lower(value)<>$2
         )
         INSERT INTO entities_details(entity_id,key,ordinal,value)
         SELECT $1,'musicbrainz_rejected',
                coalesce((SELECT max(ordinal)+1 FROM entities_details
                    WHERE entity_id=$1 AND key='musicbrainz_rejected'),0)
                    +(row_number() OVER (ORDER BY value))::integer-1,value
         FROM wrong WHERE NOT EXISTS (SELECT FROM entities_details r
             WHERE r.entity_id=$1 AND r.key='musicbrainz_rejected' AND r.value=wrong.value)",
    )
    .bind(job.id)
    .bind(mbid.to_string())
    .execute(&mut *tx)
    .await?;
    // An artist's year comes from its record.
    sqlx::query(
        "UPDATE entities SET year=NULL WHERE id=$1 AND NOT EXISTS (
             SELECT FROM entity_overrides WHERE entity_id=$1 AND key='year')",
    )
    .bind(job.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Box::pin(publish(
        pool,
        client,
        job,
        (value, &etag),
        None,
        cache,
        None,
    ))
    .await?;
    let bound: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM entity_metadata
             WHERE entity_id=$1 AND provider_entity_key=$2 AND match_state='ready')",
    )
    .bind(job.id)
    .bind(target)
    .fetch_one(pool)
    .await?;
    if bound {
        // Their songs are matched again with the right artist.
        let albums: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM entities WHERE parent_id=$1 AND kind='album'")
                .bind(job.id)
                .fetch_all(pool)
                .await?;
        hierarchy::queue(&mut *pool.acquire().await?, albums).await?;
    }
    Ok(if bound { Proof::Bound } else { Proof::No })
}

/// Bind the one candidate whose title, year and artist equal ours.
pub(super) async fn confirm_title(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    target: Uuid,
    wanted: &Discovery,
    cache: &mut hierarchy::EditionCache,
) -> Result<Proof> {
    let (value, etag) = match open(client, target, wanted.language.as_deref()).await {
        Ok(found) => found,
        Err(proof) => return Ok(proof),
    };
    let record = &value.record;
    let names = std::iter::once(&record.title)
        .chain(record.original_title.iter())
        .chain(&record.aliases);
    if record.id != target
        || value.revision <= 0
        || record.language.is_empty()
        || evidence::detail_kind(&record.detail) != wanted.kind
        || evidence::year(record.date.as_deref()) != wanted.year
        || !wanted.query.as_deref().is_some_and(|title| {
            let album = matches!(wanted.kind.as_str(), "release_group" | "release");
            let readings = if album {
                evidence::untagged(title)
            } else {
                Vec::new()
            };
            names.into_iter().any(|name| {
                std::iter::once(title)
                    .chain(readings.iter().copied())
                    .any(|title| evidence::same_name(&wanted.kind, name, title))
            })
        })
    {
        return Ok(Proof::No);
    }
    Box::pin(publish(
        pool,
        client,
        job,
        (value, &etag),
        Some(wanted),
        cache,
        None,
    ))
    .await?;
    Ok(Proof::Bound)
}

/// What a check of one candidate's full record showed.
pub(super) enum Proof {
    Bound,
    /// The record is being fetched. Check again soon.
    Waiting,
    No,
}

async fn open(
    client: &Client,
    target: Uuid,
    language: Option<&str>,
) -> std::result::Result<(Edition, String), Proof> {
    match client.record(target, language, None).await {
        Ok(Read::Found { value, etag, .. }) => Ok((value, etag)),
        Ok(Read::Pending(_)) => Err(Proof::Waiting),
        Err(error) if work::transient(&error) => Err(Proof::Waiting),
        _ => Err(Proof::No),
    }
}

/// The children of a record. None when the service could not answer for this
/// item: it waits for its next turn, and the others go on.
async fn children(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    edition: &Edition,
    cache: &mut hierarchy::EditionCache,
) -> Result<Option<hierarchy::Prepared>> {
    let error = match Box::pin(hierarchy::prepare(pool, client, job.id, edition, cache)).await {
        Ok(children) => return Ok(Some(children)),
        Err(error) => error,
    };
    let Some(remote) = error
        .downcast_ref::<Error>()
        .filter(|remote| work::transient(remote))
    else {
        return Err(error);
    };
    tracing::warn!(item=%job.id, title=%edition.record.title, %error, "could not read a record's children");
    work::failure(pool, job, work::code(remote), true).await?;
    Ok(None)
}

async fn publish(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    snapshot: (Edition, &str),
    wanted: Option<&Discovery>,
    cache: &mut hierarchy::EditionCache,
    prepared: Option<hierarchy::Prepared>,
) -> Result<()> {
    let (edition, etag) = snapshot;
    let record = &edition.record;
    if let Some(wanted) = wanted {
        let kind = evidence::detail_kind(&record.detail);
        // The service keeps a show once, as TV or as anime.
        let compatible = wanted.kind.trim_start_matches("anime_")
            == kind.trim_start_matches("anime_")
            || matches!(
                (wanted.kind.as_str(), kind),
                ("tv", "anime") | ("anime", "tv")
            )
            || (wanted.kind == "release_group" && kind == "release")
            || (wanted.kind == "release" && kind == "release_group");
        // A derived filename slot is not a competing provider claim when the
        // sequence matcher proved a different slot in this very same series.
        let mut conflict = false;
        for (key, value) in &wanted.ids {
            let Some(other) = record.ids.get(key) else {
                continue;
            };
            if value == other {
                continue;
            }
            if key == "musicbrainz"
                && matches!(kind, "artist" | "release_group" | "release" | "recording")
                && record
                    .evidence
                    .get(&format!("ids.musicbrainz.{value}"))
                    .is_some_and(|proof| {
                        proof.source == "musicbrainz" && proof.rule == "permanent_redirect"
                    })
            {
                continue;
            }
            if corroborated_series(wanted, record, key) {
                continue;
            }
            if key == "tmdb_order"
                && kind == "episode"
                && job.provider == Some(record.id)
                && job.match_state == "ready"
                && job.lookup_request_key.is_none()
                && hierarchy::same_series_episode(pool, job.id, value, other, record).await?
            {
                continue;
            }
            // An episode ID that the file's own NFO states beats a place
            // counted by number, which TMDB can count differently.
            if key == "tmdb_order"
                && matches!(kind, "episode" | "anime_episode")
                && let Some(tvdb) = record.ids.get("tvdb")
                && hierarchy::sidecar_names(client, pool, job.id, record, tvdb, kind == "episode")
                    .await?
            {
                continue;
            }
            if key == "tmdb_order"
                && kind == "anime_season"
                && hierarchy::season_holds(client, pool, job.id, record).await?
            {
                continue;
            }
            conflict = true;
            break;
        }
        let refused = match compatible {
            true => super::storefront::refusal(client, pool, job.id, wanted, record).await?,
            false => None,
        };
        let rejected_store = refused.is_some();
        if let Some(reason) = refused
            && job.provider.is_none()
            && job.document_key.is_none()
            && job.review_choice_key.is_none()
        {
            return super::items::reject_storefront(pool, job, reason).await;
        }
        if !compatible || conflict || rejected_store {
            work::failure(pool, job, "binding_conflict", false).await?;
            return Ok(());
        }
    }
    // A tag can give a song the ID of another one.
    if super::listed::tagged::refused(pool, client, job, record).await? {
        return Ok(());
    }
    if job.document_key.is_none()
        && job.review_choice_key.is_none()
        && let Some(proof) = super::storefront::needs_tracks(pool, job, record).await?
    {
        match super::storefront::album_fits(client, pool, job.id, record, proof).await? {
            Some(true) => {}
            None if job.attempts < 5 => {
                return defer(pool, job, None, Duration::from_secs(60)).await;
            }
            _ => return super::items::reject_unproven(pool, job).await,
        }
    }
    let load = async {
        if let Some(item) = cache.batch.get(&record.id)
            && item.etag == etag
            && item.edition.revision == edition.revision
        {
            return Ok(display_links::bundled(&edition, &item.links));
        }
        display_links::load(client, &edition).await
    };
    let (display, links) = match tokio::time::timeout(Duration::from_secs(30), load).await {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => {
            let remote = err.downcast_ref::<Error>();
            let retry =
                remote.is_some_and(work::transient) || err.to_string() == "revision_changed";
            work::failure(
                pool,
                job,
                remote.map_or("display_links_failed", work::code),
                retry,
            )
            .await?;
            return Ok(());
        }
        Err(_) => {
            work::failure(pool, job, "display_links_timeout", true).await?;
            return Ok(());
        }
    };
    let children = match prepared {
        Some(children) => children,
        None => match children(pool, client, job, &edition, cache).await? {
            Some(children) => children,
            None => return Ok(()),
        },
    };
    // A wrong release ID in the tags: none of our songs is on the record.
    if job.document_key.is_none() && job.review_choice_key.is_none() && children.tracks_differ() {
        return super::items::reject_unproven(pool, job).await;
    }
    // Albums and songs keep whom their record credits.
    let credited = match evidence::detail_kind(&record.detail) {
        "release" | "release_group" | "recording" => {
            Some(super::wrong_artists::published(client, record.id).await)
        }
        _ => None,
    };
    let mut doc = serde_json::to_value(&edition)?;
    doc["etag"] = Value::String(etag.to_owned());
    doc["display_links"] = display.clone();
    if matches!(record.detail, Detail::Tv(_) | Detail::Anime(_))
        && let Some(previous) = job.document_key.as_deref()
    {
        episodes::keep(&mut doc, previous).await;
    }
    let mut tx = pool.begin().await?;
    if !job.lock(&mut tx).await? {
        return Ok(());
    }
    let artwork = artwork(
        &doc["record"]["artwork"],
        evidence::detail_kind(&record.detail),
    );
    let key = documents::write(&mut tx, doc).await?;
    // Another choice than the one that the mark tells of.
    if job.review_choice_key.is_some() || job.provider.is_some_and(|id| id != record.id) {
        unmark(&mut tx, job.id).await?;
    }
    writer::apply(&mut tx, job.id, record, artwork, &links).await?;
    let credits_changed = match &credited {
        Some(credited) => credited.write(&mut tx, job.id).await?,
        None => false,
    };
    credits::apply(&mut tx, job.id, record, &display).await?;
    collections::apply(&mut tx, job.id, &display, &record.language).await?;
    sqlx::query("UPDATE entity_metadata SET provider_entity_key=$2,document_key=$3,
        match_state='ready',language=coalesce(language,'en-US'),refreshed_at=now(),
        next_retry_at=NULL,attempts=0,last_error=NULL,refresh_request_key=NULL,dismissed_fingerprint=NULL,
        names_for=NULL WHERE entity_id=$1")
        .bind(job.id).bind(record.id).bind(key).execute(&mut *tx).await?;
    // A child can close while its parent is first being published: it was not
    // among those read, and found no published parent to read again.
    if job.document_key.is_none() {
        sqlx::query(
            "UPDATE entity_metadata SET next_retry_at=now() WHERE entity_id=$1 AND EXISTS (
                SELECT FROM entities c JOIN entity_metadata m ON m.entity_id=c.id
                WHERE c.parent_id=$1 AND c.available AND m.match_state='no_match'
                  AND m.provider_entity_key IS NULL AND c.id NOT IN (SELECT unnest($2::uuid[])))",
        )
        .bind(job.id)
        .bind(children.seen())
        .execute(&mut *tx)
        .await?;
    }
    hierarchy::apply(&mut tx, job.id, children).await?;
    // Last, as it holds the rows of the artists until the commit.
    if credits_changed {
        super::wrong_artists::unsettle(&mut tx, &[record.id]).await?;
    }
    tx.commit().await?;
    Ok(())
}

fn artwork(images: &Value, kind: &str) -> Vec<(&'static str, String)> {
    let poster = match kind {
        "artist" => "artwork_portrait",
        "book" | "audiobook" | "release" | "release_group" | "recording" => "artwork_cover",
        _ => "artwork_poster",
    };
    [
        ("poster", poster),
        ("backdrop", "artwork_backdrop"),
        ("logo", "artwork_logo"),
        ("still", "artwork_still"),
    ]
    .into_iter()
    .filter_map(|(slot, key)| crate::http::choose_artwork(images, slot).map(|path| (key, path)))
    .collect()
}

async fn unmark(tx: &mut Tx<'_>, id: Uuid) -> Result<()> {
    sqlx::query("DELETE FROM entities_details WHERE entity_id=$1 AND key=$2")
        .bind(id)
        .bind(super::listed::CHOICE)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) async fn clear_projection(tx: &mut Tx<'_>, id: Uuid) -> Result<()> {
    unmark(tx, id).await?;
    writer::clear(tx, id).await?;
    credits::clear(tx, id).await?;
    collections::apply(tx, id, &Value::Null, "und").await?;
    sqlx::query("UPDATE tv_series SET status=NULL WHERE id=$1 AND status IS NOT NULL")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "UPDATE music_albums SET release_type=NULL WHERE id=$1 AND release_type IS NOT NULL",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    super::apply_edits(tx, &[id]).await?;
    Ok(())
}

/// The record of an item is gone. The item is looked for again like a new one:
/// a season or an episode through its parent, any other by itself.
async fn clear(pool: &PgPool, job: &Job) -> Result<()> {
    // One that went before it was ever read may be found once more, so the
    // next search waits.
    let read = job.document_key.is_some();
    let mut tx = pool.begin().await?;
    // The parent is locked first, as its publication does.
    let parent: Option<Option<Uuid>> = sqlx::query_scalar(
        "SELECT parent_id FROM entities WHERE id=$1 AND kind IN ('season','episode')",
    )
    .bind(job.id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(parent) = parent {
        sqlx::query("SELECT FROM entity_metadata WHERE entity_id=$1 FOR NO KEY UPDATE")
            .bind(parent)
            .execute(&mut *tx)
            .await?;
    }
    if !job.lock(&mut tx).await? {
        return Ok(());
    }
    clear_projection(&mut tx, job.id).await?;
    // What a person dismissed or took back is not searched for by itself.
    sqlx::query(
        "UPDATE entity_metadata SET provider_entity_key=NULL,document_key=NULL,
            match_state=CASE WHEN x.waits THEN 'no_match' ELSE 'queued' END,
            next_retry_at=CASE WHEN NOT x.waits THEN
                now()+make_interval(hours=>CASE WHEN $3 THEN 0 ELSE 6 END) END,
            last_error=NULL,refreshed_at=NULL,attempts=0,lookup_retry_key=$4,
            lookup_request_key=NULL,refresh_request_key=NULL,review_choice_key=NULL
         FROM (SELECT $2 OR dismissed_fingerprint IS NOT NULL AS waits
               FROM entity_metadata WHERE entity_id=$1) x
         WHERE entity_id=$1",
    )
    .bind(job.id)
    .bind(parent.is_some())
    .bind(read)
    .bind(Uuid::now_v7())
    .execute(&mut *tx)
    .await?;
    if let Some(parent) = parent.flatten()
        && read
    {
        hierarchy::queue(&mut tx, vec![parent]).await?;
    }
    tx.commit().await.context("remove deleted metadata edition")
}
