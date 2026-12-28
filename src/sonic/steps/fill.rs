//! The list is filled once from what the tables said before it: version columns,
//! empty columns and the notes on songs that cannot be measured. Nothing else
//! reads those for this. It goes in the release that drops the columns.
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::Result;
use sqlx::{PgConnection, PgPool, postgres::PgAdvisoryLock};
use uuid::Uuid;

/// Files in one portion, which is one short transaction.
const PORTION: i64 = 2000;
const REST: Duration = Duration::from_millis(100);

static READY: AtomicBool = AtomicBool::new(false);

/// Whether the list is complete, so that a song without a row lacks the step.
pub(crate) async fn ready(pool: &PgPool) -> sqlx::Result<bool> {
    Ok(filled_to(pool).await? == Uuid::max())
}

/// Files up to here are in the list. The largest ID when it is complete.
pub(crate) async fn filled_to(pool: &PgPool) -> sqlx::Result<Uuid> {
    // The tests of one process have a database each.
    if !cfg!(test) && READY.load(Ordering::Relaxed) {
        return Ok(Uuid::max());
    }
    let (file, done): (Uuid, bool) =
        sqlx::query_as("SELECT filled_to,done_at IS NOT NULL FROM file_steps_fill")
            .fetch_one(pool)
            .await?;
    if done {
        READY.store(true, Ordering::Relaxed);
        return Ok(Uuid::max());
    }
    Ok(file)
}

/// Fill these files now if the list is not complete, for a song that somebody
/// plays.
pub(crate) async fn learn(pool: &PgPool, files: &[Uuid]) -> Result<()> {
    if !ready(pool).await? {
        portion(&mut *pool.acquire().await?, files).await?;
    }
    Ok(())
}

/// Go on where the last run stopped, until the list is complete.
pub(crate) async fn run(pool: &PgPool) -> Result<()> {
    if ready(pool).await? {
        return Ok(());
    }
    let lock = PgAdvisoryLock::new("heya:file-steps-fill");
    let _one = lock.acquire(pool.acquire().await?).await?;
    let mut rows = 0;
    while !ready(pool).await? {
        let mut tx = pool.begin().await?;
        let files: Vec<Uuid> = sqlx::query_scalar(
            "SELECT f.id FROM file_steps_fill p JOIN LATERAL (
                 SELECT id FROM library_files WHERE id>p.filled_to ORDER BY id LIMIT $1) f ON true
             ORDER BY f.id",
        )
        .bind(PORTION)
        .fetch_all(&mut *tx)
        .await?;
        rows += portion(&mut tx, &files).await?;
        sqlx::query(
            "UPDATE file_steps_fill SET filled_to=coalesce($1,filled_to),
                 done_at=CASE WHEN $1 IS NULL THEN now() END",
        )
        .bind(files.last())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        tokio::time::sleep(REST).await;
    }
    tracing::info!(rows, "the list of what was done to each song is complete");
    Ok(())
}

/// What is in the list already is newer and stays.
async fn portion(conn: &mut PgConnection, files: &[Uuid]) -> sqlx::Result<u64> {
    let done = sqlx::query(
        "WITH known AS MATERIALIZED (
             SELECT f.id,f.content_stamp,a.analyzed_at,a.model_version,a.clap_version,
                 a.loudness_blocks IS NOT NULL AND a.loudness_lufs IS NOT NULL
                     AND a.true_peak_dbtp IS NOT NULL AS loudness,
                 a.analyzed_ms IS NOT NULL AS levels,
                 coalesce(octet_length(a.fingerprint)>0,false) AS fingerprint,
                 a.embedding IS NOT NULL AS styles,
                 a.clap_embedding IS NOT NULL AND a.clap_version IS NOT NULL AS clap,
                 e.version::text AS edges,
                 b.version::text AS beats,b.measured_at,
                 b.start_beat_ms IS NOT NULL OR b.end_beat_ms IS NOT NULL AS steady,
                 coalesce(e.length_ms,f.duration_ms)<$2 AS short,
                 coalesce(u.result='unreadable',false) AS unreadable,
                 coalesce(u.parts,'{}') AS parts,u.noted_at,
                 CASE WHEN a.acoustid_stamp=f.content_stamp THEN a.acoustid_outcome END AS outcome,
                 a.acoustid_checked_at
             FROM library_files f JOIN libraries l ON l.id=f.library_id AND l.kind='music'
             LEFT JOIN sonic_analysis a ON a.file_id=f.id
             LEFT JOIN song_edges e ON e.file_id=f.id
             LEFT JOIN song_beats b ON b.file_id=f.id
             LEFT JOIN unmeasured_songs u ON u.file_id=f.id AND u.stamp=f.content_stamp
             WHERE f.id=ANY($1) AND f.class='primary'
         )
         INSERT INTO file_steps(file_id,step,version,stamp,state,done_at)
         SELECT k.id,s.step,s.version,k.content_stamp,s.state,
             CASE WHEN s.state='unfit' THEN coalesce(k.noted_at,s.at) ELSE s.at END
         FROM known k CROSS JOIN LATERAL (VALUES
             ('loudness','1',CASE WHEN k.loudness THEN 'done'
                 WHEN k.unreadable OR 'loudness'=ANY(k.parts) THEN 'unfit' END,k.analyzed_at),
             ('levels','1',CASE WHEN k.levels THEN 'done'
                 WHEN k.unreadable OR 'analysis'=ANY(k.parts) THEN 'unfit' END,k.analyzed_at),
             ('fingerprint','1',CASE WHEN k.fingerprint THEN 'done'
                 WHEN k.unreadable OR 'fingerprint'=ANY(k.parts) THEN 'unfit' END,k.analyzed_at),
             ('styles',CASE WHEN k.styles THEN k.model_version ELSE $3 END,
                 CASE WHEN k.styles THEN 'done'
                 WHEN k.unreadable OR 'analysis'=ANY(k.parts) THEN 'unfit' END,k.analyzed_at),
             ('clap',CASE WHEN k.clap THEN k.clap_version ELSE $4 END,
                 CASE WHEN k.clap THEN 'done'
                 WHEN k.unreadable OR 'analysis'=ANY(k.parts) THEN 'unfit' END,k.analyzed_at),
             ('edges',coalesce(k.edges,'1'),CASE WHEN k.edges IS NOT NULL THEN 'done'
                 WHEN k.unreadable OR 'loudness'=ANY(k.parts) THEN 'unfit' END,NULL),
             ('beats',coalesce(k.beats,$5),CASE WHEN k.steady THEN 'done'
                 WHEN k.short OR k.unreadable OR 'loudness'=ANY(k.parts) THEN 'unfit'
                 WHEN k.beats IS NOT NULL THEN 'nothing' END,k.measured_at)
         ) s(step,version,state,at) WHERE s.state IS NOT NULL
         UNION ALL
         SELECT k.id,'acoustid','1',k.content_stamp,
             CASE WHEN k.outcome='no_match' THEN 'nothing' ELSE 'done' END,k.acoustid_checked_at
         FROM known k WHERE k.outcome IS NOT NULL
         ON CONFLICT DO NOTHING",
    )
    .bind(files)
    .bind(super::super::beats::SHORTEST_MS)
    .bind(super::super::VERSION)
    .bind(super::super::CLAP_VERSION)
    .bind(super::super::beats::VERSION.to_string())
    .execute(&mut *conn)
    .await?;
    // Songs that AcoustID has not answered for keep their place in the line.
    let asked = sqlx::query(
        "INSERT INTO file_steps(file_id,step,version,stamp,state,done_at,tries,retry_at,reason,
             request_key)
         SELECT f.id,'acoustid','1',f.content_stamp,
             CASE WHEN a.acoustid_error='pending' THEN 'waiting' ELSE 'failed' END,
             a.acoustid_checked_at,a.acoustid_attempts,a.acoustid_retry_at,a.acoustid_error,
             a.acoustid_key
         FROM library_files f JOIN sonic_analysis a ON a.file_id=f.id
         WHERE f.id=ANY($1) AND a.acoustid_stamp=f.content_stamp
           AND a.acoustid_outcome IS NULL AND a.acoustid_retry_at IS NOT NULL
         ON CONFLICT DO NOTHING",
    )
    .bind(files)
    .execute(conn)
    .await?;
    Ok(done.rows_affected() + asked.rows_affected())
}

/// The server before this one reads which model made a vector from the row of
/// the vector. Written for it as long as the columns are there.
pub(crate) async fn old_columns(
    conn: &mut PgConnection,
    file: Uuid,
    styles: bool,
) -> sqlx::Result<()> {
    let there: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM pg_attribute WHERE attrelid='sonic_analysis'::regclass
             AND attname='model_version' AND NOT attisdropped)",
    )
    .fetch_one(&mut *conn)
    .await?;
    if there {
        sqlx::query(
            "UPDATE sonic_analysis SET clap_version=$2,
                 model_version=CASE WHEN $3 THEN $4 ELSE model_version END WHERE file_id=$1",
        )
        .bind(file)
        .bind(super::super::CLAP_VERSION)
        .bind(styles)
        .bind(super::super::VERSION)
        .execute(conn)
        .await?;
    }
    Ok(())
}
