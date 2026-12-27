use super::{Episode, Evidence, Marker};
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use sqlx::{PgExecutor, PgPool};
use uuid::Uuid;

// Source and reference eligibility must agree between detection and playback.
macro_rules! eligible_episodes {
    () => {
        eligible_episodes!("")
    };
    // `OFFSET 0` keeps PostgreSQL from trying the conditions in every order
    // among the joins. For one file that took 0.3 s, and the answer 0.2 ms.
    ($fence:literal) => {
        concat!(
        " FROM entities episode
          JOIN tv_episodes numbered ON numbered.id = episode.id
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

/// When an episode of the season was last added or played, as `at`.
macro_rules! last_used {
    ($season:literal) => {
        concat!(
            "SELECT max(greatest(item.added_at, progress.last_played_at)) AS at
             FROM entities item LEFT JOIN entity_progress progress ON progress.entity_id = item.id
             WHERE item.parent_id = ",
            $season
        )
    };
}
pub(super) use last_used;

const EVIDENCE_VERSION: &[u8] = b"heya-chromaprint-v1";

pub(super) async fn episodes(
    db: impl PgExecutor<'_>,
    season: Uuid,
    lock: bool,
) -> sqlx::Result<Vec<Episode>> {
    let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new(concat!(
        "SELECT file.id, file.content_stamp, file.path, file.library_path_id,
                file.duration_ms, numbered.episode_number AS number",
        eligible_episodes!(),
        "episode.parent_id = ",
    ));
    query.push_bind(season);
    query.push(" ORDER BY numbered.episode_number, file.id");
    if lock {
        query.push(" FOR SHARE OF episode, numbered, link, file");
    }
    query.build_query_as().fetch_all(db).await
}

/// Seasons that have two episodes or more, and one that detection has not read
/// in its present state. Each row holds the library, the season and a digest of
/// its files. A season with a job for the same files is not named again.
pub(super) async fn pending(
    db: &mut sqlx::PgConnection,
    libraries: &[Uuid],
    limit: i64,
) -> sqlx::Result<Vec<(Uuid, Uuid, String)>> {
    sqlx::query_as(concat!(
        "WITH changed AS (
             SELECT DISTINCT item.parent_id AS id
             FROM library_files file
             JOIN entity_files link ON link.file_id = file.id
             JOIN entities item ON item.id = link.entity_id AND item.kind = 'episode'
             WHERE file.library_id = ANY($1) AND file.class = 'primary' AND file.status = 'ok'
               AND file.markers_detected_stamp IS DISTINCT FROM file.content_stamp
         ), used AS MATERIALIZED (
             SELECT c.id, (",
        last_used!("c.id"),
        ") AS at FROM changed c ORDER BY at DESC NULLS LAST, c.id
         )
         -- In this order, one season after the other, until there are enough:
         -- thousands can wait, and reading the files of all takes seconds.
         SELECT s.library_id, s.season_id, s.files FROM used u CROSS JOIN LATERAL (
             SELECT library.id AS library_id, season.id AS season_id,
                    md5(string_agg(file.id::text || file.content_stamp, ',' ORDER BY file.id)) AS files\n",
        eligible_episodes!(),
        "episode.parent_id = u.id
             GROUP BY library.id, season.id
             HAVING count(DISTINCT numbered.episode_number) >= 2
                AND bool_or(file.markers_detected_stamp IS DISTINCT FROM file.content_stamp)
             OFFSET 0
         ) s
         WHERE NOT EXISTS (
             SELECT FROM river_job j WHERE j.kind = 'detect_markers'
               AND j.args @> jsonb_build_object('season', s.season_id, 'files', s.files)
         ) AND NOT EXISTS (
             -- A run over the whole library reads this season too.
             SELECT FROM river_job j WHERE j.kind = 'detect_markers'
               AND j.args->>'id' = s.library_id::text AND NOT j.args ? 'season'
               AND j.state IN ('available','scheduled','running','retryable','pending')
         )
         ORDER BY u.at DESC NULLS LAST, u.id LIMIT $2",
    ))
    .bind(libraries)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// Movie credits that were read from the picture of these file contents.
pub(super) async fn guessed(pool: &PgPool, file: Uuid) -> sqlx::Result<Vec<Marker>> {
    sqlx::query_as(
        "SELECT s.kind, s.start_ms, s.end_ms, 'blackframe' AS origin
         FROM file_segments s JOIN library_files f ON f.id=s.file_id
         WHERE s.file_id=$1 AND s.source='local'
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
        "SELECT EXISTS (SELECT FROM file_segments
             WHERE file_id = $1 AND source = 'local' AND kind IN ('intro', 'credits'))",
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
         FROM file_segments segment JOIN current_file own ON own.id = segment.file_id
         WHERE segment.file_id = $1 AND segment.kind IN ('intro', 'credits')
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

fn evidence_digest(season: Uuid, file: &Episode, peer: &Episode) -> String {
    // Match the database's byte sequence. Hash the variable-length stamps
    // separately so their boundary is unambiguous.
    let mut digest = Sha256::new();
    digest.update(EVIDENCE_VERSION);
    digest.update(season.as_bytes());
    digest.update(file.id.as_bytes());
    digest.update(peer.id.as_bytes());
    digest.update(Sha256::digest(file.content_stamp.as_bytes()));
    digest.update(Sha256::digest(peer.content_stamp.as_bytes()));
    hex::encode(digest.finalize())
}

pub(super) async fn replace(
    tx: &mut sqlx::PgConnection,
    season: Uuid,
    rows: &[Episode],
    evidence: &Evidence<'_>,
) -> Result<()> {
    // Serialize publishers for this season and exclude library retirement while
    // validating and replacing the observed files.
    let active: Option<Uuid> = sqlx::query_scalar(
        "SELECT season.id FROM entities season JOIN libraries library ON library.id = season.library_id
         WHERE season.id = $1 AND season.kind = 'season' AND season.available
           AND library.removed_at IS NULL FOR SHARE OF library FOR NO KEY UPDATE OF season",
    )
    .bind(season)
    .fetch_optional(&mut *tx)
    .await?;
    ensure!(active.is_some(), "marker_season_unavailable");
    ensure!(
        episodes(&mut *tx, season, true).await?.as_slice() == rows,
        "marker_season_changed"
    );

    let ids: Vec<_> = rows.iter().map(|file| file.id).collect();
    sqlx::query(
        "DELETE FROM file_segments
         WHERE file_id = ANY($1) AND kind IN ('intro', 'credits') AND source = 'local'",
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await?;

    let mut files = Vec::with_capacity(evidence.len());
    let mut kinds = Vec::with_capacity(evidence.len());
    let mut starts = Vec::with_capacity(evidence.len());
    let mut ends = Vec::with_capacity(evidence.len());
    let mut signatures = Vec::with_capacity(evidence.len());
    for (file, peer, marker) in evidence.values() {
        files.push(file.id);
        kinds.push(marker.kind.clone());
        starts.push(marker.start_ms);
        ends.push(marker.end_ms);
        signatures.push(evidence_digest(season, file, peer));
    }
    sqlx::query(
        "INSERT INTO file_segments (file_id, kind, start_ms, end_ms, detection_signature)
         SELECT * FROM unnest($1::uuid[], $2::text[], $3::bigint[], $4::bigint[], $5::text[])",
    )
    .bind(&files)
    .bind(&kinds)
    .bind(&starts)
    .bind(&ends)
    .bind(&signatures)
    .execute(&mut *tx)
    .await?;
    // The rows are locked and unchanged, so these are the stamps that were read.
    sqlx::query(
        "UPDATE library_files SET markers_detected_stamp = content_stamp WHERE id = ANY($1)",
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    Ok(())
}
