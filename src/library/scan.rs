//! Read and confirm the folders left by a scan.
pub mod folders;
use super::{
    catalog,
    volume::{self, Volume},
};
pub use folders::{Confirmation, Refused, Unread, confirm, held, unread};
pub(super) use folders::{gone as absent, mark as mark_missing, root_identity, same_root};

use super::{inventory, volume::Root};
use anyhow::Result;
use sqlx::PgConnection;
use uuid::Uuid;

pub async fn retire(conn: &mut PgConnection, ids: &[Uuid]) -> Result<()> {
    for ids in ids.chunks(512) {
        sqlx::query(
            "UPDATE library_files SET status='missing',inspection_pending=false,
                     missing_since=CASE WHEN status='missing' THEN missing_since ELSE now() END,
                     verification_needed=false WHERE id=ANY($1)",
        )
        .bind(ids)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}
