//! Publish video identities from committed observations while probes catch up.
//! Music and books need embedded facts before their identity can be trusted.
use std::time::Duration;

use anyhow::Result;
use riverqueue::{Client, Job, JobArgs, WorkContext, WorkOutcome, Worker, WorkerTimeout};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{Pending, hints, options};
use crate::library::{
    Kind, catalog, parse,
    progress::{self, Phase, Progress, Task},
};

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "library_identify")]
pub(crate) struct Identify {
    id: Uuid,
}

pub(crate) struct Identifier(pub PgPool);

// Both dispatch and execution use the same test. A linked file no longer
// needs early publication, even while its technical inspection is pending.
async fn unlinked(conn: &mut PgConnection, root: Uuid, limit: i64) -> Result<Vec<Pending>> {
    Ok(sqlx::query_as(
        "WITH todo AS MATERIALIZED (
             SELECT f.id FROM library_files f
             WHERE f.library_path_id=$1 AND f.class='primary' AND f.status='ok'
               AND f.inspection_pending AND NOT f.rescan_needed AND f.probed_at IS NULL
               AND f.last_error IS NULL
               AND NOT EXISTS (SELECT FROM entity_files ef WHERE ef.file_id=f.id)
             ORDER BY f.id LIMIT 256
         ), ready AS MATERIALIZED (
             SELECT t.id FROM todo t WHERE NOT EXISTS (
                 SELECT FROM library_files_details p JOIN library_files s
                   ON s.library_path_id=$1 AND s.path=p.value AND s.class='sidecar'
                  AND s.status<>'missing' AND NOT s.rescan_needed AND s.inspection_pending
                 WHERE p.file_id=t.id AND p.key='companion_path'
             ) ORDER BY t.id LIMIT $2
         ) SELECT f.id,f.path,f.content_stamp stamp,f.xmin::text version,f.size_bytes,f.class,
                  false probed,f.verification_needed verify,f.retry_count attempts
           FROM ready JOIN library_files f ON f.id=ready.id ORDER BY f.id",
    )
    .bind(root)
    .bind(limit)
    .fetch_all(conn)
    .await?)
}

// One coalesced job per library, including observations left by an interrupted
// worker. An idle library produces no jobs. Keep its file paths out of River.
pub(super) async fn dispatch(pool: &PgPool) -> Result<()> {
    let roots: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT l.id,p.id FROM libraries l JOIN library_paths p ON p.library_id=l.id
         WHERE l.removed_at IS NULL AND l.kind IN ('movies','tv','anime')
           AND NOT EXISTS (SELECT FROM river_job j WHERE j.kind='library_identify'
               AND j.args->>'id'=l.id::text
               AND j.state IN ('available','scheduled','running','retryable','pending'))
         ORDER BY l.id,p.id",
    )
    .fetch_all(pool)
    .await?;
    let mut queued = None;
    for (id, root) in roots {
        if queued == Some(id)
            || unlinked(&mut *pool.acquire().await?, root, 1)
                .await?
                .is_empty()
        {
            continue;
        }
        Client::builder(pool.clone())
            .build()?
            .insert(Identify { id })
            .opts(options())
            .await?;
        queued = Some(id);
    }
    Ok(())
}

impl Identifier {
    async fn publish(&self, id: Uuid) -> Result<WorkOutcome> {
        let mut tx = self.0.begin().await?;
        // Same lock order as inventory and inspection. Only local database
        // work takes place under this lock, with one root per batch.
        let kind: Option<Kind> = sqlx::query_scalar(
            "SELECT kind FROM libraries WHERE id=$1 AND removed_at IS NULL
             AND kind IN ('movies','tv','anime') FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(kind) = kind else {
            return Ok(WorkOutcome::Cancel);
        };
        let roots: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM library_paths WHERE library_id=$1 ORDER BY id")
                .bind(id)
                .fetch_all(&mut *tx)
                .await?;
        for root in roots {
            let files = unlinked(&mut tx, root, 128).await?;
            let Some(first) = files.first() else { continue };
            let update =
                Progress::new(Task::LibraryIdentify, Some(id), Phase::Matching).at(&first.path);
            progress::report(&mut *tx, update).await;
            let sidecars = hints(&mut tx, &files).await?;
            let mut entries = Vec::with_capacity(files.len());
            let mut unknown = Vec::new();
            let mut reasons = Vec::new();
            for file in files {
                let (entry, issue) = parse::identify(kind, &file.path, &sidecars, None);
                if entry.is_none() {
                    unknown.push(file.id);
                    reasons.push(issue.unwrap_or("unrecognized_name"));
                }
                // An unrecognized file can still have an assignment by hand.
                entries.push((file.id, entry));
            }
            if !unknown.is_empty() {
                // Leave technical inspection pending even for unrecognized files.
                sqlx::query(
                    "UPDATE library_files f SET last_error=u.reason
                     FROM unnest($1::uuid[],$2::text[]) u(id,reason) WHERE f.id=u.id",
                )
                .bind(unknown)
                .bind(reasons)
                .execute(&mut *tx)
                .await?;
            }
            catalog::apply_entries(&mut tx, id, &entries).await?;
            tx.commit().await?;
            return Ok(WorkOutcome::Snooze(Duration::from_millis(100)));
        }
        tx.commit().await?;
        Ok(WorkOutcome::Complete)
    }
}

impl Worker<Identify> for Identifier {
    type Error = anyhow::Error;

    fn timeout(&self, _: &Job<Identify>) -> WorkerTimeout {
        crate::jobs::settings::timeout("library_identify")
    }

    async fn work(&self, ctx: WorkContext, job: Job<Identify>) -> Result<WorkOutcome> {
        tokio::select! {
            result = crate::background::job(self.publish(job.args.id)) => result,
            _ = ctx.cancellation_token().cancelled() => Err(crate::library::interrupted()),
        }
    }
}
