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

#[derive(Clone, Debug, Serialize, JsonSchema)]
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
    let library = library(pool).await?;
    Ok(Stats {
        service: crate::NAME,
        version: crate::VERSION,
        queue,
        library,
        schedules: crate::scheduler::schedules(pool).await?,
    })
}

async fn library(pool: &PgPool) -> sqlx::Result<LibraryStats> {
    // The files of each library are counted as they change (`library_deltas`),
    // and the broken ones are few. The primary files are counted in an index,
    // and those without a title are a short list of their own.
    let files = sqlx::query_as::<_, (i64, i64, i64, i64)>(
        "SELECT (SELECT count(*) FROM libraries WHERE removed_at IS NULL),
                (SELECT coalesce(sum(files),0)::bigint FROM library_deltas
                 WHERE measure='files' AND library_id IN (SELECT id FROM libraries WHERE removed_at IS NULL)),
                count(*) FILTER (WHERE class IN ('primary','extra')),
                count(*) FILTER (WHERE class='sidecar' AND status='error')
         FROM library_files
         WHERE status IN ('error','encrypted')
           AND library_id IN (SELECT id FROM libraries WHERE removed_at IS NULL)",
    )
    .fetch_one(pool);
    let primaries = sqlx::query_as::<_, (i64, i64, i64)>(
        "SELECT (SELECT count(*) FROM library_files
                 WHERE class='primary' AND status<>'missing'
                   AND library_id IN (SELECT id FROM libraries WHERE removed_at IS NULL)),
                count(*), count(*) FILTER (WHERE NOT f.inspection_pending)
         FROM work u
         CROSS JOIN LATERAL (SELECT id,inspection_pending FROM library_files
             WHERE id=u.file_id AND class='primary' AND status<>'missing'
               AND library_id IN (SELECT id FROM libraries WHERE removed_at IS NULL)
             OFFSET 0) f
         WHERE u.queue='untitled' AND NOT EXISTS (SELECT FROM entity_files x WHERE x.file_id=f.id)",
    )
    .fetch_one(pool);
    let ((libraries, files, invalid_media, invalid_sidecars), (primary, unlinked, needs_review)) =
        tokio::try_join!(files, primaries)?;
    Ok(LibraryStats {
        libraries,
        files,
        identified: (primary - unlinked).max(0),
        needs_review,
        invalid_media,
        invalid_sidecars,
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
