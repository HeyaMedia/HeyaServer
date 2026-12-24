//! Fetch display relationships for the exact provider edition being published.
mod project;
#[cfg(test)]
mod tests;
mod urls;

use super::{documents, snapshots};
use anyhow::{Result, ensure};
use heya_metadata_client::{
    Client, Uuid,
    api::{Edition, Link, LinkQuery},
};
use serde_json::{Value, json};
use sqlx::PgPool;

const PAGE_SIZE: i64 = 100;

/// Read the requested title's links and record from the same authorized edition.
/// Child cards use their batched catalog projection and never open documents.
pub async fn display_links(pool: &PgPool, item: Uuid) -> sqlx::Result<(Value, Value)> {
    let key: Option<String> =
        sqlx::query_scalar("SELECT document_key FROM entity_metadata WHERE entity_id=$1")
            .bind(item)
            .fetch_optional(pool)
            .await?
            .flatten();
    let Some(key) = key else {
        return Ok((json!({}), Value::Null));
    };
    let mut value = documents::document(&key)
        .await
        .map_err(|err| sqlx::Error::Protocol(err.to_string()))?;
    let Some(fields) = value.as_object_mut() else {
        return Ok((json!({}), Value::Null));
    };
    let mut links = fields.remove("display_links").unwrap_or_else(|| json!({}));
    // Saved links keep the provider's addresses. Clients get our own.
    crate::http::item_pictures(item, &mut links);
    Ok((links, fields.remove("record").unwrap_or_default()))
}

pub(super) async fn queue(
    pool: &PgPool,
    library: Option<&str>,
    item: Option<Uuid>,
    limit: i64,
    retry_errors: bool,
) -> Result<u64> {
    let mut conn = pool.acquire().await?;
    snapshots::queue_page(&mut conn, library, item, limit, retry_errors, true).await
}

pub(super) fn bundled(edition: &Edition, source: &[Link]) -> (Value, Vec<Link>) {
    let mut links = Vec::new();
    for (relation, pages) in project::relations(&edition.record.detail) {
        if edition
            .record
            .counts
            .get(*relation)
            .copied()
            .unwrap_or_default()
            > 0
        {
            links.extend(
                source
                    .iter()
                    .filter(|link| link.relation == *relation)
                    .take(*pages as usize * PAGE_SIZE as usize)
                    .cloned(),
            );
        }
    }
    (project::details(&edition.record, &links), links)
}

pub(super) async fn load(client: &Client, edition: &Edition) -> Result<(Value, Vec<Link>)> {
    let record = &edition.record;
    let mut links = Vec::new();
    for (relation, pages) in project::relations(&record.detail) {
        if record.counts.get(*relation).copied().unwrap_or_default() == 0 {
            continue;
        }
        for page_no in 0..*pages {
            let offset = i64::from(page_no) * PAGE_SIZE;
            let page = client
                .links(
                    record.id,
                    &LinkQuery {
                        relation: Some((*relation).into()),
                        language: Some(record.language.clone()),
                        limit: Some(PAGE_SIZE),
                        offset: Some(offset),
                        ..Default::default()
                    },
                )
                .await?;
            ensure!(page.revision == edition.revision, "revision_changed");
            ensure!(
                page.links.len() <= PAGE_SIZE as usize
                    && page.links.iter().all(|link| link.relation == *relation)
                    && page
                        .next
                        .is_none_or(|next| next == offset + PAGE_SIZE
                            && page.links.len() == PAGE_SIZE as usize),
                "invalid_links"
            );
            links.extend(page.links);
            if page.next.is_none() {
                break;
            }
        }
    }
    Ok((project::details(record, &links), links))
}
