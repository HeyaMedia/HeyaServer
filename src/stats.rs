use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use std::sync::LazyLock;

use crate::kept::Kept;

#[derive(Debug, Serialize, JsonSchema)]
pub struct Stats {
    pub service: &'static str,
    pub version: &'static str,
    pub queue: Queue,
    pub library: LibraryStats,
    pub schedules: Vec<crate::scheduler::Schedule>,
}

#[derive(Clone, Debug, sqlx::FromRow, Serialize, JsonSchema)]
pub struct LibraryStats {
    pub libraries: i64,
    pub files: i64,
    /// Primary files with a local identity, including unplayable fixtures.
    pub identified: i64,
    /// Primary files whose names and tags did not establish an identity.
    pub needs_review: i64,
    pub invalid_media: i64,
    pub invalid_sidecars: i64,
}

#[derive(Debug, sqlx::FromRow, Serialize, JsonSchema)]
pub struct Queue {
    pub waiting: i64,
    pub running: i64,
    pub discarded: i64,
}

pub async fn read(pool: &PgPool) -> sqlx::Result<Stats> {
    let queue = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE state IN ('available','scheduled','pending','retryable')) AS waiting,
                count(*) FILTER (WHERE state = 'running') AS running,
                count(*) FILTER (WHERE state = 'discarded') AS discarded
         FROM river_job WHERE state NOT IN ('completed','cancelled')"
    ).fetch_one(pool).await?;
    static LIBRARY: LazyLock<Kept<(), LibraryStats>> = LazyLock::new(Default::default);
    let counted = pool.clone();
    let library = LIBRARY
        .get((), async move { library(&counted).await })
        .await?;
    Ok(Stats {
        service: crate::NAME,
        version: crate::VERSION,
        queue,
        library,
        schedules: crate::scheduler::schedules(pool).await?,
    })
}

async fn library(pool: &PgPool) -> sqlx::Result<LibraryStats> {
    // One file can play multiple episodes. Count it only once in the inventory.
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM libraries WHERE removed_at IS NULL) AS libraries,
                count(*) AS files,
                count(*) FILTER (WHERE class='primary' AND linked.file_id IS NOT NULL) AS identified,
                count(*) FILTER (WHERE class='primary' AND NOT inspection_pending
                                 AND linked.file_id IS NULL) AS needs_review,
                count(*) FILTER (WHERE class IN ('primary','extra') AND status IN ('error','encrypted')) AS invalid_media,
                count(*) FILTER (WHERE class='sidecar' AND status='error') AS invalid_sidecars
         FROM library_files f
         JOIN library_paths p ON p.id=f.library_path_id
         JOIN libraries l ON l.id=p.library_id AND l.removed_at IS NULL
         LEFT JOIN (SELECT DISTINCT file_id FROM entity_files) linked ON linked.file_id=f.id
         WHERE f.status <> 'missing'",
    )
    .fetch_one(pool)
    .await
}

impl Stats {
    pub fn print(&self) {
        println!(
            "{} · v{}\n\n  Waiting    {:>8}\n  Running    {:>8}\n  Discarded  {:>8}",
            crate::TITLE,
            self.version,
            self.queue.waiting,
            self.queue.running,
            self.queue.discarded
        );
        println!(
            "\nLibraries    {:>8}\n  Files      {:>8}\n  Identified {:>8}\n  Review     {:>8}",
            self.library.libraries,
            self.library.files,
            self.library.identified,
            self.library.needs_review
        );
        println!("\nScheduled tasks (UTC)");
        for task in &self.schedules {
            println!(
                "  {}    {}    {}",
                task.name,
                task.next_run
                    .map(|t| t.to_rfc3339())
                    .unwrap_or_else(|| "paused".into()),
                task.state.as_deref().unwrap_or("no runs yet")
            );
        }
    }
}
