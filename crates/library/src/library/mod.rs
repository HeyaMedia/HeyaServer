use ::server::library::*;
use anyhow::{Context, Result, bail, ensure};
use riverqueue::{Job, WorkContext, WorkOutcome, Worker, WorkerTimeout};
use serde_json::Value;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

mod books;
mod bootstrap;
pub(super) mod deferred;
pub(super) mod markers;
#[cfg(unix)]
mod nfo;
mod places;
mod remove;
#[cfg(unix)]
mod save;
mod scan;
pub(super) mod short_songs;
pub(super) mod watch;
pub use remove::Remover;
#[cfg(unix)]
pub use save::{Saver, maintain as maintain_saved};
#[cfg(not(unix))]
pub async fn maintain_saved(_: &sqlx::PgPool) -> anyhow::Result<()> {
    std::future::pending().await
}
async fn missing(pool: &PgPool, action: Missing) -> Result<()> {
    match action {
        Missing::List {
            name,
            limit,
            offset,
        } => {
            let library = get(pool, &name).await?;
            crate::cli::json(&held_files(pool, library.id, limit, offset).await?)
        }
        Missing::Confirm { name, count, as_of } => {
            let library = get(pool, &name).await?;
            let by = crate::db::By::CommandLine(&library.name);
            let done = actions::confirm_missing(pool, by, library.id, as_of, count)
                .await
                .context("cannot check the storage")?;
            match done {
                Ok(done) => crate::cli::json(&done),
                Err(Refused::Busy) => bail!("a scan of this library is running"),
                Err(Refused::Unreadable) => bail!("cannot check the storage"),
                Err(Refused::Changed) => {
                    bail!("the list is not as given: run `library missing list` again")
                }
            }
        }
    }
}

async fn get(pool: &PgPool, name: &str) -> Result<Library> {
    sqlx::query_as("SELECT id,name,kind FROM libraries WHERE name=$1 AND removed_at IS NULL")
        .bind(name)
        .fetch_optional(pool)
        .await?
        .context("unknown library")
}

pub async fn command(
    pool: &PgPool,
    action: Command,
    merged_artists: impl AsyncFn(&PgPool, bool) -> Result<()>,
) -> Result<()> {
    use volume::paths;

    match action {
        Command::CreditNames { apply } => tidy_credit_names(pool, apply).await,
        Command::PlaceEpisodes { apply, undo: true } => {
            places::undo(pool, std::io::stdin(), apply).await
        }
        Command::PlaceEpisodes { apply, undo: _ } => {
            places::run(pool, std::io::stdin(), apply).await
        }
        Command::MergedArtists { apply } => merged_artists(pool, apply).await,
        Command::AlbumArtists { apply } => mend_album_artists(pool, apply).await,
        Command::Covers {
            apply,
            fronts,
            only,
        } => {
            let only = only.map(std::fs::read_to_string).transpose()?;
            let fronts = fronts.map(std::fs::read_to_string).transpose()?;
            crate::http::judge_covers(
                pool,
                apply,
                fronts.as_deref().unwrap_or_default(),
                only.as_deref(),
            )
            .await
        }
        Command::Add {
            name,
            kind,
            path,
            link_root,
        } => {
            let credentials_changed = path.changes_credentials();
            let path = path.prepare().await?;
            let link_root = match link_root {
                Some(root) => {
                    ensure!(
                        matches!(path, paths::Prepared::Local { .. }),
                        "SMB libraries do not allow --link-root"
                    );
                    match (paths::Input::Local { path: root }).prepare().await? {
                        paths::Prepared::Local { path } => Some(path),
                        paths::Prepared::Smb { .. } => unreachable!(),
                    }
                }
                None => None,
            };
            let existing: Option<Library> = sqlx::query_as(
                "SELECT id,name,kind FROM libraries WHERE name=$1 AND removed_at IS NULL",
            )
            .bind(&name)
            .fetch_optional(pool)
            .await?;
            if let Some(existing) = existing {
                let rows = paths::list(pool, existing.id).await?;
                let saved = rows.iter().find(|saved| path.same_location(saved));
                let saved_link_root: Option<String> = sqlx::query_scalar(
                    "SELECT value FROM libraries_config
                     WHERE library_id=$1 AND library_path_id=$2 AND key='link_root'",
                )
                .bind(existing.id)
                .bind(saved.map(|saved| saved.id))
                .fetch_optional(pool)
                .await?;
                ensure!(
                    existing.kind == kind && saved.is_some() && saved_link_root == link_root,
                    "library name already registered with different settings"
                );
                ensure!(
                    !credentials_changed,
                    "use replace-path to update saved SMB credentials"
                );
                return crate::cli::json(&existing.id);
            }
            path.check_new().await?;
            let mut tx = pool.begin().await?;
            let id = create(&mut tx, &name, kind, vec![path]).await?;
            if let Some(root) = link_root {
                let path_id = paths::list(&mut *tx, id).await?[0].id;
                paths::set(&mut tx, id, Some(path_id), "link_root", &root).await?;
            }
            audit(&mut tx, None, "library.created", "library", id).await?;
            tx.commit().await?;
            crate::cli::json(&id)
        }
        Command::ScanStatus => crate::cli::json(&crate::http::latest_scans(pool).await?),
        Command::ScanStop { name } => {
            let library = get(pool, &name).await?;
            let by = crate::db::By::CommandLine(&library.name);
            crate::cli::json(&actions::stop_scans(pool, by, Some(library.id)).await?)
        }
        Command::Missing { action } => missing(pool, action).await,
        Command::Paths { name } => {
            let library = get(pool, &name).await?;
            crate::cli::json(&paths::list(pool, library.id).await?)
        }
        Command::AddPath { name, path } => {
            let library = get(pool, &name).await?;
            let path = path.prepare().await?;
            path.check_new().await?;
            let mut tx = pool.begin().await?;
            paths::lock(&mut tx, library.id).await?;
            let id = paths::add(&mut tx, library.id, path).await?;
            audit(&mut tx, None, "library.path_added", "library_path", id).await?;
            tx.commit().await?;
            crate::cli::json(&id)
        }
        Command::ReplacePath {
            name,
            path_id,
            path,
        } => {
            let path = path.prepare().await?;
            let library = get(pool, &name).await?;
            let mut tx = pool.begin().await?;
            paths::lock(&mut tx, library.id).await?;
            paths::replace(&mut tx, library.id, path_id, path).await?;
            audit(
                &mut tx,
                None,
                "library.path_updated",
                "library_path",
                path_id,
            )
            .await?;
            tx.commit().await?;
            crate::smb::forget(path_id);
            Ok(())
        }
        Command::RemovePath { name, path_id } => {
            let library = get(pool, &name).await?;
            let mut tx = pool.begin().await?;
            paths::lock(&mut tx, library.id).await?;
            paths::delete(&mut tx, library.id, path_id).await?;
            audit(
                &mut tx,
                None,
                "library.path_deleted",
                "library_path",
                path_id,
            )
            .await?;
            tx.commit().await?;
            crate::smb::forget(path_id);
            Ok(())
        }
        #[cfg(unix)]
        Command::SaveBeside { name, item, write } => {
            let library = get(pool, &name).await?;
            match item {
                Some(item) => save::title(pool, library.id, item, write).await,
                None => save::library(pool, library.id).await,
            }
        }
        #[cfg(not(unix))]
        Command::SaveBeside { .. } => bail!("writing beside the media needs a Unix server"),
        Command::Configure {
            name,
            scheduled,
            enrich,
            metadata_refresh_days,
            metadata_language,
        } => {
            let library = get(pool, &name).await?;
            let mut tx = pool.begin().await?;
            lock_live(&mut tx, library.id).await?;
            configure(
                &mut tx,
                library.id,
                scheduled,
                enrich,
                metadata_refresh_days,
                metadata_language.as_deref(),
            )
            .await?;
            audit(&mut tx, None, "library.configured", "library", library.id).await?;
            tx.commit().await?;
            Ok(())
        }
        Command::Prepare { name, options } => {
            let library = get(pool, &name).await?;
            crate::jobs::media::command(pool, library.id, options).await
        }
        Command::Markers { name, file } => {
            let library = get(pool, &name).await?;
            ensure!(
                matches!(library.kind, Kind::Tv | Kind::Anime | Kind::Movies),
                "expected TV, anime or movies"
            );
            if let Some(file) = file {
                ensure!(library.kind == Kind::Movies, "expected movies");
                let found = markers::movie::file(pool, file).await?;
                return crate::cli::json(&serde_json::json!({ "credits_ms": found }));
            }
            let mut tx = pool.begin().await?;
            let job_id = ::server::library::markers::queue(pool, &mut tx, library.id).await?;
            tx.commit().await?;
            crate::cli::json(&serde_json::json!({"job_id":job_id}))
        }
        Command::Items { name, after, limit } => {
            let library = get(pool, &name).await?;
            let rows: Vec<Value> = sqlx::query_scalar(
                "SELECT to_jsonb(e)-'entity_key' || jsonb_build_object('ids',coalesce((
                     SELECT jsonb_object_agg(d.key,d.value) FROM entity_fields d
                     WHERE d.field_type='detail' AND d.entity_id=e.id AND d.key IN ('tmdb','imdb','tvdb','tvmaze','anidb',
                         'anilist','mal','apple','deezer','musicbrainz','musicbrainz_release',
                         'isbn','asin','openlibrary','openlibrary_work','book_edition')
                 ),'{}')) FROM entities e
                 WHERE library_id=$1 AND available AND ($2::uuid IS NULL OR id>$2)
                 ORDER BY id LIMIT $3",
            )
            .bind(library.id)
            .bind(after)
            .bind(limit)
            .fetch_all(pool)
            .await?;
            crate::cli::json(&rows)
        }
        Command::List => {
            let rows: Vec<Value> = sqlx::query_scalar(
                "SELECT jsonb_build_object('id',l.id,'name',l.name,'kind',l.kind,'scanned_at',(
                    SELECT finished_at FROM task_runs r WHERE r.record_type='task' AND r.library_id=l.id
                      AND r.task='library_scan' AND r.outcome='completed'
                    ORDER BY r.started_at DESC,r.id LIMIT 1
                 )) FROM libraries l WHERE l.removed_at IS NULL ORDER BY l.name",
            )
            .fetch_all(pool)
            .await?;
            crate::cli::json(&rows)
        }
        Command::Remove { name, yes } => {
            let id: Uuid = sqlx::query_scalar("SELECT id FROM libraries WHERE name=$1")
                .bind(&name)
                .fetch_one(pool)
                .await?;
            if !yes {
                confirm_removal(&name)?;
            }
            crate::cli::json(&remove(pool, id, None).await?)
        }
        Command::Scan {
            name,
            queue,
            reprobe,
            verify,
            allow_empty,
            probe_limit,
            batch_size,
            restart_bootstrap,
        } => {
            let library = get(pool, &name).await?;
            let job = Scan {
                id: library.id,
                reprobe,
                verify,
                allow_empty,
                probe_limit,
                folders: Vec::new(),
            };
            let by = crate::db::By::CommandLine(&library.name);
            if queue {
                let mut tx = pool.begin().await?;
                let id = actions::request_scan(pool, &mut tx, by, job).await?;
                tx.commit().await?;
                crate::cli::json(&serde_json::json!({"job_id":id}))
            } else {
                let mut conn = pool.acquire().await?;
                crate::db::audit_by(&mut conn, by, "scan.requested", "library", library.id).await?;
                drop(conn);
                let bootstrap = batch_size.map(|size| bootstrap::Options {
                    batch_size: size as usize,
                    restart: restart_bootstrap,
                });
                crate::cli::json(&scan::run(pool, &job, None, bootstrap).await?)
            }
        }
        Command::Probe { name, limit, queue } => {
            let library = get(pool, &name).await?;
            ensure!(
                library.kind != Kind::Books,
                "deferred media probes require an audio or video library"
            );
            if queue {
                let mut tx = pool.begin().await?;
                let job_id = deferred::enqueue(pool, &mut tx, library.id, limit).await?;
                tx.commit().await?;
                crate::cli::json(&serde_json::json!({"job_id":job_id}))
            } else {
                crate::cli::json(&deferred::run(pool, library.id, limit).await?)
            }
        }
        Command::Files {
            name,
            review,
            missing,
            after,
            limit,
        } => {
            let library = get(pool, &name).await?;
            let mut rows: Vec<Value> = sqlx::query_scalar(
                "SELECT to_jsonb(f)-'content_stamp' FROM library_files f
                 JOIN library_paths p ON p.id=f.library_path_id
                 WHERE p.library_id=$1 AND ($2 OR f.status<>'missing')
                   AND (NOT $3 OR f.last_error IS NOT NULL OR f.status IN ('error','encrypted'))
                   AND ($4::uuid IS NULL OR f.id>$4) ORDER BY f.id LIMIT $5",
            )
            .bind(library.id)
            .bind(missing)
            .bind(review)
            .bind(after)
            .bind(limit)
            .fetch_all(pool)
            .await?;
            describe_files(&mut *pool.acquire().await?, library.kind, &mut rows).await?;
            crate::cli::json(&rows)
        }
    }
}

/// Inspection results are stored as typed rows. Operators read them as one
/// `probe` document per file, with the `entry` the scanner reads from it.
async fn describe_files(
    conn: &mut sqlx::PgConnection,
    kind: Kind,
    rows: &mut [Value],
) -> Result<()> {
    let id = |row: &Value, key: &str| row[key].as_str().and_then(|id| id.parse::<Uuid>().ok());
    let ids: Vec<Uuid> = rows.iter().filter_map(|row| id(row, "id")).collect();
    let mut facts = inventory::facts::load(conn, &ids).await?;
    // Sidecar paths are relative to their library path.
    let mut primary = std::collections::BTreeMap::<Uuid, Vec<Uuid>>::new();
    for row in rows.iter().filter(|row| row["class"] == "primary") {
        if let (Some(path), Some(file)) = (id(row, "library_path_id"), id(row, "id")) {
            primary.entry(path).or_default().push(file);
        }
    }
    let mut sidecars = std::collections::BTreeMap::new();
    for (path, files) in primary {
        sidecars.insert(path, deferred::sidecars(conn, &files).await?);
    }
    for row in rows {
        let (probe, companions) = id(row, "id")
            .and_then(|id| facts.remove(&id))
            .map(|f| (f.probe, f.companions))
            .unzip();
        if let Some(companions) = companions {
            row["companions"] = companions;
        }
        let entry = id(row, "library_path_id")
            .filter(|_| row["class"] == "primary")
            .and_then(|path| sidecars.get(&path))
            .and_then(|sidecars| {
                let path = row["path"].as_str()?;
                parse::identify(kind, path, sidecars, probe.as_ref()).0
            });
        row["entry"] = serde_json::to_value(entry)?;
        if let Some(probe) = probe {
            row["probe"] = probe;
        }
    }
    Ok(())
}

/// Ask on a terminal for the library name. Scripts pass `--yes`.
fn confirm_removal(name: &str) -> Result<()> {
    use std::io::{self, BufRead, IsTerminal, Write};
    ensure!(
        io::stdin().is_terminal(),
        "pass --yes to remove a library without a terminal"
    );
    eprint!(
        "This revokes access to {name:?} and queues removal of its index and related records. \
         Media files stay on disk.\nType the library name to remove it: "
    );
    io::stderr().flush()?;
    let answer = io::stdin()
        .lock()
        .lines()
        .next()
        .context("missing confirmation")??;
    ensure!(answer.trim() == name, "library kept");
    Ok(())
}

pub struct Scanner(pub PgPool);

impl Worker<Scan> for Scanner {
    type Error = anyhow::Error;

    fn timeout(&self, _: &Job<Scan>) -> WorkerTimeout {
        crate::jobs::settings::timeout("library_scan")
    }

    async fn work(&self, ctx: WorkContext, job: Job<Scan>) -> Result<WorkOutcome> {
        if let Some(wait) =
            crate::scheduler::window::hold(&self.0, Some(&job.row.queue), job.id()).await?
        {
            return Ok(WorkOutcome::Snooze(wait));
        }
        let args = &job.args;
        let stop = ctx.cancellation_token().child_token();
        let scan = scan::run(&self.0, args, Some((job.id(), &stop)), None);
        let (run, away) = volume::pulse::stopping(&stop, scan).await;
        let run = match run {
            Err(error) if error.is::<scan::Busy>() => {
                return Ok(WorkOutcome::Snooze(Duration::from_secs(3)));
            }
            // A server that restarts, or a disk that is away, comes back. A folder
            // already saved is walked again, after the new ones, but not saved twice.
            Err(error) if volume::unreachable(&error) => {
                tracing::warn!(target: "heya::library", library_id=%args.id, job_id=job.id(), "library storage is away, the scan continues later");
                return Ok(WorkOutcome::Snooze(Duration::from_secs(600)));
            }
            Err(error) if !error.is::<sqlx::Error>() => {
                // A failed identity check or invalid configuration needs attention.
                // Repeating the same walk cannot fix it.
                tracing::warn!(target: "heya::library", library_id=%args.id, job_id=job.id(), "library scan stopped, see scan history");
                return Ok(WorkOutcome::Discard);
            }
            result => result?,
        };
        let Some(report) = run else {
            if away && !ctx.cancellation_token().is_cancelled() {
                tracing::warn!(target: "heya::library", library_id=%args.id, job_id=job.id(), "the disks of the library do not answer, the scan continues later");
                return Ok(WorkOutcome::Snooze(Duration::from_secs(600)));
            }
            // River distinguishes remote cancellation from a worker shutdown
            // when the worker reports a cooperative interruption.
            if ctx.cancellation_token().is_cancelled() {
                return Err(interrupted());
            }
            return Ok(WorkOutcome::Cancel);
        };
        tracing::info!(target: "heya::library",
            job_id = job.id(),
            library = %report.library,
            files = report.files,
            added = report.added,
            updated = report.updated,
            moved = report.moved,
            replaced = report.replaced,
            missing_held = report.missing_held,
            processing_pending = report.processing_pending,
            processing_failed = report.processing_failed,
            "library scan complete"
        );
        Ok(WorkOutcome::Complete)
    }
}

/// Rebuild the catalog from the current configured paths and file observations.
pub async fn reindex(pool: &PgPool, name: &str) -> Result<()> {
    let library = get(pool, name).await?;
    let job = Scan::asked(library.id, true, false);
    scan::run(pool, &job, None, None).await?;
    Ok(())
}
