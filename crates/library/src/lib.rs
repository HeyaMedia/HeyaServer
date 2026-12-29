//! Work started by the library commands and the background queues.
use ::server::*;
use anyhow::Result;
use riverqueue::Workers;
use sqlx::PgPool;

mod library;
use heya_server_media as cli;
pub use library::{command, reindex};

#[cfg(test)]
#[path = "../../../tests/service/postgres.rs"]
mod test_postgres;

pub fn register(workers: &mut Workers, pool: &PgPool) -> Result<()> {
    workers.add(library::markers::Detector(pool.clone()))?;
    workers.add(library::Scanner(pool.clone()))?;
    workers.add(library::Remover(pool.clone()))?;
    workers.add(library::deferred::Prober(pool.clone()))?;
    workers.add(library::deferred::Processor(pool.clone()))?;
    workers.add(library::deferred::identify::Identifier(pool.clone()))?;
    #[cfg(unix)]
    workers.add(library::Saver(pool.clone()))?;
    Ok(())
}

pub async fn maintain(pool: PgPool) -> Result<()> {
    use runtime::guarded;
    tokio::select! {
        result = guarded("library short songs fill record lengths", || library::short_songs::fill_record_lengths(&pool)) => result,
        result = guarded("library short songs check endings", || crate::background::job(library::short_songs::check_endings(&pool))) => result,
        result = guarded("library watch run", || library::watch::run(&pool)) => result,
        result = guarded("library markers auto maintain", || library::markers::auto::maintain(&pool)) => result,
        result = guarded("library deferred maintain", || library::deferred::maintain(&pool)) => result,
        result = guarded("library save maintain", || library::maintain_saved(&pool)) => result,
    }
}
