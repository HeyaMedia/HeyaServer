//! Sorts the items that wait for a match review by why they wait, so that a
//! list can be filtered and counted. It never accepts anything.

use std::{collections::HashMap, sync::OnceLock, time::Duration};

use heya_metadata_client::{Client, api::LookupState};
use sqlx::postgres::PgAdvisoryLock;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{cache, review, *};
use crate::metadata::{acoustid, review_client};

const BATCH: i64 = 20;
/// Between two batches, and after a pass that found nothing or no room.
const PAUSE: Duration = Duration::from_secs(5);
const IDLE: Duration = Duration::from_secs(60);
/// The reads of one batch.
const WAIT: Duration = Duration::from_secs(30);
/// An item whose candidates could not be read is tried again after this.
const AGAIN: Duration = Duration::from_secs(3600);

pub async fn sort_reviews(pool: PgPool, stop: CancellationToken) -> anyhow::Result<()> {
    let work = async {
        let mut failed: HashMap<Uuid, Instant> = HashMap::new();
        crate::runtime::after_start(60).await;
        loop {
            let pause = match pass(&pool, &mut failed).await {
                Ok(true) => PAUSE,
                Ok(false) => IDLE,
                Err(error) => {
                    tracing::warn!(target: "heya::http::admin::metadata::grouping", %error, "could not sort the items that wait for review");
                    IDLE
                }
            };
            tokio::time::sleep(pause).await;
        }
    };
    stop.run_until_cancelled(work).await;
    Ok(())
}

/// A client that leaves the service's places to what a person asks for.
pub(super) fn unattended_client() -> Option<&'static Client> {
    static CLIENT: OnceLock<Option<Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| review_client().ok().map(Client::background))
        .as_ref()
}

/// False when there is nothing to do now.
async fn pass(pool: &PgPool, failed: &mut HashMap<Uuid, Instant>) -> anyhow::Result<bool> {
    let Some(client) = unattended_client() else {
        return Ok(false);
    };
    // Matching comes first. Without free places it has the service to itself.
    if client.lookup_places().await == 0 {
        return Ok(false);
    }
    // Only one server process does this at a time.
    let lock = PgAdvisoryLock::new("heya:metadata:review_groups");
    let Some(_guard) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok(false);
    };
    failed.retain(|_, at| at.elapsed() < AGAIN);
    let waiting: Vec<(Uuid, String, String, Uuid)> = sqlx::query_as(
        "SELECT e.id,e.kind,e.display_title,m.lookup_request_key
         FROM entity_metadata m JOIN entities e ON e.id=m.entity_id AND e.available
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id IS NULL
           AND c.key='metadata_lookups' AND c.value='true'
         WHERE m.match_state='needs_review' AND m.lookup_request_key IS NOT NULL
           AND m.review_group_key IS DISTINCT FROM m.lookup_request_key
           AND m.entity_id<>ALL($1)
         ORDER BY m.review_group_key IS NOT NULL,m.entity_id DESC LIMIT $2",
    )
    .bind(failed.keys().copied().collect::<Vec<_>>())
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    if waiting.is_empty() {
        return Ok(false);
    }
    let (started, asked) = (Instant::now(), waiting.len());
    let mut sorted = 0;
    let receipts: HashMap<Uuid, Uuid> = waiting.iter().map(|row| (row.0, row.3)).collect();
    let items = waiting
        .into_iter()
        .map(|(id, kind, title, _)| (id, kind, title))
        .collect();
    let groups = cache::unattended(review::groups(pool, items, Instant::now() + WAIT))
        .await
        .map_err(|error| anyhow::anyhow!(error.into_problem().1.code))?;
    for (item, group) in groups {
        let Some(&receipt) = receipts.get(&item) else {
            continue;
        };
        // An empty answer also comes from a lookup that the service forgot.
        let group = match group {
            Some("none") => acoustid::answer(pool, client, receipt)
                .await
                .ok()
                .filter(|found| {
                    matches!(found.state, LookupState::NeedsSelection)
                        && found.candidates.is_empty()
                })
                .map(|_| "none"),
            other => other,
        };
        let Some(group) = group else {
            failed.insert(item, Instant::now());
            continue;
        };
        sqlx::query(
            "UPDATE entity_metadata SET review_group=$3,review_group_key=$2
             WHERE entity_id=$1 AND match_state='needs_review' AND lookup_request_key=$2",
        )
        .bind(item)
        .bind(receipt)
        .bind(group)
        .execute(pool)
        .await?;
        sorted += 1;
    }
    tracing::info!(target: "heya::http::admin::metadata::grouping",
        asked,
        sorted,
        seconds = started.elapsed().as_secs(),
        "sorted items that wait for review"
    );
    Ok(true)
}
