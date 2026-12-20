use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;

#[derive(Debug, Serialize, JsonSchema)]
pub struct Stats {
    pub service: &'static str,
    pub version: &'static str,
    pub queue: Queue,
    pub library: LibraryStats,
    pub schedules: Vec<crate::scheduler::Schedule>,
}

#[derive(Debug, sqlx::FromRow, Serialize, JsonSchema)]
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
    // Keep readiness and status checks independent of the number of media files.
    let library = sqlx::query_as(
        "SELECT count(*) AS libraries,
                coalesce(sum((last_report->>'files')::integer),0) AS files,
                coalesce(sum((last_report->>'identified')::integer),0) AS identified,
                coalesce(sum((last_report->>'needs_review')::integer),0) AS needs_review,
                coalesce(sum((last_report->>'invalid_media')::integer),0) AS invalid_media,
                coalesce(sum((last_report->>'invalid_sidecars')::integer),0) AS invalid_sidecars
         FROM library",
    )
    .fetch_one(pool)
    .await?;
    Ok(Stats {
        service: crate::NAME,
        version: crate::VERSION,
        queue,
        library,
        schedules: crate::scheduler::schedules(pool).await?,
    })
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
