use super::Marker;
use sqlx::PgPool;
use uuid::Uuid;
// Source and reference eligibility must agree between detection and playback.
#[macro_export]
macro_rules! eligible_episodes {
    () => {
        eligible_episodes!("")
    };
    // `OFFSET 0` keeps PostgreSQL from trying the conditions in every order
    // among the joins. For one file that took 0.3 s, and the answer 0.2 ms.
    ($fence:literal) => {
        concat!(
        " FROM entities episode
          JOIN entity_specs numbered ON numbered.kind='episode' AND numbered.id = episode.id
          JOIN entities season ON season.id = episode.parent_id AND season.library_id = episode.library_id
          JOIN libraries library ON library.id = season.library_id
          JOIN entity_files link ON link.entity_id = episode.id AND link.library_id = library.id
          JOIN library_files file ON file.id = link.file_id AND file.library_id = library.id
          WHERE episode.kind = 'episode' AND episode.available
            AND season.kind = 'season' AND season.available AND library.removed_at IS NULL
            AND file.class = 'primary' AND file.status = 'ok'
            AND file.duration_ms BETWEEN 90000 AND 172800000
            AND EXISTS (SELECT FROM file_streams stream
                WHERE stream.file_id = file.id AND stream.source = 'embedded' AND stream.kind = 'audio'", $fence, ")
            AND EXISTS (SELECT FROM file_streams stream
                WHERE stream.file_id = file.id AND stream.source = 'embedded' AND stream.kind = 'video'", $fence, ")
            AND NOT EXISTS (SELECT FROM entity_files other_link
                JOIN entities other ON other.id = other_link.entity_id
                WHERE other_link.file_id = file.id AND other.id <> episode.id
                  AND other.kind = 'episode' AND other.available", $fence, ")
            AND "
        )
    };
}

pub const EVIDENCE_VERSION: &[u8] = b"heya-chromaprint-v1";

/// Movie credits that were read from the picture of these file contents.
pub(super) async fn guessed(pool: &PgPool, file: Uuid) -> sqlx::Result<Vec<Marker>> {
    sqlx::query_as(
        "SELECT s.kind, s.start_ms, s.end_ms, 'blackframe' AS origin
         FROM segments s JOIN library_files f ON f.id=s.file_id
         WHERE s.owner='file' AND s.file_id=$1 AND s.source='local'
           AND s.detection_signature='blackframe:'||f.content_stamp
           AND s.end_ms<=f.duration_ms",
    )
    .bind(file)
    .fetch_all(pool)
    .await
}

pub(super) async fn read(pool: &PgPool, file: Uuid) -> sqlx::Result<Vec<Marker>> {
    // Many files have none, and the question below is long to plan.
    let any: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM segments
             WHERE owner='file' AND file_id = $1 AND source = 'local' AND kind IN ('intro', 'credits'))",
    )
    .bind(file)
    .fetch_one(pool)
    .await?;
    if !any {
        return Ok(Vec::new());
    }
    // One query validates all candidate peers in the season in the same snapshot.
    sqlx::query_as(concat!(
        "WITH current_file AS (
           SELECT file.id, file.content_stamp, season.id AS season_id, library.id AS library_id,
                  numbered.episode_number, file.duration_ms",
        eligible_episodes!(" OFFSET 0"),
        "file.id = $1
         ), peers AS (
           SELECT file.id, file.content_stamp, season.id AS season_id, library.id AS library_id,
                  numbered.episode_number",
        eligible_episodes!(" OFFSET 0"),
        "episode.parent_id IN (SELECT season_id FROM current_file) AND file.id <> $1
         )
         SELECT segment.kind, segment.start_ms, segment.end_ms, 'chromaprint' AS origin
         FROM segments segment JOIN current_file own ON own.id = segment.file_id
         WHERE segment.owner='file' AND segment.file_id = $1 AND segment.kind IN ('intro', 'credits')
           AND segment.source = 'local'
           AND segment.end_ms <= own.duration_ms
           AND EXISTS (
               SELECT FROM peers peer
               WHERE peer.library_id = own.library_id AND peer.season_id = own.season_id
                 AND peer.episode_number <> own.episode_number
                 AND peer.content_stamp <> own.content_stamp
                 AND segment.detection_signature = encode(sha256(
                     $2::bytea || uuid_send(own.season_id) || uuid_send(own.id) || uuid_send(peer.id)
                     || sha256(convert_to(own.content_stamp, 'UTF8'))
                     || sha256(convert_to(peer.content_stamp, 'UTF8'))
                 ), 'hex')
           )
         ORDER BY segment.ordinal, segment.start_ms, segment.kind",
    ))
    .bind(file)
    .bind(EVIDENCE_VERSION)
    .fetch_all(pool)
    .await
}
