pub mod actions;
pub mod assigned;
mod books;
pub mod catalog;
pub mod deferred;
pub mod extras;
pub use heya_server_media::library::inventory;
pub mod markers;
pub mod music_collections;
pub mod numbering;
pub mod parse;
pub use heya_server_media::library::probe;
pub mod progress;
pub mod scan;
pub mod scan_summary;
pub use scan::{
    Confirmation, Refused, Unread, confirm as confirm_held, held as held_files,
    unread as unread_paths,
};
pub use scan_summary::SummaryCounts;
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
pub use remove::{PurgeLibrary, remove};
#[cfg(unix)]
mod save;
#[cfg(unix)]
pub mod trash;
#[cfg(unix)]
pub use save::{look_again, look_again_at_file};
#[cfg(not(unix))]
pub async fn look_again_at_file(_: &sqlx::PgPool, _: uuid::Uuid) -> sqlx::Result<()> {
    Ok(())
}
#[cfg(not(unix))]
pub async fn look_again(_: &mut sqlx::PgConnection, _: uuid::Uuid) -> sqlx::Result<()> {
    Ok(())
}
pub mod sidecar;
pub use heya_server_media::library::volume;
pub mod watch;

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use riverqueue::{Client, InsertOpts, JobArgs, JobState, UniqueOpts};
use serde::{Deserialize, Serialize};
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
    pub fn changes_credentials(&self) -> bool {
        self.smb_credentials_stdin || self.guest
    }

    pub async fn prepare(self) -> Result<volume::paths::Prepared> {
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

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "library_scan")]
pub struct Scan {
    pub id: Uuid,
    pub reprobe: bool,
    #[serde(default)]
    pub verify: bool,
    pub allow_empty: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_limit: Option<usize>,
    /// Only these top folders, each with the library folder that it is in.
    /// Empty for all. A local library is always read whole.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<(Uuid, String)>,
}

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
    pub fn of_folders(id: Uuid, folders: Vec<(Uuid, String)>) -> Self {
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

pub async fn enqueue(jobs: &Client, job: Scan) -> Result<i64> {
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
