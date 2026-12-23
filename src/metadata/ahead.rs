//! Read documents ahead of matching. The queue is known, so nobody has to wait
//! for the artist of the next songs.
use anyhow::Result;
use heya_metadata_client::Client;
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Queued items that are looked at. Their albums and artists are far fewer.
const QUEUED: i64 = 1_500;
/// Saved records that changed at the service, as many as two passes take.
const CHANGED: i64 = 64;
const PAUSE: Duration = Duration::from_secs(3);
const IDLE: Duration = Duration::from_secs(30);
/// A changed record stays queued for a while. Ask for its newest version once.
const ASKED_FOR: Duration = Duration::from_secs(300);

pub(super) async fn run(pool: &PgPool, client: &Client) {
    let mut asked = HashMap::new();
    loop {
        let pause = match pass(pool, client, &mut asked).await {
            Ok(true) => PAUSE,
            Ok(false) => IDLE,
            Err(error) => {
                // Matching reads what is missing here by itself.
                tracing::debug!(%error, "could not read documents ahead");
                IDLE
            }
        };
        tokio::time::sleep(pause).await;
    }
}

/// The settled albums and artists of the next queued songs and albums, and the
/// next records to read again.
async fn pass(pool: &PgPool, client: &Client, asked: &mut HashMap<Uuid, Instant>) -> Result<bool> {
    let next: Vec<(Uuid, Option<String>, bool)> = sqlx::query_as(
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
            JOIN entities e ON e.id=q.entity_id WHERE e.parent_id IS NOT NULL),
         changed AS MATERIALIZED (
            SELECT m.provider_entity_key,m.language FROM entity_metadata m
            WHERE m.match_state='ready' AND m.next_retry_at<=now()
              AND m.refresh_request_key IS NULL AND m.document_key IS NOT NULL
            ORDER BY m.next_retry_at,m.entity_id LIMIT $2)
         SELECT m.provider_entity_key,m.language,false FROM above
         JOIN entity_metadata m ON m.entity_id=above.id
         WHERE m.match_state='ready' AND m.provider_entity_key IS NOT NULL
         UNION SELECT provider_entity_key,language,true FROM changed
         WHERE provider_entity_key IS NOT NULL",
    )
    .bind(QUEUED)
    .bind(CHANGED)
    .fetch_all(pool)
    .await?;
    let found = !next.is_empty();
    asked.retain(|_, at| at.elapsed() < ASKED_FOR);
    let mut groups = BTreeMap::<_, Vec<Uuid>>::new();
    for (id, language, changed) in next {
        if changed && asked.insert(id, Instant::now()).is_some() {
            continue;
        }
        let language = heya_metadata_client::api::locale(language.as_deref());
        groups.entry((language, changed)).or_default().push(id);
    }
    for ((language, changed), ids) in groups {
        client.preload(&ids, language, changed).await?;
    }
    Ok(found)
}
