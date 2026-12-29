//! Fetch and publish immutable editions. HTTP never spans a database transaction.
use super::work::ACTIVE;
use super::{Tx, collections, credits, writer};
use anyhow::Result;
use serde_json::Value;
use sqlx::PgConnection;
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
pub async fn relanguage(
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

pub async fn queue_page(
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

pub async fn unmark(tx: &mut Tx<'_>, id: Uuid) -> Result<()> {
    sqlx::query("DELETE FROM entity_fields WHERE field_type='detail' AND entity_id=$1 AND key=$2")
        .bind(id)
        .bind(CHOICE)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn clear_projection(tx: &mut Tx<'_>, id: Uuid) -> Result<()> {
    unmark(tx, id).await?;
    writer::clear(tx, id).await?;
    credits::clear(tx, id).await?;
    collections::apply(tx, id, &Value::Null, "und").await?;
    sqlx::query(
        "UPDATE entity_specs SET status=NULL WHERE kind='series' AND id=$1 AND status IS NOT NULL",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE entity_specs SET release_type=NULL WHERE kind='album' AND id=$1 AND release_type IS NOT NULL",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    super::apply_edits(tx, &[id]).await?;
    Ok(())
}

pub const CHOICE: &str = "recording_choice";
