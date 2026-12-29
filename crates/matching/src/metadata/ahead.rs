//! Read documents ahead of matching. The queue is known, so nobody has to wait
//! for the artist of the next songs.
use anyhow::Result;
use heya_metadata_client::Client;
use sqlx::PgPool;
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;

/// Queued items that are looked at. Their albums and artists are far fewer.
const QUEUED: i64 = 1_500;
const PAUSE: Duration = Duration::from_secs(3);
const IDLE: Duration = Duration::from_secs(30);

pub(super) async fn run(pool: &PgPool, client: &Client) {
    loop {
        let pause = match pass(pool, client).await {
            Ok(true) => PAUSE,
            Ok(false) => IDLE,
            Err(error) => {
                // Matching reads what is missing here by itself.
                tracing::debug!(target: "heya::metadata::ahead", %error, "could not read documents ahead");
                IDLE
            }
        };
        tokio::time::sleep(pause).await;
    }
}

/// The settled albums and artists of the next queued songs and albums. Records
/// that changed are read by themselves, so they need no document.
async fn pass(pool: &PgPool, client: &Client) -> Result<bool> {
    let next: Vec<(Uuid, Option<String>)> = sqlx::query_as(
        "WITH queued AS MATERIALIZED (
            SELECT m.entity_id FROM entity_metadata m
            WHERE m.match_state='queued' AND m.kind='track' AND m.next_retry_at<=now()
            ORDER BY m.next_retry_at,m.entity_id LIMIT $1),
         parents AS MATERIALIZED (
            SELECT next.entity_id FROM unnest(ARRAY['album','season','episode']) k(kind)
            CROSS JOIN LATERAL (
                SELECT m.entity_id,m.next_retry_at FROM entity_metadata m
                WHERE m.match_state='queued' AND m.kind=k.kind AND m.next_retry_at<=now()
                ORDER BY m.next_retry_at,m.entity_id LIMIT 200) next
            ORDER BY next.next_retry_at,next.entity_id LIMIT 200),
         above AS (
            SELECT DISTINCT e.parent_id AS id FROM (TABLE queued UNION ALL TABLE parents) q
            JOIN entities e ON e.id=q.entity_id WHERE e.parent_id IS NOT NULL)
         SELECT DISTINCT m.provider_entity_key,m.language FROM above
         JOIN entity_metadata m ON m.entity_id=above.id
         WHERE m.match_state='ready' AND m.provider_entity_key IS NOT NULL",
    )
    .bind(QUEUED)
    .fetch_all(pool)
    .await?;
    let found = !next.is_empty();
    let mut groups = BTreeMap::<_, Vec<Uuid>>::new();
    for (id, language) in next {
        let language = heya_metadata_client::api::locale(language.as_deref());
        groups.entry(language).or_default().push(id);
    }
    for (language, ids) in groups {
        client.preload(&ids, language, false).await?;
    }
    Ok(found)
}
