//! Connections of accounts to outside services, and the lists that come from
//! them. Matching, merging, limits and errors live here. An adapter such as
//! `plex` only reads the service.
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

pub mod connect;
pub mod files;
pub mod links;
pub mod matching;
mod merge;
mod plan;
pub mod plays;
pub mod plex;
pub mod runs;
pub mod write;

/// Why something stopped, as a public code. It never holds a title, a path or
/// an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stop(pub &'static str);

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Stop {}

pub fn code(error: &anyhow::Error) -> Option<&'static str> {
    error.downcast_ref::<Stop>().map(|stop| stop.0)
}

/// How often the missing entries are looked at, when a scan added titles.
const SWEEP: Duration = Duration::from_secs(60);
/// How often the linked lists are read again.
const FOLLOW: Duration = Duration::from_secs(60 * 60);
/// A list made by rules does not say that it changed, so it is read this often.
const GENERATED_HOURS: i64 = 24;

/// Put arrived titles into their places, and follow the linked lists.
pub async fn maintain(pool: &PgPool) -> anyhow::Result<()> {
    let mut timer = tokio::time::interval(crate::runtime::pass_interval(SWEEP));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut added: Option<Option<DateTime<Utc>>> = None;
    let mut followed: Option<Instant> = None;
    loop {
        timer.tick().await;
        let newest: Result<Option<DateTime<Utc>>, _> =
            sqlx::query_scalar("SELECT max(finished_at) FROM task_runs WHERE added_count>0")
                .fetch_one(pool)
                .await;
        match newest {
            Ok(newest) if added != Some(newest) => match links::fill_missing(pool).await {
                Ok(()) => added = Some(newest),
                Err(_) => {
                    tracing::warn!(target: "heya::services", "could not look for missing playlist entries")
                }
            },
            Ok(_) => {}
            Err(_) => tracing::warn!(target: "heya::services", "could not read the scan history"),
        }
        if followed.is_none_or(|last| last.elapsed() >= FOLLOW) {
            followed = Some(Instant::now());
            if follow(pool).await.is_err() {
                tracing::warn!(target: "heya::services", "could not follow the linked lists");
            }
        }
    }
}

/// A linked list: the list here, its ID there, the change there that was read,
/// whether rules make it, and when it was last read.
type Followed = (
    Uuid,
    String,
    Option<DateTime<Utc>>,
    bool,
    Option<DateTime<Utc>>,
    bool,
);

/// Read again the lists that changed there.
async fn follow(pool: &PgPool) -> anyhow::Result<()> {
    let accounts: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT c.account_id FROM service_connections c
         JOIN list_links k ON k.connection_id=c.id
         JOIN accounts a ON a.id=c.account_id AND NOT a.disabled
         WHERE c.service='plex'",
    )
    .fetch_all(pool)
    .await?;
    for account in accounts {
        let opened = match connect::open(pool, account).await {
            Ok(opened) => opened,
            Err(_) => continue,
        };
        let remote = match opened.server.playlists().await {
            Ok(remote) => remote,
            Err(stop) => {
                connect::note(pool, opened.id, Some(stop.0)).await?;
                continue;
            }
        };
        connect::note(pool, opened.id, None).await?;
        let linked: Vec<Followed> = sqlx::query_as(
            "SELECT list_id,remote_id,remote_changed_at,generated,synced_at,
                    direction='both'
                        OR EXISTS (SELECT FROM service_writes w WHERE w.link_id=list_links.id)
                 FROM list_links
                 WHERE connection_id=$1",
        )
        .bind(opened.id)
        .fetch_all(pool)
        .await?;
        // One reading of the songs serves every list of the round.
        let mut catalog = None;
        for (list, remote_id, changed_at, generated, synced_at, written) in linked {
            let there = remote.iter().find(|list| list.id == remote_id);
            let stale = generated
                && synced_at.is_none_or(|at| (Utc::now() - at).num_hours() >= GENERATED_HOURS);
            // A list that is written may have changed here alone, and a write
            // that stopped halfway is finished.
            // A list that is gone there stays here, and its link says so.
            if there.is_none_or(|there| there.changed_at != changed_at || stale || written)
                && links::run_with(pool, account, list, links::Consent::Ask, &mut catalog)
                    .await
                    .is_err()
            {
                tracing::warn!(target: "heya::services", %list, "could not follow a linked list");
            }
        }
    }
    Ok(())
}
