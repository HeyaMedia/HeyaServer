pub mod inventory;
pub mod probe;
pub mod volume;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    ValueEnum,
    sqlx::Type,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
#[sqlx(type_name = "text", rename_all = "lowercase")]
pub enum Kind {
    Movies,
    #[serde(rename = "music_videos")]
    #[sqlx(rename = "music_videos")]
    #[value(name = "music_videos", alias = "music-videos")]
    MusicVideos,
    Tv,
    Anime,
    Music,
    Books,
    Audiobooks,
}

impl From<Kind> for heya_media::files::Kind {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::Movies => Self::Movies,
            Kind::MusicVideos => Self::MusicVideos,
            Kind::Tv => Self::Tv,
            Kind::Anime => Self::Anime,
            Kind::Music => Self::Music,
            Kind::Books => Self::Books,
            Kind::Audiobooks => Self::Audiobooks,
        }
    }
}

pub fn scan_lock(id: uuid::Uuid) -> sqlx::postgres::PgAdvisoryLock {
    sqlx::postgres::PgAdvisoryLock::new(format!("heya:library:{id}"))
}
/// Hold the scan lock until the transaction ends. `false` while a scan or
/// inventory holds it.
pub async fn lock_inventory(conn: &mut sqlx::PgConnection, id: uuid::Uuid) -> sqlx::Result<bool> {
    let lock = scan_lock(id);
    let sqlx::postgres::PgAdvisoryLockKey::BigInt(key) = lock.key() else {
        unreachable!()
    };
    sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(*key)
        .fetch_one(conn)
        .await
}
/// Lock a library that is not removed, for a write of it, and say its kind.
pub async fn lock_live(conn: &mut sqlx::PgConnection, id: Uuid) -> sqlx::Result<Kind> {
    // Writers of the library exclude each other and those who read it FOR
    // SHARE, but not rows that refer to it. Only removal needs more.
    sqlx::query_scalar(
        "SELECT kind FROM libraries WHERE id=$1 AND removed_at IS NULL FOR NO KEY UPDATE",
    )
    .bind(id)
    .fetch_one(conn)
    .await
}
