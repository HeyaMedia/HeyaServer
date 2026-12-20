//! Native filesystem events signal that a library may have changed.
//! The regular scanner remains the authority, including after offline periods.
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use riverqueue::Client;
use sqlx::PgPool;
use uuid::Uuid;

use super::{Scan, enqueue};

struct Watch {
    _handle: RecommendedWatcher,
    changed: Arc<AtomicBool>,
    due: Option<Instant>,
    roots: Vec<PathBuf>,
}

impl Watch {
    fn new(roots: Vec<PathBuf>) -> Result<Self> {
        let changed = Arc::new(AtomicBool::new(true));
        let flag = changed.clone();
        let mut handle =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if !matches!(event,Ok(ref e) if matches!(e.kind,EventKind::Access(_))) {
                    flag.store(true, Ordering::Relaxed);
                }
            })?;
        for root in &roots {
            handle.watch(root, RecursiveMode::Recursive)?;
        }
        Ok(Self {
            _handle: handle,
            changed,
            due: None,
            roots,
        })
    }
}

async fn refresh(pool: &PgPool, watches: &mut HashMap<Uuid, Watch>) -> Result<()> {
    let rows: Vec<(Uuid, String, Option<String>)> = sqlx::query_as(
        "SELECT id,root_path,link_root FROM library WHERE watch AND smb_url IS NULL",
    )
    .fetch_all(pool)
    .await?;
    watches.retain(|id, _| rows.iter().any(|r| r.0 == *id));
    for (id, root, links) in rows {
        let roots: Vec<PathBuf> = std::iter::once(root)
            .chain(links)
            .map(PathBuf::from)
            .collect();
        let mut online = true;
        for path in &roots {
            if !tokio::fs::metadata(path).await.is_ok_and(|m| m.is_dir()) {
                online = false;
                break;
            }
        }
        if !online {
            watches.remove(&id);
            continue;
        }
        if watches.get(&id).is_some_and(|w| w.roots == roots) {
            continue;
        }
        match Watch::new(roots) {
            Ok(watch) => {
                watches.insert(id, watch);
            }
            Err(error) => tracing::warn!(%id,%error,"cannot watch library, use scheduled scans"),
        }
    }
    Ok(())
}

pub async fn run(pool: &PgPool) -> Result<()> {
    let jobs = Client::builder(pool.clone()).build()?;
    let mut watches = HashMap::new();
    let mut poll = tokio::time::interval(Duration::from_secs(5));
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        tokio::select! {
            _=poll.tick()=>if let Err(error)=refresh(pool,&mut watches).await {
                tracing::warn!(%error,"could not refresh library watches");
            },
            _=tick.tick()=>{}
        }
        for (&id, watch) in &mut watches {
            if watch.changed.swap(false, Ordering::Relaxed) {
                watch.due = Some(Instant::now() + Duration::from_secs(2));
            }
            if !watch.due.is_some_and(|d| d <= Instant::now()) {
                continue;
            }
            // Keep a trailing scan pending if the library changed mid-scan.
            let busy = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM river_job
                WHERE kind='library_scan' AND state='running' AND args->>'id'=$1)",
            )
            .bind(id.to_string())
            .fetch_one(pool)
            .await;
            if !matches!(busy, Ok(false)) {
                watch.due = Some(Instant::now() + Duration::from_secs(3));
                continue;
            }
            match enqueue(
                &jobs,
                Scan {
                    id,
                    reprobe: false,
                    verify: false,
                    allow_empty: false,
                    probe_limit: None,
                },
            )
            .await
            {
                Ok(_) => watch.due = None,
                Err(error) => {
                    tracing::warn!(%id,%error,"could not queue library change");
                    watch.due = Some(Instant::now() + Duration::from_secs(10));
                }
            }
        }
    }
}
