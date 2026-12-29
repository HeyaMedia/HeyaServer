//! Resume an unfinished transfer of diagnostics and outstanding requests.
//! Measurements alone do not prove which steps finished or which model ran.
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
pub async fn ready(pool: &PgPool) -> sqlx::Result<bool> {
    Ok(filled_to(pool).await? == Uuid::max())
}

/// Files up to here are in the list. The largest ID when it is complete.
pub async fn filled_to(pool: &PgPool) -> sqlx::Result<Uuid> {
    // The tests of one process have a database each.
    if !cfg!(test) && READY.load(Ordering::Relaxed) {
        return Ok(Uuid::max());
    }
    let (file, done): (Uuid, bool) =
        sqlx::query_as("SELECT filled_to,done_at IS NOT NULL FROM passes WHERE pass_type='fill'")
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
pub async fn learn(pool: &PgPool, files: &[Uuid]) -> Result<()> {
    if !ready(pool).await? {
        portion(&mut *pool.acquire().await?, files).await?;
    }
    Ok(())
}

/// Go on where the last run stopped, until the list is complete.
pub async fn run(pool: &PgPool) -> Result<()> {
    if ready(pool).await? {
        return Ok(());
    }
    let lock = PgAdvisoryLock::new("heya:file-steps-fill");
    let _one = lock.acquire(pool.acquire().await?).await?;
    let mut rows = 0;
    while !ready(pool).await? {
        let mut tx = pool.begin().await?;
        let files: Vec<Uuid> = sqlx::query_scalar(
            "SELECT f.id FROM passes p JOIN LATERAL (
                 SELECT id FROM library_files WHERE id>p.filled_to ORDER BY id LIMIT $1) f ON true
             WHERE p.pass_type='fill' ORDER BY f.id",
        )
        .bind(PORTION)
        .fetch_all(&mut *tx)
        .await?;
        rows += portion(&mut tx, &files).await?;
        sqlx::query(
            "UPDATE passes SET filled_to=coalesce($1,filled_to),
                 done_at=CASE WHEN $1 IS NULL THEN now() END WHERE pass_type='fill'",
        )
        .bind(files.last())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        tokio::time::sleep(REST).await;
    }
    tracing::info!(target: "heya::sonic::steps::fill", rows, "the list of what was done to each song is complete");
    Ok(())
}

/// What is in the list already is newer and stays.
async fn portion(conn: &mut PgConnection, files: &[Uuid]) -> sqlx::Result<u64> {
    let done = sqlx::query(
        "WITH known AS MATERIALIZED (
             SELECT f.id,f.content_stamp,coalesce(m.length_ms,f.duration_ms)<$2 AS short,
                 coalesce(u.result='unreadable',false) AS unreadable,
                 coalesce(u.parts,'{}') AS parts,u.done_at AS noted_at,
                 CASE WHEN a.acoustid_stamp=f.content_stamp THEN a.acoustid_outcome END AS outcome,
                 a.acoustid_checked_at
             FROM library_files f JOIN libraries l ON l.id=f.library_id AND l.kind='music'
             LEFT JOIN sonic_analysis a ON a.file_id=f.id
             LEFT JOIN file_mix m ON m.file_id=f.id AND m.length_ms IS NOT NULL
             LEFT JOIN steps u ON u.family='diagnosis' AND u.file_id=f.id AND u.stamp=f.content_stamp
             WHERE f.id=ANY($1) AND f.class='primary'
         )
         INSERT INTO file_steps(file_id,step,version,stamp,state,done_at)
         SELECT k.id,s.step,s.version,k.content_stamp,'unfit',k.noted_at
         FROM known k CROSS JOIN LATERAL (VALUES
             ('loudness','1','loudness'),
             ('levels','1','analysis'),
             ('fingerprint','1','fingerprint'),
             ('styles',$3,'analysis'),
             ('clap',$4,'analysis'),
             ('edges','1','loudness'),
             ('beats',$5,'loudness')
         ) s(step,version,part)
         WHERE k.unreadable OR s.part=ANY(k.parts) OR (s.step='beats' AND k.short)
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
