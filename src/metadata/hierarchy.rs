//! Shared episode names and the scanner's request to match new children.
pub mod parts;
pub mod resolve;
pub use resolve::near;
use sqlx::PgConnection;
use uuid::Uuid;
/// Reuse the parent refresh lane for new children. This runs inside the scan transaction.
pub async fn queue(conn: &mut PgConnection, scopes: Vec<Uuid>) -> sqlx::Result<()> {
    // A refresh that is due may be running and have read its children already.
    // Writing the row makes it start over, or the new child stays unbound.
    sqlx::query(
        "UPDATE entity_metadata m SET next_retry_at=now(),attempts=0,last_error=NULL
        FROM entities e JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
        JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id IS NULL
          AND c.key='metadata_lookups' AND c.value='true'
        WHERE e.id=m.entity_id AND e.id=ANY($1) AND e.available
          AND e.kind IN ('series','season','artist','album') AND m.match_state='ready'
          AND (m.next_retry_at IS NULL OR m.next_retry_at<=now())",
    )
    .bind(scopes)
    .execute(conn)
    .await?;
    Ok(())
}
