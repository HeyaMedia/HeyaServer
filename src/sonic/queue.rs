use super::{analyze, inference, models::VERSION};
use crate::library::inventory::Source;
use anyhow::{Context, Result, ensure};
use riverqueue::{
    Client, InsertOpts, Job, JobArgs, WorkContext, WorkOutcome, Worker, WorkerTimeout,
};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "sonic_analysis")]
pub struct Analyze {
    id: Uuid,
}
pub struct Analyzer(pub PgPool);

/// Keep at most one window of unprocessed files in River. Record the job ID
/// and its file stamp in the same transaction so a restart loses no work.
pub async fn request(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    scheduled: Option<bool>,
    retry: bool,
) -> Result<i64> {
    let updated=sqlx::query("UPDATE library SET sonic=coalesce($2,sonic),sonic_pending=true WHERE id=$1 AND kind='music'")
        .bind(id).bind(scheduled).execute(&mut **tx).await?;
    ensure!(updated.rows_affected() == 1, "expected music library");
    if retry {
        sqlx::query("UPDATE sonic_profile p SET details=details-'mix'
          WHERE version=$2 AND details->'mix'='null'::jsonb
          AND EXISTS (SELECT FROM sonic_source s WHERE s.library_id=$1 AND s.stamp=p.stamp)
          AND NOT EXISTS (SELECT FROM river_job j WHERE j.id=p.job_id AND j.state IN ('available','scheduled','running','retryable','pending'))")
            .bind(id).bind(VERSION).execute(&mut **tx).await?;
        sqlx::query("DELETE FROM sonic_profile p WHERE version=$2 AND details IS NULL
          AND EXISTS (SELECT FROM sonic_source s WHERE s.library_id=$1 AND s.stamp=p.stamp)
          AND NOT EXISTS (SELECT FROM river_job j WHERE j.id=p.job_id AND j.state IN ('available','scheduled','running','retryable','pending'))")
            .bind(id).bind(VERSION).execute(&mut **tx).await?;
    }
    fill(pool, tx, id).await
}

async fn fill(pool: &PgPool, tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<i64> {
    const WINDOW: i64 = 64;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('heya.sonic.dispatch'))")
        .execute(&mut **tx)
        .await?;
    let busy: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM river_job WHERE queue='sonic'
        AND state IN ('available','scheduled','running','retryable','pending')",
    )
    .fetch_one(&mut **tx)
    .await?;
    let room = WINDOW - busy;
    if room <= 0 {
        return Ok(0);
    }
    let stamps:Vec<String>=sqlx::query_scalar("SELECT DISTINCT s.stamp FROM sonic_source s
        LEFT JOIN sonic_profile p ON p.stamp=s.stamp AND p.version=$2
        WHERE library_id=$1 AND (p.stamp IS NULL OR (p.finished_at IS NOT NULL AND NOT (p.details ? 'mix')))
        ORDER BY s.stamp LIMIT $3").bind(id).bind(VERSION).bind(room+1).fetch_all(&mut **tx).await?;
    let client = Client::builder(pool.clone()).build()?;
    for stamp in stamps.iter().take(room as usize) {
        let job = client
            .insert(Analyze { id })
            .opts(
                InsertOpts::default()
                    .with_queue("sonic")
                    .with_max_attempts(3),
            )
            .tx(&mut *tx)
            .await?;
        // A pre-existing embedding only needs the original-channel measurement.
        // Reserve it once. A failed or cancelled measurement needs explicit retry.
        sqlx::query(
            "INSERT INTO sonic_profile(stamp,version,job_id) VALUES($1,$2,$3)
            ON CONFLICT(stamp,version) DO UPDATE SET job_id=excluded.job_id,
              details=jsonb_set(sonic_profile.details,'{mix}','null'::jsonb)
            WHERE sonic_profile.finished_at IS NOT NULL AND NOT (sonic_profile.details ? 'mix')",
        )
        .bind(stamp)
        .bind(VERSION)
        .bind(job.id())
        .execute(&mut **tx)
        .await?;
    }
    if stamps.len() as i64 <= room {
        sqlx::query("UPDATE library SET sonic_pending=false WHERE id=$1")
            .bind(id)
            .execute(&mut **tx)
            .await?;
    }
    Ok((stamps.len() as i64).min(room))
}

pub async fn scheduled(pool: &PgPool) -> Result<i64> {
    let r = sqlx::query("UPDATE library SET sonic_pending=true WHERE kind='music' AND sonic")
        .execute(pool)
        .await?;
    Ok(r.rows_affected() as i64)
}

async fn refill(pool: &PgPool) -> Result<()> {
    let mut tx = pool.begin().await?;
    let id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM library WHERE sonic_pending ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED",
    )
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(id) = id {
        fill(pool, &mut tx, id).await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn maintain(pool: &PgPool) -> Result<()> {
    let mut timer = tokio::time::interval(Duration::from_secs(10));
    loop {
        timer.tick().await;
        inference::unload();
        if let Err(e) = refill(pool).await {
            tracing::warn!(error=%e,"could not replenish sonic queue");
        }
    }
}

#[derive(sqlx::FromRow)]
struct Pending {
    #[sqlx(flatten)]
    source: Source,
    existing: bool,
    recovered_duration: Option<String>,
}

async fn process(pool: &PgPool, job: &Job<Analyze>) -> Result<()> {
    let started = Instant::now();
    let pending: Option<Pending> = sqlx::query_as(
        "SELECT l.root_path,l.link_root,f.path,p.stamp,p.finished_at IS NOT NULL AS existing,
        CASE WHEN p.details->>'recovered_audio'='true' THEN f.probe#>>'{format,duration}' END AS recovered_duration
        FROM sonic_profile p JOIN sonic_source s ON s.stamp=p.stamp
        JOIN library l ON l.id=s.library_id JOIN library_file f ON f.id=s.file_id
        WHERE p.job_id=$1 AND p.version=$2 AND (p.details IS NULL OR p.details->'mix'='null'::jsonb)
          AND s.library_id=$3 LIMIT 1",
    )
    .bind(job.id())
    .bind(VERSION)
    .bind(job.args.id)
    .fetch_optional(pool)
    .await?;
    let Some(Pending {
        source,
        existing,
        recovered_duration,
    }) = pending
    else {
        sqlx::query("DELETE FROM sonic_profile WHERE job_id=$1 AND details IS NULL")
            .bind(job.id())
            .execute(pool)
            .await?;
        return Ok(());
    };
    let path = source.checked().await.context("source_unavailable")?;
    if existing {
        let duration = recovered_duration.and_then(|v| v.parse().ok());
        let mix = super::mix::measure(&path, duration).await;
        ensure!(
            source.checked().await.context("source_unavailable")? == path,
            "source_unavailable"
        );
        sqlx::query(
            "UPDATE sonic_profile SET details=jsonb_set(details,'{mix}',$2),error_code=NULL
            WHERE job_id=$1 AND version=$3",
        )
        .bind(job.id())
        .bind(serde_json::json!(mix))
        .bind(VERSION)
        .execute(pool)
        .await?;
        return Ok(());
    }
    let profile = analyze(&path).await?;
    ensure!(
        source.checked().await.context("source_unavailable")? == path,
        "source_unavailable"
    );
    sqlx::query(
        "UPDATE sonic_profile SET details=$2,embedding=$3,fingerprint=$4,
        finished_at=now(),elapsed_ms=$5,error_code=NULL WHERE job_id=$1 AND version=$6",
    )
    .bind(job.id())
    .bind(profile.details)
    .bind(profile.vector)
    .bind(profile.fingerprint)
    .bind(started.elapsed().as_millis() as i64)
    .bind(VERSION)
    .execute(pool)
    .await?;
    Ok(())
}

impl Worker<Analyze> for Analyzer {
    type Error = anyhow::Error;
    fn timeout(&self, _: &Job<Analyze>) -> WorkerTimeout {
        WorkerTimeout::After(Duration::from_secs(300))
    }
    async fn work(&self, ctx: WorkContext, job: Job<Analyze>) -> Result<WorkOutcome> {
        let result = tokio::select! {
            _=ctx.cancellation_token().cancelled()=>return Ok(WorkOutcome::Cancel),
            result=process(&self.0,&job)=>result,
        };
        if let Err(err) = result {
            let code = match err.to_string().as_str() {
                "source_unavailable" => "source_unavailable",
                "audio decode failed" | "need at least half a second of audio" => "decode_failed",
                "no audible signal" => "silent_audio",
                "model_setup_failed" => "model_setup_failed",
                _ => "analysis_failed",
            };
            sqlx::query("UPDATE sonic_profile SET error_code=$2 WHERE job_id=$1")
                .bind(job.id())
                .bind(code)
                .execute(&self.0)
                .await?;
            if code == "silent_audio" {
                return Ok(WorkOutcome::Discard);
            }
            anyhow::bail!("{code}")
        }
        Ok(WorkOutcome::Complete)
    }
}
