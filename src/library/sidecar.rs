pub use heya_media::sidecar::{Hints, Ids, parse, read};

/// Whether a file with this content is as Heya wrote it, and if so, the hash
/// of the file of another program that Heya added to.
pub async fn written(
    db: impl sqlx::PgExecutor<'_>,
    path_id: uuid::Uuid,
    path: &str,
    hash: &[u8; 32],
) -> sqlx::Result<Option<Option<Vec<u8>>>> {
    sqlx::query_scalar(
        "SELECT original_sha256 FROM file_operations
         WHERE operation='save' AND library_path_id=$1 AND path=$2 AND $3 IN (sha256,before_sha256)",
    )
    .bind(path_id)
    .bind(path)
    .bind(&hash[..])
    .fetch_optional(db)
    .await
}
