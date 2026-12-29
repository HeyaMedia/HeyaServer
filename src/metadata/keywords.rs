//! Fill keyword rows for items that were matched before keywords were stored.
//!
//! It reads the saved records only. The server setting `keyword_fill` holds the
//! last item done, then `done`. A publication writes the keywords itself.
use super::{documents, writer};
use anyhow::Result;
use serde_json::Value;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const MARKER: &str = "keyword_fill";
const BATCH: i64 = 50;

/// Run one batch at a time until every item is done, then wait for the worker to stop.
pub async fn fill_keywords(pool: &PgPool) -> Result<()> {
    loop {
        match step(pool).await {
            Ok(true) => tokio::time::sleep(Duration::from_millis(200)).await,
            Ok(false) => return std::future::pending().await,
            Err(error) => {
                tracing::warn!(%error, "could not fill keywords");
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        }
    }
}

async fn step(pool: &PgPool) -> Result<bool> {
    let marker: Option<String> =
        sqlx::query_scalar("SELECT value FROM config WHERE account_id IS NULL AND key=$1")
            .bind(MARKER)
            .fetch_optional(pool)
            .await?;
    if marker.as_deref() == Some("done") {
        return Ok(false);
    }
    let after = marker
        .and_then(|value| Uuid::parse_str(&value).ok())
        .unwrap_or_default();
    let items: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT e.id,m.document_key FROM entities e JOIN entity_metadata m ON m.entity_id=e.id
         WHERE e.id>$1 AND e.kind IN ('movie','series') AND m.document_key IS NOT NULL
         ORDER BY e.id LIMIT $2",
    )
    .bind(after)
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    for (id, key) in &items {
        // An unreadable record is replaced, keywords included, by its next refresh.
        match documents::document(key).await {
            Ok(document) => store(pool, *id, key, &document).await?,
            Err(error) => tracing::warn!(%id, %error, "could not read a saved record"),
        }
    }
    let next = items
        .last()
        .map_or_else(|| "done".into(), |(id, _)| id.to_string());
    sqlx::query(
        "INSERT INTO config(account_id,key,value) VALUES(NULL,$1,$2)
         ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=now()",
    )
    .bind(MARKER)
    .bind(next)
    .execute(pool)
    .await?;
    Ok(!items.is_empty())
}

async fn store(pool: &PgPool, id: Uuid, key: &str, document: &Value) -> Result<()> {
    let values: Vec<String> = writer::keywords(
        document["record"]["detail"]["data"]["keywords"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str),
    )
    .map(|(_, value)| value)
    .collect();
    if values.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    // A newer record wrote its own keywords while this one was read.
    let current: Option<Uuid> = sqlx::query_scalar(
        "SELECT entity_id FROM entity_metadata WHERE entity_id=$1 AND document_key=$2 FOR UPDATE",
    )
    .bind(id)
    .bind(key)
    .fetch_optional(&mut *tx)
    .await?;
    if current.is_none() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
         SELECT 'detail',$1,'keyword',$3+v.n::integer-1,v.value
         FROM unnest($2::text[]) WITH ORDINALITY v(value,n)
         ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(values)
    .bind(writer::PROVIDER_ORDINAL)
    .execute(&mut *tx)
    .await?;
    super::apply_edits(&mut tx, &[id]).await?;
    tx.commit().await?;
    Ok(())
}
