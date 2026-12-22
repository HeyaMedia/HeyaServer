pub(crate) mod media;

use std::time::Duration;

use anyhow::Result;
use riverqueue::{
    Client, InsertOpts, Job, JobArgs, MaintenanceConfig, QueueConfig, WorkContext, WorkOutcome,
    Workers,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "probe")]
struct Probe {}

pub async fn ping(pool: PgPool) -> Result<i64> {
    let client = Client::builder(pool).build()?;
    let result = client
        .insert(Probe {})
        .opts(InsertOpts::default().with_max_attempts(1))
        .await?;
    Ok(result.id())
}

async fn probe(_: WorkContext, job: Job<Probe>) -> Result<WorkOutcome> {
    tracing::info!(job_id = job.id(), "queue probe completed");
    Ok(WorkOutcome::Complete)
}

pub async fn work(pool: PgPool, stop: CancellationToken) -> Result<()> {
    let mut workers = Workers::new();
    workers.add_fn(probe)?;
    media::register(&mut workers, &pool)?;
    workers.add(crate::sonic::queue::Analyzer(pool.clone()))?;
    workers.add(crate::library::markers::Detector(pool.clone()))?;
    workers.add(crate::library::Scanner(pool.clone()))?;
    workers.add(crate::library::Remover(pool.clone()))?;
    workers.add(crate::library::deferred::Prober(pool.clone()))?;
    workers.add(crate::library::deferred::Processor(pool.clone()))?;
    workers.add(crate::library::deferred::identify::Identifier(pool.clone()))?;
    workers.add(crate::scheduler::Maintenance(pool.clone()))?;
    let client = Client::builder(pool.clone())
        .workers(workers)
        .queue("default", QueueConfig::new(4))
        .queue("sonic", QueueConfig::new(1))
        .queue("markers", QueueConfig::new(1))
        .queue("library", QueueConfig::new(1))
        .queue("library_processing", QueueConfig::new(2))
        .queue("audio_preparation", QueueConfig::new(1))
        .queue("video_preparation", QueueConfig::new(1))
        .queue("artwork", QueueConfig::new(4))
        .queue("maintenance", QueueConfig::new(1))
        .job_timeout(Duration::from_secs(30))
        .maintenance(MaintenanceConfig::default().with_rescue_after(Duration::from_secs(120)))
        .soft_stop_timeout(Duration::from_secs(15))
        .build()?;
    let mut run = client.start()?;
    tokio::select! {
        ready = run.wait_ready() => ready?,
        _ = stop.cancelled() => return Ok(run.stop().await?),
    }
    tracing::info!("worker started");
    let result = tokio::select! {
        result = run.wait() => return Ok(result?),
        result = crate::sonic::queue::maintain(&pool) => result,
        result = media::maintain(&pool) => result,
        result = media::artwork::maintain(&pool) => result,
        result = crate::metadata::consume(&pool) => result,
        result = crate::library::watch::run(&pool) => result,
        result = crate::library::deferred::maintain(&pool) => result,
        _ = stop.cancelled() => Ok(()),
    };
    run.stop().await?;
    result
}
