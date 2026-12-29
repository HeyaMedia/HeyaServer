//! The files that can play one song, and the one an account picked. A song has
//! its own files and the files of every track with the same metadata match, in
//! any library that the account can see.
//!
//! The pick is the `config` key `track_file_<id>`. The ID is the matched
//! recording, so one pick covers every copy, or else the track.
use sqlx::PgPool;
use uuid::Uuid;
/// Whether two tracks, given as SQL expressions, are matched to one recording.
#[macro_export]
macro_rules! same_recording {
    ($track:literal, $other:literal) => {
        concat!(
            "EXISTS (SELECT FROM entity_metadata one JOIN entity_metadata two
                ON two.provider_entity_key=one.provider_entity_key AND two.match_state='ready'
              WHERE one.entity_id=",
            $track,
            " AND one.match_state='ready' AND two.entity_id=",
            $other,
            ")"
        )
    };
}
pub use crate::same_recording;

/// The config key of the pick for track `$2`.
#[macro_export]
macro_rules! pick_key {
    () => {
        "'track_file_'||replace(coalesce((SELECT provider_entity_key FROM entity_metadata
             WHERE entity_id=$2 AND match_state='ready'),$2)::text,'-','')"
    };
}

/// The playable files of track `$2` for account `$1`, its own and its copies'.
#[macro_export]
macro_rules! song_files {
    ($select:literal, $tail:expr) => {
        concat!(
            "WITH own AS (
                SELECT t.id,m.provider_entity_key AS recording FROM entities t
                JOIN libraries l ON l.id=t.library_id AND l.removed_at IS NULL
                JOIN library_access g ON g.library_id=t.library_id AND g.account_id=$1
                LEFT JOIN entity_metadata m ON m.entity_id=t.id AND m.match_state='ready'
                WHERE t.id=$2 AND t.kind='track' AND t.available
             ), copies AS (
                SELECT id FROM own
                UNION SELECT peer.entity_id FROM own JOIN entity_metadata peer
                  ON peer.provider_entity_key=own.recording AND peer.match_state='ready'
             ) ",
            $select,
            " FROM copies c
             JOIN entities t ON t.id=c.id AND t.kind='track' AND t.available
             JOIN libraries l ON l.id=t.library_id AND l.removed_at IS NULL
             JOIN library_access g ON g.library_id=t.library_id AND g.account_id=$1
             JOIN entity_files x ON x.entity_id=t.id
             JOIN library_files f ON f.id=x.file_id AND f.class='primary' AND f.status='ok'
             JOIN library_paths root ON root.id=f.library_path_id AND root.library_id=t.library_id ",
            $tail
        )
    };
}

#[derive(sqlx::FromRow)]
pub struct Picked {
    pub file_id: Uuid,
    /// The track that holds the file: the song itself or one of its copies.
    pub track_id: Uuid,
    pub pending: bool,
}

/// The file that the account picked for this song, while it can still be played.
pub async fn picked_file(
    pool: &PgPool,
    account: Uuid,
    track: Uuid,
) -> sqlx::Result<Option<Picked>> {
    sqlx::query_as(song_files!(
        "SELECT f.id AS file_id,t.id AS track_id,f.probed_at IS NULL AS pending",
        concat!(
            "WHERE f.id=(SELECT value::uuid FROM config WHERE account_id=$1 AND key=",
            pick_key!(),
            ") ORDER BY t.id<>$2,t.id LIMIT 1"
        )
    ))
    .bind(account)
    .bind(track)
    .fetch_optional(pool)
    .await
}

/// The songs among these for which the account stored a pick. Few have one,
/// and `picked_file` then says whether it can still be played.
pub async fn with_pick(pool: &PgPool, account: Uuid, tracks: &[Uuid]) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT w.id FROM unnest($2::uuid[]) w(id) WHERE EXISTS (
             SELECT FROM config WHERE account_id=$1 AND key='track_file_'||replace(coalesce(
                 (SELECT provider_entity_key FROM entity_metadata
                  WHERE entity_id=w.id AND match_state='ready'),w.id)::text,'-',''))",
    )
    .bind(account)
    .bind(tracks)
    .fetch_all(pool)
    .await
}

/// A copy that differs more than this from the song's own files can be another
/// version under the same match. It plays only when picked.
pub const SAME_LENGTH_MS: i64 = 3000;

/// The files of a song's copies that can stand in for its own, largest bitrate first.
pub async fn copy_files(pool: &PgPool, account: Uuid, track: Uuid) -> sqlx::Result<Vec<Picked>> {
    sqlx::query_as(song_files!(
        "SELECT f.id AS file_id,t.id AS track_id,f.probed_at IS NULL AS pending",
        "WHERE t.id<>$2 AND EXISTS (SELECT FROM entity_files mine JOIN library_files o ON o.id=mine.file_id
             WHERE mine.entity_id=$2 AND o.class='primary' AND o.id<>f.id
               AND abs(o.duration_ms-f.duration_ms)<=$3)
           AND NOT EXISTS (SELECT FROM entity_files mine WHERE mine.entity_id=$2 AND mine.file_id=f.id)
         ORDER BY f.size_bytes::float8/nullif(f.duration_ms,0) DESC NULLS LAST,f.id LIMIT 6"
    ))
    .bind(account)
    .bind(track)
    .bind(SAME_LENGTH_MS)
    .fetch_all(pool)
    .await
}
