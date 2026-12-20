//! Queue shared catalogue links outside the client HTTP path.
mod project;
#[cfg(test)]
mod tests;
mod urls;

use super::{Tx, items};
use anyhow::{Context, Result};
use heya_metadata_client::{
    Client, Error, Uuid,
    api::{Link, LinkQuery, Record},
};
use serde_json::{Value, json};
use sqlx::{PgPool, types::Json};
use std::time::Duration;

const PAGE_SIZE: i64 = 100;

/// Read a display bundle for an item the caller has already authorized.
/// The returned object contains catalog identities only.
pub async fn display_links(pool: &PgPool, item: Uuid) -> sqlx::Result<Value> {
    let details = sqlx::query_scalar(
        "SELECT c.details FROM metadata_display_binding b
         JOIN metadata_display_link c USING (entity_id,language,actual_language,revision)
         WHERE b.id=$1 AND c.details IS NOT NULL",
    )
    .bind(item)
    .fetch_optional(pool)
    .await?;
    Ok(details.unwrap_or_else(|| json!({})))
}

pub(super) async fn queue(
    pool: &PgPool,
    library: Option<&str>,
    item: Option<Uuid>,
    limit: i64,
    retry_errors: bool,
) -> Result<u64> {
    let library_id: Option<Uuid> = if let Some(name) = library {
        Some(
            sqlx::query_scalar("SELECT id FROM library WHERE name=$1 AND enrich")
                .bind(name)
                .fetch_optional(pool)
                .await?
                .context("expected a library with metadata lookups enabled")?,
        )
    } else {
        None
    };
    let result = sqlx::query(
        "WITH candidates AS MATERIALIZED (
            SELECT DISTINCT b.entity_id,b.language,b.actual_language,b.revision
            FROM metadata_display_binding b LEFT JOIN metadata_display_link old USING (entity_id,language)
            WHERE b.enrich AND ($1::uuid IS NULL OR b.library_id=$1) AND ($2::uuid IS NULL OR b.id=$2)
               AND (old.entity_id IS NULL OR (old.revision,old.actual_language)<>(b.revision,b.actual_language)
                    OR ($4 AND old.due IS NULL AND old.error_code IS NOT NULL))
            ORDER BY b.entity_id,b.language LIMIT $3
         ), current AS MATERIALIZED (
            SELECT s.entity_id,s.language,s.actual_language,s.revision FROM candidates
            JOIN metadata_snapshot s USING (entity_id,language,actual_language,revision)
            WHERE NOT s.reset_revision
            ORDER BY s.entity_id,s.language FOR SHARE OF s
         )
         INSERT INTO metadata_display_link AS cache(entity_id,language,actual_language,revision)
         SELECT entity_id,language,actual_language,revision FROM current ORDER BY entity_id,language
         ON CONFLICT(entity_id,language) DO UPDATE SET revision=excluded.revision,
           actual_language=excluded.actual_language,generation=excluded.generation,
           details=NULL,due=now(),attempts=0,error_code=NULL
         WHERE (cache.revision,cache.actual_language)<>(excluded.revision,excluded.actual_language)
           OR ($4 AND cache.due IS NULL AND cache.error_code IS NOT NULL)",
    )
    .bind(library_id)
    .bind(item)
    .bind(limit)
    .bind(retry_errors)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// Refresh requested bundles after snapshot publication, including restores
/// that reuse a revision number.
pub(super) async fn published(
    tx: &mut Tx<'_>,
    id: Uuid,
    language: &str,
    actual_language: &str,
    revision: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO metadata_display_link(entity_id,language,actual_language,revision)
         SELECT $1,$2,$3,$4 WHERE EXISTS (
            SELECT FROM metadata_display_binding WHERE entity_id=$1 AND language=$2 AND enrich)
         ON CONFLICT(entity_id,language) DO UPDATE SET generation=gen_random_uuid(),due=now(),
           revision=excluded.revision,actual_language=excluded.actual_language,details=NULL,attempts=0,error_code=NULL",
    )
    .bind(id)
    .bind(language)
    .bind(actual_language)
    .bind(revision)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Job {
    entity_id: Uuid,
    language: String,
    actual_language: String,
    revision: i64,
    generation: Uuid,
    record: Json<Record>,
}

enum ReadError {
    Revision,
    Invalid,
    Remote(Error),
}

async fn load(client: &Client, job: &Job) -> Result<Value, ReadError> {
    let mut links = Vec::<Link>::new();
    for (relation, pages) in project::relations(&job.record.detail) {
        if !job
            .record
            .counts
            .get(*relation)
            .is_some_and(|count| *count > 0)
        {
            continue;
        }
        for page_no in 0..*pages {
            let offset = i64::from(page_no) * PAGE_SIZE;
            let page = client
                .links(
                    job.entity_id,
                    &LinkQuery {
                        relation: Some((*relation).into()),
                        language: Some(job.actual_language.clone()),
                        limit: Some(PAGE_SIZE),
                        offset: Some(offset),
                        ..Default::default()
                    },
                )
                .await
                .map_err(ReadError::Remote)?;
            if page.revision != job.revision {
                return Err(ReadError::Revision);
            }
            if page.links.len() > PAGE_SIZE as usize
                || page.links.iter().any(|link| link.relation != *relation)
                || page.next.is_some_and(|next| {
                    next != offset + PAGE_SIZE || page.links.len() != PAGE_SIZE as usize
                })
            {
                return Err(ReadError::Invalid);
            }
            links.extend(page.links);
            if page.next.is_none() {
                break;
            }
        }
    }
    Ok(project::details(&job.record, &links))
}

pub(super) async fn tick(pool: &PgPool, client: &Client) -> Result<usize> {
    let Some(job) = sqlx::query_as::<_, Job>(
        "SELECT c.entity_id,c.language,c.actual_language,c.revision,c.generation,
                s.edition->'record' AS record
         FROM metadata_display_link c
         JOIN metadata_snapshot s USING (entity_id,language,actual_language,revision)
         WHERE c.due<=now() AND EXISTS(
            SELECT FROM metadata_display_binding b
            WHERE b.entity_id=c.entity_id AND b.language=c.language AND b.enrich)
         ORDER BY c.due,c.entity_id,c.language LIMIT 1",
    )
    .fetch_optional(pool)
    .await?
    else {
        return Ok(0);
    };
    let result = tokio::time::timeout(Duration::from_secs(30), load(client, &job)).await;
    let (details, error, retry, recheck) = match &result {
        Ok(Ok(details)) => (Some(Json(details)), None, false, false),
        Ok(Err(ReadError::Revision)) => (None, Some("revision_changed"), true, true),
        Ok(Err(ReadError::Invalid)) => (None, Some("invalid_links"), false, false),
        Ok(Err(ReadError::Remote(error))) => (
            None,
            Some(items::code(error)),
            items::transient(error),
            false,
        ),
        Err(_) => (None, Some("timeout"), true, false),
    };
    let saved = sqlx::query(
        "UPDATE metadata_display_link c SET details=$4,error_code=$5,
           attempts=CASE WHEN $5::text IS NULL THEN 0 ELSE attempts+1 END,
           due=CASE WHEN $6 AND attempts<5 THEN now()+make_interval(secs=>30*(1<<attempts)) END
         WHERE c.entity_id=$1 AND c.language=$2 AND c.generation=$3
           AND EXISTS(SELECT FROM metadata_display_binding b
             WHERE b.entity_id=c.entity_id AND b.language=c.language AND b.enrich)",
    )
    .bind(job.entity_id)
    .bind(&job.language)
    .bind(job.generation)
    .bind(details)
    .bind(error)
    .bind(retry)
    .execute(pool)
    .await?;
    if recheck && saved.rows_affected() != 0 {
        sqlx::query(
            "UPDATE metadata_snapshot SET wanted=true,due=now()
             WHERE entity_id=$1 AND language=$2 AND revision=$3 AND NOT wanted AND error_code IS NULL",
        )
        .bind(job.entity_id)
        .bind(&job.language)
        .bind(job.revision)
        .execute(pool)
        .await?;
    }
    Ok(saved.rows_affected() as usize)
}
