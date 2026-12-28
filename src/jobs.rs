pub(crate) mod abandoned;
pub(crate) mod media;
pub(crate) mod settings;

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
    use crate::runtime::guarded;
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
    #[cfg(unix)]
    workers.add(crate::library::Saver(pool.clone()))?;
    workers.add(crate::scheduler::Maintenance(pool.clone()))?;
    workers.add(crate::scheduler::Reindexer(pool.clone()))?;
    workers.add(crate::scrobble::Sender(pool.clone()))?;
    workers.add(crate::scrobble::lastfm::Sender(pool.clone()))?;
    let (tracks, limits) = match settings::apply(&pool).await {
        Ok(stored) => (stored.sonic_tracks, stored.workers),
        Err(error) => {
            tracing::warn!(%error, "could not read the engine settings");
            (
                settings::default_sonic_tracks(),
                settings::QUEUES.map(|queue| queue.default),
            )
        }
    };
    let mut builder = Client::builder(pool.clone())
        .workers(workers)
        .queue("sonic", QueueConfig::new(tracks));
    for (queue, limit) in settings::QUEUES.iter().zip(limits) {
        builder = builder.queue(queue.name, QueueConfig::new(limit));
    }
    let id = abandoned::client_id();
    let lock = abandoned::hold(&pool, &id).await?;
    let client = builder
        .id(id.clone())
        .job_timeout(Duration::from_secs(30))
        .maintenance(MaintenanceConfig::default().with_rescue_after(Duration::from_secs(120)))
        .soft_stop_timeout(Duration::from_secs(5))
        .build()?;
    let mut run = client.start()?;
    // Its own task: the lock must outlive run.stop(), while jobs still drain.
    let keeper = tokio::spawn(abandoned::keep(pool.clone(), id, lock));
    tokio::select! {
        ready = run.wait_ready() => ready?,
        _ = stop.cancelled() => return Ok(run.stop().await?),
    }
    tracing::info!("worker started");
    let result = tokio::select! {
        result = run.wait() => return Ok(result?),
        result = guarded("abandoned jobs", || abandoned::maintain(&pool)) => result,
        result = guarded("engine settings", || tune(&client, &pool, tracks, limits)) => result,
        result = guarded("background load", || crate::background::adapt(&pool)) => result,
        result = guarded("sonic queue maintain", || crate::sonic::queue::maintain(&pool)) => result,
        result = guarded("steps of songs", || crate::background::job(crate::sonic::ends::maintain(&pool))) => result,
        result = guarded("media maintain", || media::maintain(&pool)) => result,
        result = guarded("media artwork maintain", || media::artwork::maintain(&pool)) => result,
        result = guarded("metadata consume", || crate::metadata::consume(&pool)) => result,
        result = guarded("metadata fill keywords", || crate::metadata::fill_keywords(&pool)) => result,
        result = guarded("library short songs fill record lengths", || crate::library::short_songs::fill_record_lengths(&pool)) => result,
        result = guarded("library short songs check endings", || crate::background::job(crate::library::short_songs::check_endings(&pool))) => result,
        result = guarded("library watch run", || crate::library::watch::run(&pool)) => result,
        result = guarded("library markers auto maintain", || crate::library::markers::auto::maintain(&pool)) => result,
        result = guarded("library deferred maintain", || crate::library::deferred::maintain(&pool)) => result,
        result = guarded("scrobble maintain", || crate::scrobble::maintain(&pool)) => result,
        result = guarded("library save maintain", || crate::library::maintain_saved(&pool)) => result,
        result = guarded("services maintain", || crate::services::maintain(&pool)) => result,
        _ = stop.cancelled() => Ok(()),
    };
    run.stop().await?;
    keeper.abort();
    result
}

/// Apply changed settings to this worker while it runs.
async fn tune(
    client: &Client,
    pool: &PgPool,
    mut tracks: usize,
    mut limits: [usize; settings::QUEUES.len()],
) -> Result<()> {
    let mut timer = tokio::time::interval(settings::REFRESH);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        let Ok(stored) = settings::apply(pool).await else {
            tracing::warn!("could not read the engine settings");
            continue;
        };
        if stored.sonic_tracks != tracks {
            // A lower limit waits for running tracks. It never cancels them.
            client
                .local_queues()
                .update("sonic", QueueConfig::new(stored.sonic_tracks))?;
            tracks = stored.sonic_tracks;
        }
        for ((queue, applied), limit) in
            settings::QUEUES.iter().zip(&mut limits).zip(stored.workers)
        {
            if *applied != limit {
                client
                    .local_queues()
                    .update(queue.name, QueueConfig::new(limit))?;
                *applied = limit;
            }
        }
    }
}
