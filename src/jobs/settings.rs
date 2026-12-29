//! Server-wide engine settings. They live in `config` rows without an account.
//! Each process applies them again every few seconds, so a change needs no
//! restart.
use crate::{accelerator, http::prepared};
use anyhow::Result;
pub use heya_server_media::settings::*;
use sqlx::PgPool;
use std::{
    sync::{
        Once,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

static PREPARE_ALL: AtomicBool = AtomicBool::new(false);

/// The applied preparation scope of this process.
pub fn prepare_all() -> bool {
    PREPARE_ALL.load(Ordering::Relaxed)
}

/// Load the settings and put them into effect in this process.
pub async fn apply(pool: &PgPool) -> Result<Settings> {
    let settings = load(pool).await?;
    settings.set_limits();
    prepared::set_cache_limit(settings.video_cache_bytes);
    accelerator::configure(settings.video_jobs, &settings.video_engine);
    accelerator::find_reshaper().await;
    let memory = settings.sonic_memory_gb;
    crate::sonic::room::configure(memory.unwrap_or_else(crate::sonic::room::default_gb));
    PREPARE_ALL.store(settings.prepare_all, Ordering::Relaxed);
    Ok(settings)
}

pub const REFRESH: Duration = Duration::from_secs(5);

/// Keep a process without a worker current. Calls after the first do nothing.
pub fn follow(pool: &PgPool) {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        let pool = pool.clone();
        tokio::spawn(async move {
            let mut timer = tokio::time::interval(REFRESH);
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            while !pool.is_closed() {
                timer.tick().await;
                if apply(&pool).await.is_err() {
                    tracing::warn!("could not read the engine settings");
                }
            }
        });
    });
}
