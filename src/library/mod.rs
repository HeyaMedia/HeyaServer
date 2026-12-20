mod books;
mod bootstrap;
mod catalog;
mod companions;
pub(crate) mod deferred;
pub(crate) mod inventory;
pub(crate) mod markers;
mod parse;
pub(crate) mod probe;
mod scan;
pub use scan::Report;
pub(crate) fn scan_lock(id: uuid::Uuid) -> sqlx::postgres::PgAdvisoryLock {
    sqlx::postgres::PgAdvisoryLock::new(format!("heya:library:{id}"))
}
mod sidecar;
pub(crate) mod smb;
pub mod watch;

use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result, ensure};
use clap::{Subcommand, ValueEnum};
use riverqueue::{
    Client, InsertOpts, Job, JobArgs, JobState, UniqueOpts, WorkContext, WorkOutcome, Worker,
    WorkerTimeout,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, ValueEnum, sqlx::Type, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
#[sqlx(type_name = "text", rename_all = "lowercase")]
pub enum Kind {
    Movies,
    Tv,
    Anime,
    Music,
    Books,
    Audiobooks,
}

#[derive(Clone, sqlx::FromRow)]
struct Library {
    id: Uuid,
    name: String,
    kind: Kind,
    root_path: String,
    link_root: Option<String>,
    smb_url: Option<String>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Register a directory or a read-only SMB URL. Repeat the command to reuse it.
    Add {
        name: String,
        kind: Kind,
        root: PathBuf,
        /// Allow file symlinks to targets under this additional directory.
        #[arg(long)]
        link_root: Option<PathBuf>,
    },
    /// Check the configured read-only SMB mount and resolve a library URL.
    SmbCheck { root: String },
    /// Validate one movie NFO for the private export directory.
    ExportSidecar {
        name: String,
        item: Uuid,
        /// Write a new file. Never replace an existing file.
        #[arg(long)]
        write: bool,
    },
    /// Show registered libraries and the last successful scan for each.
    List,
    /// Configure filesystem events, scheduled scans and metadata lookups for this library.
    Configure {
        name: String,
        #[arg(long, action=clap::ArgAction::Set)]
        watch: Option<bool>,
        #[arg(long, action=clap::ArgAction::Set)]
        scheduled: Option<bool>,
        /// Submit item evidence to the shared catalog on the next scan.
        #[arg(long, action=clap::ArgAction::Set)]
        enrich: Option<bool>,
        /// Include matched items in the scheduled metadata refresh.
        #[arg(long, action=clap::ArgAction::Set)]
        refresh_metadata: Option<bool>,
        /// Permit provider title searches when the catalog has no match.
        #[arg(long, action=clap::ArgAction::Set)]
        upstream: Option<bool>,
    },
    /// Queue local opening and credit detection for one TV or anime library.
    Markers { name: String },
    /// Show grouped local items and their IDs.
    Items { name: String },
    /// Inspect pending primary files from the last inventory.
    Probe {
        name: String,
        /// Maximum number of pending files to process in this batch.
        #[arg(long, default_value_t = deferred::DEFAULT_LIMIT, value_parser = clap::value_parser!(u32).range(1..=1000))]
        limit: u32,
        /// Send the batch to a River worker that can access the library.
        #[arg(long)]
        queue: bool,
    },
    /// Scan one library and publish its inventory atomically.
    Scan {
        name: String,
        /// Send the scan to a River worker that can access the same paths.
        #[arg(long)]
        queue: bool,
        /// Run ffprobe again even when the file has not changed.
        #[arg(long)]
        reprobe: bool,
        /// Decode a short sample with FFmpeg for files without a cached check.
        #[arg(long)]
        verify: bool,
        /// Mark previous files missing even if no primary media remains.
        #[arg(long)]
        allow_empty: bool,
        /// Inspect up to this many pending files. Use 0 to leave media inspection pending.
        #[arg(long, conflicts_with_all = ["reprobe", "verify"])]
        probe_limit: Option<usize>,
        /// Resume SMB inventory in batches of this many top-level entries.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=10_000), conflicts_with_all = ["queue", "reprobe", "verify", "allow_empty"])]
        batch_size: Option<u32>,
        /// Discard the saved SMB inventory checkpoint after confirming the registered root.
        #[arg(long, requires = "batch_size")]
        restart_bootstrap: bool,
    },
    /// Inspect local files and parsed entries in path order.
    Files {
        name: String,
        /// Only show ambiguous names, invalid media and malformed sidecars.
        #[arg(long)]
        review: bool,
        /// Include files missing from the last successful scan.
        #[arg(long)]
        missing: bool,
    },
}

fn directory(path: PathBuf) -> Result<String> {
    let path = path.canonicalize().context("open library directory")?;
    ensure!(path.is_dir(), "expected a directory");
    Ok(path
        .to_str()
        .context("directory path is not UTF-8")?
        .to_owned())
}

async fn get(pool: &PgPool, name: &str) -> Result<Library> {
    sqlx::query_as(
        "SELECT id, name, kind, root_path, link_root, smb_url FROM library WHERE name = $1",
    )
    .bind(name)
    .fetch_optional(pool)
    .await?
    .context("unknown library")
}

pub async fn command(pool: &PgPool, action: Command) -> Result<()> {
    match action {
        Command::Add {
            name,
            kind,
            root,
            link_root,
        } => {
            let (smb_url, root) = if let Some(input) = root.to_str().filter(|s| smb::is_url(s)) {
                ensure!(
                    link_root.is_none(),
                    "SMB libraries do not allow --link-root"
                );
                let (url, path) = smb::registration(input.to_owned()).await?;
                (Some(url), path)
            } else {
                (None, directory(root)?)
            };
            let link_root = link_root.map(directory).transpose()?;
            sqlx::query(
                "INSERT INTO library(name,kind,root_path,link_root,smb_url) VALUES ($1,$2,$3,$4,$5)
                         ON CONFLICT DO NOTHING",
            )
            .bind(&name)
            .bind(kind)
            .bind(&root)
            .bind(&link_root)
            .bind(&smb_url)
            .execute(pool)
            .await?;
            let saved = get(pool, &name)
                .await
                .context("directory already registered under another name")?;
            ensure!(
                saved.kind == kind
                    && saved.root_path == root
                    && saved.link_root == link_root
                    && saved.smb_url == smb_url,
                "library name already registered with different settings"
            );
            crate::cli::json(&saved.id)
        }
        Command::ExportSidecar { name, item, write } => {
            let library = get(pool, &name).await?;
            sidecar::export_movie(pool, library.id, item, write).await
        }
        Command::SmbCheck { root } => {
            let (url, path) = smb::registration(root).await?;
            crate::cli::json(&serde_json::json!({"smb_url":url,"root_path":path}))
        }
        Command::Configure {
            name,
            watch,
            scheduled,
            enrich,
            refresh_metadata,
            upstream,
        } => {
            let result=sqlx::query("UPDATE library SET watch=coalesce($2,watch),scheduled=coalesce($3,scheduled),
                enrich=coalesce($4,enrich),upstream=coalesce($5,upstream),refresh_metadata=coalesce($6,refresh_metadata),indexed=false
                WHERE name=$1 AND (smb_url IS NULL OR $2 IS DISTINCT FROM true)")
                .bind(&name).bind(watch).bind(scheduled).bind(enrich).bind(upstream).bind(refresh_metadata).execute(pool).await?;
            if result.rows_affected() == 0 {
                let library = get(pool, &name).await?;
                ensure!(
                    library.smb_url.is_none(),
                    "use scheduled scans for SMB libraries"
                );
                anyhow::bail!("library settings changed concurrently; retry the command");
            }
            Ok(())
        }
        Command::Markers { name } => {
            let library = get(pool, &name).await?;
            ensure!(
                matches!(library.kind, Kind::Tv | Kind::Anime),
                "expected TV or anime"
            );
            let mut tx = pool.begin().await?;
            let job_id = markers::queue(pool, &mut tx, library.id).await?;
            tx.commit().await?;
            crate::cli::json(&serde_json::json!({"job_id":job_id}))
        }
        Command::Items { name } => {
            let library = get(pool, &name).await?;
            let rows: Vec<Value> = sqlx::query_scalar(
                "SELECT to_jsonb(i)-'key' FROM media_item i
                WHERE library_id=$1 AND available ORDER BY kind,title,id",
            )
            .bind(library.id)
            .fetch_all(pool)
            .await?;
            crate::cli::json(&rows)
        }
        Command::List => {
            let rows: Vec<Value> =
                sqlx::query_scalar("SELECT to_jsonb(l) FROM library l ORDER BY name")
                    .fetch_all(pool)
                    .await?;
            crate::cli::json(&rows)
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
            };
            if queue {
                let id = enqueue(&Client::builder(pool.clone()).build()?, job).await?;
                crate::cli::json(&serde_json::json!({"job_id":id}))
            } else {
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
        } => {
            let library = get(pool, &name).await?;
            let rows: Vec<Value> = sqlx::query_scalar(
                "SELECT (to_jsonb(f) - 'stamp' - 'revision') || jsonb_build_object('entry', to_jsonb(e) - 'file_id', 'probe', f.probe - '_scan_generation')
                 FROM library_file f LEFT JOIN library_entry e ON e.file_id = f.id
                 WHERE f.library_id = $1 AND NOT retired AND ($2 OR f.missing_since IS NULL)
                 AND (NOT $3 OR f.issue IS NOT NULL OR f.probe ? 'error') ORDER BY f.path"
            ).bind(library.id).bind(missing).bind(review).fetch_all(pool).await?;
            crate::cli::json(&rows)
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "library_scan")]
pub struct Scan {
    id: Uuid,
    reprobe: bool,
    #[serde(default)]
    verify: bool,
    allow_empty: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    probe_limit: Option<usize>,
}

pub struct Scanner(pub PgPool);

pub async fn request(
    pool: &PgPool,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    reprobe: bool,
    verify: bool,
) -> Result<i64> {
    let job = Scan {
        id,
        reprobe,
        verify,
        allow_empty: false,
        probe_limit: None,
    };
    let client = Client::builder(pool.clone()).build()?;
    Ok(client.insert(job).opts(options()).tx(tx).await?.id())
}

async fn enqueue(jobs: &Client, job: Scan) -> Result<i64> {
    Ok(jobs.insert(job).opts(options()).await?.id())
}

fn options() -> InsertOpts {
    InsertOpts::default()
        .with_queue("library")
        .with_unique(UniqueOpts::new().with_by_args(true).with_by_state([
            JobState::Available,
            JobState::Pending,
            JobState::Scheduled,
            JobState::Retryable,
            JobState::Running,
        ]))
        .with_max_attempts(1)
}

pub async fn scheduled(pool: &PgPool) -> Result<i64> {
    let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM library WHERE scheduled ORDER BY id")
        .fetch_all(pool)
        .await?;
    let jobs = Client::builder(pool.clone()).build()?;
    for &id in &ids {
        enqueue(
            &jobs,
            Scan {
                id,
                reprobe: false,
                verify: false,
                allow_empty: false,
                probe_limit: None,
            },
        )
        .await?;
    }
    Ok(ids.len() as i64)
}

impl Worker<Scan> for Scanner {
    type Error = anyhow::Error;

    fn timeout(&self, _: &Job<Scan>) -> WorkerTimeout {
        WorkerTimeout::After(Duration::from_secs(6 * 3600))
    }

    async fn work(&self, ctx: WorkContext, job: Job<Scan>) -> Result<WorkOutcome> {
        let args = &job.args;
        let run = match scan::run(
            &self.0,
            args,
            Some((job.id(), ctx.cancellation_token())),
            None,
        )
        .await
        {
            Err(error) if error.is::<scan::Busy>() => {
                return Ok(WorkOutcome::Snooze(Duration::from_secs(3)));
            }
            result => result?,
        };
        let Some(report) = run else {
            return Ok(WorkOutcome::Cancel);
        };
        tracing::info!(job_id = job.id(), ?report, "library scan complete");
        Ok(WorkOutcome::Complete)
    }
}

/// Rebuild the hierarchy from the last complete local scan. Serialize with
/// scanners and administrative relocations without opening the remote share.
pub async fn reindex(pool: &PgPool, name: &str) -> Result<()> {
    let library = get(pool, name).await?;
    let lock = scan_lock(library.id);
    let mut conn = lock
        .try_acquire(pool.acquire().await?)
        .await?
        .left()
        .context("library already scanning")?;
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let scanned: bool = sqlx::query_scalar(
        "SELECT scanned_at IS NOT NULL FROM library WHERE id=$1 AND name=$2 FOR UPDATE",
    )
    .bind(library.id)
    .bind(name)
    .fetch_one(&mut *tx)
    .await?;
    ensure!(scanned, "scan the library before rebuilding the catalog");
    catalog::publish(&mut tx, &library, true).await?;
    tx.commit().await?;
    Ok(())
}
