use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// Look at the title of this item at once. For edits, which should not wait
/// until the next day.
pub async fn look_again(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM steps WHERE family='sidecar' AND entity_id IN (
             SELECT coalesce(p.parent_id,e.parent_id,e.id) FROM entities e
             LEFT JOIN entities p ON p.id=e.parent_id WHERE e.id=$1)",
    )
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Look at the titles of this video at once, as its pictures are ready now.
pub async fn look_again_at_file(pool: &PgPool, file: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM steps WHERE family='sidecar' AND entity_id IN (
             SELECT coalesce(p.parent_id,e.parent_id,e.id) FROM entity_files x
             JOIN entities e ON e.id=x.entity_id
             LEFT JOIN entities p ON p.id=e.parent_id WHERE x.file_id=$1)",
    )
    .bind(file)
    .execute(pool)
    .await?;
    Ok(())
}
