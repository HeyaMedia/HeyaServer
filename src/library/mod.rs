pub mod actions;
pub mod assigned;
mod books;
mod bootstrap;
mod catalog;
pub mod deferred;
pub mod extras;
pub use heya_server_media::library::inventory;
pub mod markers;
pub mod music_collections;
pub mod numbering;
mod parse;
pub use heya_server_media::library::probe;
pub mod progress;
mod scan;
mod scan_summary;
pub use scan::{
    Confirmation, Refused, Unread, confirm as confirm_held, held as held_files,
    unread as unread_paths,
};
pub use scan_summary::SummaryCounts;
mod places;
pub mod short_songs;
pub mod title_streams;
pub mod trickplay;
pub mod unused;
pub use catalog::{
    Artists, Credited, Performed, Performer, absolute_only, alike, arrange, artist_key,
    credited_songs, is_joint, join_artist_entries, join_songs, mend_album_artists, perform, pieces,
    place_episodes, retry_aired, tidy_artists, tidy_credit_names, tidy_credits,
};
mod joint_split;
pub mod missing;
pub use joint_split::{republish_albums, republish_artist, split_credit_again, split_joint_artist};

pub use heya_server_media::library::{lock_inventory, lock_live, scan_lock};
mod remove;
pub use remove::{Remover, remove};
#[cfg(unix)]
mod nfo;
#[cfg(unix)]
mod save;
#[cfg(unix)]
pub mod trash;
#[cfg(unix)]
pub use save::{Saver, look_again, look_again_at_file, maintain as maintain_saved};
#[cfg(not(unix))]
pub async fn maintain_saved(_: &sqlx::PgPool) -> anyhow::Result<()> {
    std::future::pending().await
}
#[cfg(not(unix))]
pub async fn look_again_at_file(_: &sqlx::PgPool, _: uuid::Uuid) -> sqlx::Result<()> {
    Ok(())
}
#[cfg(not(unix))]
pub async fn look_again(_: &mut sqlx::PgConnection, _: uuid::Uuid) -> sqlx::Result<()> {
    Ok(())
}
mod sidecar;
pub use heya_server_media::library::volume;
pub mod watch;

use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use riverqueue::{
    Client, InsertOpts, Job, JobArgs, JobState, UniqueOpts, WorkContext, WorkOutcome, Worker,
    WorkerTimeout,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

pub use heya_server_media::library::Kind;

#[derive(Clone, Serialize, sqlx::FromRow)]
pub struct Library {
    pub id: Uuid,
    pub name: String,
    pub kind: Kind,
}

pub async fn audit(
    conn: &mut sqlx::PgConnection,
    actor: Option<Uuid>,
    action: &str,
    object: &str,
    id: impl std::fmt::Display,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO audit_log(account_id,action,object_type,object_key) VALUES($1,$2,$3,$4)",
    )
    .bind(actor)
    .bind(action)
    .bind(object)
    .bind(id.to_string())
    .execute(conn)
    .await?;
    Ok(())
}

pub fn valid_name(name: &str) -> bool {
    name.trim() == name
        && (1..=160).contains(&name.chars().count())
        && !name.chars().any(char::is_control)
}

#[derive(clap::Args)]
pub struct PathArguments {
    /// Local directory or smb://HOST[:PORT]/SHARE[/PATH].
    root: PathBuf,
    /// Read the SMB username and password from separate lines on standard input.
    #[arg(long, conflicts_with = "guest")]
    smb_credentials_stdin: bool,
    /// Connect as guest and clear any saved credentials on this path.
    #[arg(long)]
    guest: bool,
}

impl PathArguments {
    async fn prepare(self) -> Result<volume::paths::Prepared> {
        use std::io::{self, BufRead, IsTerminal};
        use volume::paths::Input;

        let input = match self.root.to_str().filter(|value| crate::smb::is_url(value)) {
            Some(url) => {
                let location = crate::smb::Location::parse(url)?;
                let (username, password) = if self.smb_credentials_stdin {
                    let (username, password) = if io::stdin().is_terminal() {
                        (
                            rpassword::prompt_password("SMB username: ")?,
                            rpassword::prompt_password("SMB password: ")?,
                        )
                    } else {
                        let stdin = io::stdin();
                        let mut lines = stdin.lock().lines();
                        (
                            lines.next().context("missing SMB username")??,
                            lines.next().context("missing SMB password")??,
                        )
                    };
                    (
                        Some(crate::smb::Password::new(username)),
                        Some(crate::smb::Password::new(password)),
                    )
                } else {
                    (None, None)
                };
                Input::Smb {
                    path: location.path,
                    host: location.host,
                    port: Some(location.port),
                    share: location.share,
                    username,
                    password,
                    guest: self.guest,
                    local_path: None,
                }
            }
            None => {
                ensure!(
                    !self.guest && !self.smb_credentials_stdin,
                    "credentials require an SMB path"
                );
                Input::Local { path: self.root }
            }
        };
        input.prepare().await
    }
}

#[derive(Subcommand)]
pub enum Command {
    /// Register a library with its first local or SMB directory.
    Add {
        name: String,
        kind: Kind,
        #[command(flatten)]
        path: PathArguments,
        /// Allow file symlinks to targets under this additional directory.
        #[arg(long)]
        link_root: Option<PathBuf>,
    },
    /// Split the credits that name several people, and give a name its person.
    CreditNames {
        /// Write the changes. Without it, only count them.
        #[arg(long)]
        apply: bool,
    },
    /// Put video files at the episodes that a list from standard input names.
    ///
    /// Each line has the file ID, the season, the episodes with commas between
    /// them and, for an episode in several files, the part. Tabs separate them.
    PlaceEpisodes {
        /// Write the changes. Without it, only show them.
        #[arg(long)]
        apply: bool,
        /// Take back the latest move of the seasons that these files came from.
        #[arg(long)]
        undo: bool,
    },
    /// Give the artist credits of merged records the record that is kept.
    MergedArtists {
        /// Write the changes. Without it, only count them.
        #[arg(long)]
        apply: bool,
    },
    /// List albums without an album artist tag that belong to their folder.
    AlbumArtists {
        /// Move the songs. Without it, only list the albums.
        #[arg(long)]
        apply: bool,
    },
    /// Replace Discogs covers where a picture that looks like them is better.
    Covers {
        /// Write the changes. Without it, only list them.
        #[arg(long)]
        apply: bool,
        /// Known Cover Art Archive fronts, as `album<tab>address` lines.
        #[arg(long)]
        fronts: Option<PathBuf>,
        /// Judge only these albums, one ID a line.
        #[arg(long)]
        only: Option<std::path::PathBuf>,
    },
    /// List the paths in a library.
    Paths { name: String },
    /// Add a local or SMB path to a library.
    AddPath {
        name: String,
        #[command(flatten)]
        path: PathArguments,
    },
    /// Update a library path or rotate its credentials. Only empty paths can move.
    ReplacePath {
        name: String,
        path_id: Uuid,
        #[command(flatten)]
        path: PathArguments,
    },
    /// Remove an empty path from a library with more than one path.
    RemovePath { name: String, path_id: Uuid },
    /// List the details and pictures that Heya would write beside the media of one title,
    /// or count them for the whole library.
    SaveBeside {
        name: String,
        /// A movie, series, season, album or artist.
        item: Option<Uuid>,
        /// Write the files of the title. Without it, nothing is changed.
        #[arg(long, requires = "item")]
        write: bool,
    },
    /// Show registered libraries and the last successful scan for each.
    List,
    /// Show the latest scan of each library.
    ScanStatus,
    /// Cancel the waiting and running scans of one library.
    ScanStop { name: String },
    /// List or confirm the files that a scan did not find and did not mark.
    Missing {
        #[command(subcommand)]
        action: Missing,
    },
    /// Hide a library, revoke access and queue removal of its index. Media files stay on disk.
    Remove {
        name: String,
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Configure scheduled scans and metadata lookups for this library.
    Configure {
        name: String,
        #[arg(long, action=clap::ArgAction::Set)]
        scheduled: Option<bool>,
        #[arg(long, action=clap::ArgAction::Set)]
        enrich: Option<bool>,
        /// Recheck saved metadata every 30, 60 or 90 days. Use 0 to turn off periodic checks.
        #[arg(long)]
        metadata_refresh_days: Option<i32>,
        /// Language of titles, descriptions and artwork, such as de-DE. Use `default` for the server's.
        #[arg(long)]
        metadata_language: Option<String>,
    },
    /// Prepare a batch through River, or one file or artwork item immediately.
    Prepare {
        name: String,
        #[command(flatten)]
        options: crate::jobs::media::Options,
    },
    /// Queue local opening and credit detection for one TV, anime or movie library.
    Markers {
        name: String,
        /// Read one movie file now instead of queueing the library.
        #[arg(long)]
        file: Option<Uuid>,
    },
    /// Show grouped local items and their IDs.
    Items {
        name: String,
        #[arg(long)]
        after: Option<Uuid>,
        #[arg(long, default_value_t = 250, value_parser = clap::value_parser!(i64).range(1..=1000))]
        limit: i64,
    },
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
        /// Resume a network library inventory in batches of this many top-level entries.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=10_000), conflicts_with_all = ["queue", "reprobe", "verify", "allow_empty"])]
        batch_size: Option<u32>,
        /// Discard the saved inventory checkpoint after confirming the registered root.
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
        #[arg(long)]
        after: Option<Uuid>,
        #[arg(long, default_value_t = 250, value_parser = clap::value_parser!(i64).range(1..=1000))]
        limit: i64,
    },
}

#[derive(clap::Subcommand)]
pub enum Missing {
    /// Show the count, the folders and the files. No file is marked.
    List {
        name: String,
        #[arg(long, default_value_t = 250, value_parser = clap::value_parser!(i64).range(1..=1000))]
        limit: i64,
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(i64).range(0..))]
        offset: i64,
    },
    /// Look at the storage again and mark the files that are still not there.
    Confirm {
        name: String,
        /// The count that `missing list` shows.
        count: i64,
        /// The `as_of` time that `missing list` shows. Files held later stay.
        #[arg(long)]
        as_of: crate::Timestamp,
    },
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

pub async fn create(
    conn: &mut sqlx::PgConnection,
    name: &str,
    kind: Kind,
    paths: Vec<volume::paths::Prepared>,
) -> Result<Uuid> {
    ensure!(valid_name(name), "invalid library name");
    ensure!(!paths.is_empty(), "a library needs at least one path");
    let id = sqlx::query_scalar("INSERT INTO libraries(name,kind) VALUES($1,$2) RETURNING id")
        .bind(name)
        .bind(kind)
        .fetch_one(&mut *conn)
        .await?;
    // Metadata lookups are on unless an administrator turns them off.
    sqlx::query(
        "INSERT INTO libraries_config(library_id,key,value) VALUES($1,'metadata_lookups','true')
         ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .execute(&mut *conn)
    .await?;
    let folders = volume::paths::folders(conn, &paths).await?;
    for path in paths {
        volume::paths::add_read(conn, id, path, &folders).await?;
    }
    crate::rights::grant_new_library(conn, id).await?;
    Ok(id)
}

pub async fn command(pool: &PgPool, action: Command) -> Result<()> {
    use volume::paths;

    match action {
        Command::CreditNames { apply } => tidy_credit_names(pool, apply).await,
        Command::PlaceEpisodes { apply, undo: true } => {
            places::undo(pool, std::io::stdin(), apply).await
        }
        Command::PlaceEpisodes { apply, undo: _ } => {
            places::run(pool, std::io::stdin(), apply).await
        }
        Command::MergedArtists { apply } => crate::metadata::merged_artists(pool, apply).await,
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
            let credentials_changed = path.smb_credentials_stdin || path.guest;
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
            let job_id = markers::queue(pool, &mut tx, library.id).await?;
            tx.commit().await?;
            crate::cli::json(&serde_json::json!({"job_id":job_id}))
        }
        Command::Items { name, after, limit } => {
            let library = get(pool, &name).await?;
            let rows: Vec<Value> = sqlx::query_scalar(
                "SELECT to_jsonb(e)-'entity_key' || jsonb_build_object('ids',coalesce((
                     SELECT jsonb_object_agg(d.key,d.value) FROM entities_details d
                     WHERE d.entity_id=e.id AND d.key IN ('tmdb','imdb','tvdb','tvmaze','anidb',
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
                    SELECT finished_at FROM task_runs r WHERE r.library_id=l.id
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

/// The language of a library without a choice of its own.
pub const DEFAULT_LANGUAGE: &str = "en-US";

/// Store a metadata language, or return to the default with `default` or an
/// empty value. A change asks for the library's matched items again.
async fn set_language(conn: &mut sqlx::PgConnection, id: Uuid, value: &str) -> Result<()> {
    let chosen = match value {
        "" | "default" => None,
        value => {
            Some(heya_metadata_client::api::locale(Some(value)).context("unsupported language")?)
        }
    };
    let old: Option<String> = sqlx::query_scalar(
        "SELECT value FROM libraries_config
         WHERE library_id=$1 AND library_path_id IS NULL AND key='metadata_language'",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(language) = chosen {
        volume::paths::set(conn, id, None, "metadata_language", language).await?;
    } else {
        sqlx::query(
            "DELETE FROM libraries_config
             WHERE library_id=$1 AND library_path_id IS NULL AND key='metadata_language'",
        )
        .bind(id)
        .execute(&mut *conn)
        .await?;
    }
    let language = chosen.unwrap_or(DEFAULT_LANGUAGE);
    if old.as_deref().unwrap_or(DEFAULT_LANGUAGE) != language {
        crate::metadata::relanguage(conn, id, language).await?;
    }
    Ok(())
}

pub async fn configure(
    conn: &mut sqlx::PgConnection,
    id: Uuid,
    scheduled: Option<bool>,
    enrich: Option<bool>,
    metadata_refresh_days: Option<i32>,
    metadata_language: Option<&str>,
) -> Result<()> {
    if let Some(language) = metadata_language {
        set_language(conn, id, language).await?;
    }
    if let Some(days) = metadata_refresh_days {
        anyhow::ensure!(matches!(days, 0 | 30 | 60 | 90), "use 0, 30, 60 or 90 days");
        if days > 0 {
            // The scheduler ships paused. Start it on the first library opt-in.
            // Subsequent edits must respect a deliberate pause in Schedules.
            sqlx::query(
                "UPDATE config SET value='true',updated_at=clock_timestamp()
                 WHERE account_id IS NULL AND key='metadata_enabled' AND value='false'
                   AND NOT EXISTS (SELECT FROM libraries_config c JOIN libraries l ON l.id=c.library_id
                       WHERE c.library_path_id IS NULL AND c.key='metadata_refresh_days'
                         AND c.value IN ('30','60','90') AND l.removed_at IS NULL)",
            )
            .execute(&mut *conn)
            .await?;
        }
        volume::paths::set(conn, id, None, "metadata_refresh_days", &days.to_string()).await?;
    }
    for (name, value) in [("scheduled_scans", scheduled), ("metadata_lookups", enrich)] {
        if let Some(value) = value {
            volume::paths::set(conn, id, None, name, if value { "true" } else { "false" }).await?;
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
    /// Only these top folders, each with the library folder that it is in.
    /// Empty for all. A local library is always read whole.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    folders: Vec<(Uuid, String)>,
}

pub struct Scanner(pub PgPool);

pub async fn request(
    pool: &PgPool,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    reprobe: bool,
    verify: bool,
) -> Result<i64> {
    request_job(pool, tx, Scan::asked(id, reprobe, verify)).await
}

impl Scan {
    /// A scan with nothing but what may be asked through the API.
    pub fn asked(id: Uuid, reprobe: bool, verify: bool) -> Self {
        Self {
            id,
            reprobe,
            verify,
            allow_empty: false,
            probe_limit: None,
            folders: Vec::new(),
        }
    }

    /// The folders where the watcher saw a change.
    fn of_folders(id: Uuid, folders: Vec<(Uuid, String)>) -> Self {
        Self {
            folders,
            ..Self::asked(id, false, false)
        }
    }
}

async fn request_job(
    pool: &PgPool,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job: Scan,
) -> Result<i64> {
    sqlx::query("SELECT id FROM libraries WHERE id=$1 AND removed_at IS NULL FOR SHARE")
        .bind(job.id)
        .fetch_one(&mut **tx)
        .await?;
    let client = Client::builder(pool.clone()).build()?;
    let id = client.insert(job).opts(options()).tx(&mut *tx).await?.id();
    crate::scheduler::window::request(&mut **tx, id).await?;
    Ok(id)
}

async fn enqueue(jobs: &Client, job: Scan) -> Result<i64> {
    Ok(jobs.insert(job).opts(options()).await?.id())
}

fn options() -> InsertOpts {
    InsertOpts::default()
        .with_queue("library")
        // A scan that a person asks for takes priority 1.
        .with_priority(2)
        .with_unique(UniqueOpts::new().with_by_args(true).with_by_state([
            JobState::Available,
            JobState::Pending,
            JobState::Scheduled,
            JobState::Retryable,
            JobState::Running,
        ]))
        // Leave room for River to rescue a crashed worker or retry a database
        // error. A long scan meets several of them.
        .with_max_attempts(25)
}

pub async fn scheduled(pool: &PgPool, requested: bool) -> Result<i64> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT l.id FROM libraries l JOIN libraries_config c ON c.library_id=l.id
         WHERE l.removed_at IS NULL AND c.library_path_id IS NULL
           AND c.key='scheduled_scans' AND c.value='true' ORDER BY l.id",
    )
    .fetch_all(pool)
    .await?;
    let jobs = Client::builder(pool.clone()).build()?;
    for &id in &ids {
        let job = enqueue(&jobs, Scan::asked(id, false, false)).await?;
        if requested {
            crate::scheduler::window::request(pool, job).await?;
        }
    }
    Ok(ids.len() as i64)
}

// Boxing anyhow for River erases the top-level error's concrete type. Keep
// WorkCancelled in the source chain so shutdown doesn't use a retry attempt.
pub fn interrupted() -> anyhow::Error {
    anyhow::Error::new(riverqueue::WorkCancelled).context("library work interrupted")
}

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
                tracing::warn!(library_id=%args.id, job_id=job.id(), "library storage is away, the scan continues later");
                return Ok(WorkOutcome::Snooze(Duration::from_secs(600)));
            }
            Err(error) if !error.is::<sqlx::Error>() => {
                // A failed identity check or invalid configuration needs attention.
                // Repeating the same walk cannot fix it.
                tracing::warn!(library_id=%args.id, job_id=job.id(), "library scan stopped, see scan history");
                return Ok(WorkOutcome::Discard);
            }
            result => result?,
        };
        let Some(report) = run else {
            if away && !ctx.cancellation_token().is_cancelled() {
                tracing::warn!(library_id=%args.id, job_id=job.id(), "the disks of the library do not answer, the scan continues later");
                return Ok(WorkOutcome::Snooze(Duration::from_secs(600)));
            }
            // River distinguishes remote cancellation from a worker shutdown
            // when the worker reports a cooperative interruption.
            if ctx.cancellation_token().is_cancelled() {
                return Err(interrupted());
            }
            return Ok(WorkOutcome::Cancel);
        };
        tracing::info!(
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

#[cfg(test)]
mod volume_tests {
    use crate::library::{
        self,
        volume::{Volume, paths::*},
    };
    use anyhow::Result;
    use std::path::Path;
    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn a_folder_comes_into_one_library_only() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("folder_test").await;
        crate::db::migrate(&pool).await?;
        let root = tempfile::tempdir()?;
        std::fs::create_dir_all(root.path().join("music/live"))?;
        std::fs::create_dir_all(root.path().join("other"))?;
        let local = async |name: &str| {
            Input::Local {
                path: root.path().join(name),
            }
            .prepare()
            .await
        };
        let mut conn = pool.acquire().await?;
        let kind = library::Kind::Music;
        let first = library::create(&mut conn, "first", kind, vec![local("music").await?]).await?;
        let second =
            library::create(&mut conn, "second", kind, vec![local("other").await?]).await?;

        for name in ["music", "music/live", ""] {
            let refused = add(&mut conn, second, local(name).await?)
                .await
                .unwrap_err();
            let used = refused.downcast::<FolderInUse>().expect("folder in use");
            assert_eq!(used.library, "first", "{name}");
        }
        assert!(shared(&mut conn).await?.is_empty());

        // A folder that two libraries share from before stays as it is.
        sqlx::query("INSERT INTO library_paths(library_id,path) SELECT $1,path FROM library_paths WHERE library_id=$2")
            .bind(second)
            .bind(first)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "INSERT INTO libraries_config(library_id,library_path_id,key,value)
             SELECT library_id,id,'share_type','file' FROM library_paths p
             WHERE NOT EXISTS (SELECT FROM libraries_config c WHERE c.library_path_id=p.id)",
        )
        .execute(&mut *conn)
        .await?;
        let told = shared(&mut conn).await?;
        assert_eq!(told[&first], ["second"]);
        assert_eq!(told[&second], ["first"]);
        let path = list(&mut *conn, first).await?[0].id;
        replace(&mut conn, first, path, local("music").await?).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs FFmpeg"]
    async fn the_ends_of_a_song_are_read_from_a_share() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        // The first two are read whole at once, the last one by its two ends.
        for (name, seconds) in [("a.mp3", 40), ("short.m4a", 136), ("long.m4a", 180)] {
            let mut ffmpeg = std::process::Command::new("ffmpeg");
            ffmpeg.args(["-v", "error", "-f", "lavfi", "-i"]);
            ffmpeg.arg(format!("sine=frequency=440:duration={seconds},volume=4"));
            let path = root.join(name);
            assert!(ffmpeg.arg(&path).status().unwrap().success());
            let volume = Volume::fixture(&root);
            let stat = volume.stat(Path::new(name)).await.unwrap();
            let stamp = volume.stamp(&root.join(name), &stat);
            let file = volume.checked(Path::new(name), &stamp).await.unwrap();
            let input = file.input().await.unwrap();
            let container = if name == "a.mp3" {
                "mp3"
            } else {
                "mov,mp4,m4a"
            };
            let found = crate::sonic::ends::read(&input, Some(seconds * 1000), Some(container));
            let found = found.await.unwrap().expect("the edges of the song");
            let (_, end) = found.edges.sound_ms.unwrap();
            assert!(
                (i64::from(end) - seconds * 1000).abs() < 300,
                "{name} {end}"
            );
        }
    }
}
