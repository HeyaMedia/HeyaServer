//! Registration and updates of mixed local and SMB paths.
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures_util::future::join_all;
use heya_files::mirror::Refused;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgExecutor};
use uuid::Uuid;

use crate::{
    http::say::Say,
    keys::{Key, Scope},
    library,
    smb::{self, Location, Password},
};

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "LibraryPathInput")]
#[serde(tag = "storage", rename_all = "lowercase", deny_unknown_fields)]
pub(crate) enum Input {
    Local {
        path: PathBuf,
    },
    Smb {
        /// Directory within the share. Use an empty string for the share root.
        path: String,
        host: String,
        port: Option<u16>,
        share: String,
        #[schemars(with = "Option<String>")]
        username: Option<Password>,
        #[schemars(with = "Option<String>")]
        password: Option<Password>,
        /// Clear a stored credential and connect as guest.
        #[serde(default)]
        guest: bool,
        /// Where this computer also reaches the folder. Files are read there
        /// when it proves to be the same folder. Omit to keep the saved one,
        /// give an empty string to read the share again.
        local_path: Option<String>,
    },
}

pub(crate) enum Prepared {
    Local {
        path: String,
    },
    Smb {
        location: Location,
        credentials: Credentials,
        /// `None` keeps the saved one and an empty string removes it.
        local_path: Option<String>,
    },
}

pub(crate) enum Credentials {
    Keep,
    Guest,
    Replace {
        username: Password,
        password: Password,
    },
}

impl Input {
    /// Callers enforce any additional local path permissions before saving.
    pub(crate) async fn prepare(self) -> Result<Prepared> {
        match self {
            Self::Local { path } => {
                let path = tokio::fs::canonicalize(path)
                    .await
                    .context("open library directory")?;
                ensure!(
                    tokio::fs::metadata(&path).await?.is_dir(),
                    "expected a directory"
                );
                Ok(Prepared::Local {
                    path: path
                        .into_os_string()
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("directory is not UTF-8"))?,
                })
            }
            Self::Smb {
                path,
                host,
                port,
                share,
                username,
                password,
                guest,
                local_path,
            } => {
                let location = Location::new(&host, port.unwrap_or(445), &share, &path)?;
                let credentials = match (username, password, guest) {
                    (None, None, false) => Credentials::Keep,
                    (None, None, true) => Credentials::Guest,
                    (Some(username), Some(password), false)
                        if (1..=256).contains(&username.len())
                            && password.len() <= 1024
                            && !username.contains_nul()
                            && !password.contains_nul() =>
                    {
                        Credentials::Replace { username, password }
                    }
                    _ => anyhow::bail!("provide both SMB username and password, or select guest"),
                };
                // A folder that is not mounted now is allowed: it is proven
                // whenever it is used.
                ensure!(
                    local_path.as_deref().is_none_or(|path| path.is_empty()
                        || path.len() <= 4096 && std::path::Path::new(path).is_absolute()),
                    "give the local folder as an absolute path"
                );
                Ok(Prepared::Smb {
                    location,
                    credentials,
                    local_path,
                })
            }
        }
    }
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "LibraryPath")]
pub(crate) struct Registered {
    pub(crate) id: Uuid,
    #[schemars(extend("enum" = ["local", "smb"]))]
    pub(crate) storage: String,
    /// An absolute local directory or a share-relative SMB directory.
    pub(crate) path: String,
    pub(crate) host: Option<String>,
    pub(crate) port: Option<u16>,
    pub(crate) share: Option<String>,
    pub(crate) has_credentials: bool,
    /// Where this computer also reaches a folder of a share.
    pub(crate) local_path: Option<String>,
    /// Whether that local folder is read, and why. Null without one.
    pub(crate) local: Option<LocalSide>,
}

/// Why a local folder is not used, for other languages.
pub(crate) fn refusal(reason: Refused) -> Say {
    match reason {
        Refused::Folder => Say::plain("folder_unreadable"),
        Refused::File => Say::plain("file_unreadable"),
        Refused::Silent => Say::plain("folder_silent"),
        Refused::Differs {
            saved,
            same,
            different,
        } => Say::one("files_differ", "saved", saved as i64)
            .with("same", same as i64)
            .with("different", different as i64),
    }
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "LibraryPathLocal")]
pub(crate) struct LocalSide {
    /// Files are read from the local folder. Otherwise from the share.
    pub(crate) in_use: bool,
    pub(crate) checked_at: crate::Timestamp,
    /// The saved files that agreed, when it is in use.
    pub(crate) files: Option<u64>,
    /// Why it is not the same folder.
    pub(crate) reason: Option<String>,
    /// What `reason` says, for other languages.
    pub(crate) reason_say: Option<Say>,
}

// PostgreSQL has no unsigned 16-bit integer. Decode the port as int4 then
// convert at the boundary, with the same range validation used for writes.
#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    storage: String,
    path: String,
    host: Option<String>,
    port: Option<i32>,
    share: Option<String>,
    has_credentials: bool,
    local_path: Option<String>,
}

pub(crate) async fn list(db: impl PgExecutor<'_>, library_id: Uuid) -> Result<Vec<Registered>> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT p.id,p.path,p.local_path,
                CASE max(c.value) FILTER (WHERE c.key='share_type') WHEN 'file' THEN 'local' ELSE 'smb' END storage,
                max(c.value) FILTER (WHERE c.key='smb_host') host,
                (max(c.value) FILTER (WHERE c.key='smb_port'))::int port,
                max(c.value) FILTER (WHERE c.key='smb_share') share,
                coalesce(bool_or(c.key='smb_credential'),false) has_credentials
         FROM library_paths p JOIN libraries l ON l.id=p.library_id
         LEFT JOIN libraries_config c ON c.library_id=p.library_id AND c.library_path_id=p.id
         WHERE p.library_id=$1 AND l.removed_at IS NULL GROUP BY p.id ORDER BY p.id",
    ).bind(library_id).fetch_all(db).await?;
    rows.into_iter()
        .map(|row| {
            Ok(Registered {
                id: row.id,
                storage: row.storage,
                path: row.path,
                host: row.host,
                port: row.port.map(u16::try_from).transpose()?,
                share: row.share,
                has_credentials: row.has_credentials,
                local_path: row.local_path,
                local: None,
            })
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Conflict {
    ScanActive,
    PathInUse,
    PathExists,
    LastPath,
}

impl Conflict {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::ScanActive => "scan_active",
            Self::PathInUse => "library_path_in_use",
            Self::PathExists => "library_path_exists",
            Self::LastPath => "library_last_path",
        }
    }
}

impl std::fmt::Display for Conflict {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::ScanActive => "library is scanning; retry after the scan ends",
            Self::PathInUse => "this path has indexed files or an unfinished scan; remove the library to discard its index",
            Self::PathExists => "this folder is already registered in the library",
            Self::LastPath => "add another path before removing the last path",
        })
    }
}

impl std::error::Error for Conflict {}

/// The folder, one above it or one below it, is in another library.
#[derive(Debug)]
pub(crate) struct FolderInUse {
    /// The other library.
    pub(crate) library: String,
}

impl std::fmt::Display for FolderInUse {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            out,
            "this folder is already in the library {:?}",
            self.library
        )
    }
}

impl std::error::Error for FolderInUse {}

/// Where a library reads files, as two libraries are compared. A folder of a
/// share is one place and the local folder that also reaches it is another.
#[derive(Clone, PartialEq)]
enum Place {
    Local(PathBuf),
    /// Shares take names without regard to case. A host named in two ways, or
    /// by name and by address, is not seen to be one.
    Share {
        server: (String, u16, String),
        folders: Vec<String>,
    },
}

impl Place {
    fn share(host: &str, port: u16, share: &str, path: &str) -> Self {
        Self::Share {
            server: (host.to_lowercase(), port, share.to_lowercase()),
            folders: path
                .split(['/', '\\'])
                .filter(|part| !part.is_empty())
                .map(str::to_lowercase)
                .collect(),
        }
    }

    fn named(path: &str) -> Self {
        Self::Local(Path::new(path).components().collect())
    }

    /// A folder with its links followed. One that cannot be read now, such as a
    /// share that is not mounted or does not answer, is taken as it is named.
    async fn local(path: &str) -> Self {
        let read = tokio::time::timeout(Duration::from_secs(2), tokio::fs::canonicalize(path));
        match read.await {
            Ok(Ok(resolved)) => Self::Local(resolved),
            _ => Self::named(path),
        }
    }

    /// Whether the two are one folder, or one of them lies in the other.
    fn overlaps(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Local(a), Self::Local(b)) => a.starts_with(b) || b.starts_with(a),
            (
                Self::Share { server, folders },
                Self::Share {
                    server: theirs,
                    folders: other,
                },
            ) => server == theirs && (folders.starts_with(other) || other.starts_with(folders)),
            _ => false,
        }
    }
}

/// The local folders of paths, read all at the same time, so that several that
/// do not answer take as long as one.
pub(crate) struct Folders(HashMap<String, Place>);

impl Folders {
    async fn read(wanted: BTreeSet<String>) -> Self {
        let read = wanted.into_iter().map(|path| async move {
            let place = Place::local(&path).await;
            (path, place)
        });
        Self(join_all(read).await.into_iter().collect())
    }

    /// One that was not read is taken as named, so that no disk is waited for.
    fn local(&self, path: &str) -> Place {
        self.0
            .get(path)
            .cloned()
            .unwrap_or_else(|| Place::named(path))
    }
}

/// The local folders that a registered path reads.
fn local_folders(path: &Registered) -> impl Iterator<Item = &str> {
    let folder = (path.storage != "smb").then_some(path.path.as_str());
    folder.into_iter().chain(path.local_path.as_deref())
}

/// The places of a registered path.
fn places(path: &Registered, folders: &Folders) -> Vec<Place> {
    let share = match (&path.host, path.port, &path.share) {
        (Some(host), Some(port), Some(share)) if path.storage == "smb" => {
            Some(Place::share(host, port, share, &path.path))
        }
        _ => None,
    };
    let local = local_folders(path).map(|path| folders.local(path));
    share.into_iter().chain(local).collect()
}

/// The places that a path would have once saved over `previous`.
fn places_after(path: &Prepared, previous: Option<&Registered>, folders: &Folders) -> Vec<Place> {
    match path {
        Prepared::Local { path } => vec![folders.local(path)],
        Prepared::Smb {
            location,
            local_path,
            ..
        } => {
            let mut places = vec![Place::share(
                &location.host,
                location.port,
                &location.share,
                &location.path,
            )];
            // As `save` does: none given keeps the saved one.
            let local = local_path
                .as_deref()
                .or_else(|| previous?.local_path.as_deref());
            if let Some(local) = local.filter(|local| !local.is_empty()) {
                places.push(folders.local(local));
            }
            places
        }
    }
}

/// Reads the folders that the check of these new paths compares. It comes before
/// the check's lock, which others wait for.
pub(crate) async fn folders(conn: &mut PgConnection, new: &[Prepared]) -> Result<Folders> {
    let mut wanted: BTreeSet<String> = new
        .iter()
        .filter_map(|path| match path {
            Prepared::Local { path } => Some(path),
            Prepared::Smb { local_path, .. } => local_path.as_ref(),
        })
        .filter(|path| !path.is_empty())
        .cloned()
        .collect();
    for (_, _, path) in every_path(conn).await? {
        wanted.extend(local_folders(&path).map(str::to_owned));
    }
    Ok(Folders::read(wanted).await)
}

/// The paths of every library that is not removed, with its ID and name.
async fn every_path(conn: &mut PgConnection) -> Result<Vec<(Uuid, String, Registered)>> {
    let libraries: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id,name FROM libraries WHERE removed_at IS NULL ORDER BY name,id")
            .fetch_all(&mut *conn)
            .await?;
    let mut every = Vec::new();
    for (id, name) in libraries {
        for path in list(&mut *conn, id).await? {
            every.push((id, name.clone(), path));
        }
    }
    Ok(every)
}

/// Refuses a path that brings a folder of another library into this one. What
/// this path already reached stays allowed, so that libraries that share a
/// folder from before can still be changed.
async fn check_folder(
    conn: &mut PgConnection,
    library_id: Uuid,
    path: &Prepared,
    previous: Option<&Registered>,
    folders: &Folders,
) -> Result<()> {
    // Two libraries added at once must see each other.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('library folders',0))")
        .execute(&mut *conn)
        .await?;
    let before = previous.map_or_else(Vec::new, |previous| places(previous, folders));
    let mut new = places_after(path, previous, folders);
    new.retain(|place| !before.contains(place));
    if new.is_empty() {
        return Ok(());
    }
    for (id, name, other) in every_path(conn).await? {
        if id == library_id {
            continue;
        }
        let theirs = places(&other, folders);
        if new.iter().any(|a| theirs.iter().any(|b| a.overlaps(b))) {
            return Err(FolderInUse { library: name }.into());
        }
    }
    Ok(())
}

/// For each library that shares a folder with others, their names.
pub(crate) async fn shared(conn: &mut PgConnection) -> Result<HashMap<Uuid, Vec<String>>> {
    let paths = every_path(conn).await?;
    let local = paths.iter().flat_map(|(_, _, path)| local_folders(path));
    let folders = Folders::read(local.map(str::to_owned).collect()).await;
    let every: Vec<_> = paths
        .into_iter()
        .map(|(id, name, path)| (id, name, places(&path, &folders)))
        .collect();
    let mut shared = HashMap::<Uuid, BTreeSet<&str>>::new();
    for (id, _, mine) in &every {
        for (other, name, theirs) in &every {
            if id != other && mine.iter().any(|a| theirs.iter().any(|b| a.overlaps(b))) {
                shared.entry(*id).or_default().insert(name);
            }
        }
    }
    Ok(shared
        .into_iter()
        .map(|(id, names)| (id, names.into_iter().map(str::to_owned).collect()))
        .collect())
}

#[cfg(test)]
mod folder_tests {
    use super::*;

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

    #[tokio::test]
    async fn folders_overlap_in_themselves_and_below() {
        let share = |path| Place::share("Nas", 445, "Storage", path);
        assert!(share("Music").overlaps(&share("music/Live")));
        assert!(share("").overlaps(&share("TV")));
        assert!(!share("TV/Anime").overlaps(&share("TV/Foreign")));
        assert!(!share("Music").overlaps(&share("Musicals")));
        assert!(!share("TV").overlaps(&Place::share("nas", 445, "other", "TV")));

        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("music/live")).unwrap();
        std::fs::create_dir_all(root.path().join("other")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.path().join("music"), root.path().join("link")).unwrap();
        let local = async |name: &str| Place::local(root.path().join(name).to_str().unwrap()).await;
        let music = local("music").await;
        assert!(music.overlaps(&local("music/live").await));
        #[cfg(unix)]
        assert!(music.overlaps(&local("link/live").await));
        assert!(!music.overlaps(&local("other").await));
        assert!(!music.overlaps(&share("music")));
    }
}

impl Prepared {
    pub(crate) async fn check_new(&self) -> Result<(), smb::Error> {
        let Self::Smb {
            location,
            credentials,
            ..
        } = self
        else {
            return Ok(());
        };
        let (username, password) = match credentials {
            Credentials::Replace { username, password } => {
                (Some(username.clone()), Some(password.clone()))
            }
            Credentials::Keep | Credentials::Guest => (None, None),
        };
        smb::directory(location, username, password).await
    }

    fn path(&self) -> &str {
        match self {
            Self::Local { path } => path,
            Self::Smb { location, .. } => &location.path,
        }
    }

    fn same_endpoint(&self, path: &Registered) -> bool {
        match self {
            Self::Local { .. } => path.storage == "local",
            Self::Smb { location, .. } => {
                path.storage == "smb"
                    && path.host.as_deref() == Some(location.host.as_str())
                    && path.port == Some(location.port)
                    && path.share.as_deref() == Some(location.share.as_str())
            }
        }
    }

    pub(crate) fn same_location(&self, path: &Registered) -> bool {
        self.same_endpoint(path) && self.path() == path.path
    }
}

/// [`lock`] that waits a moment for a scan. Most look at a few folders and end
/// at once.
pub(crate) async fn lock_soon(conn: &mut PgConnection, library_id: Uuid) -> Result<()> {
    for _ in 0..15 {
        if library::lock_inventory(conn, library_id).await? {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    lock(conn, library_id).await
}

/// Serialize CRUD with complete inventory runs and other path changes.
pub(crate) async fn lock(conn: &mut PgConnection, library_id: Uuid) -> Result<()> {
    if !library::lock_inventory(conn, library_id).await? {
        return Err(Conflict::ScanActive.into());
    }
    library::lock_live(conn, library_id).await?;
    Ok(())
}

pub(crate) async fn add(conn: &mut PgConnection, library_id: Uuid, path: Prepared) -> Result<Uuid> {
    let folders = folders(conn, std::slice::from_ref(&path)).await?;
    add_read(conn, library_id, path, &folders).await
}

/// [`add`] with folders that are read already. The check's lock is held from the
/// first path that is added, so several are read together before it.
pub(crate) async fn add_read(
    conn: &mut PgConnection,
    library_id: Uuid,
    path: Prepared,
    folders: &Folders,
) -> Result<Uuid> {
    if list(&mut *conn, library_id)
        .await?
        .iter()
        .any(|saved| path.same_location(saved))
    {
        return Err(Conflict::PathExists.into());
    }
    check_folder(&mut *conn, library_id, &path, None, folders).await?;
    let id = sqlx::query_scalar(
        "INSERT INTO library_paths (library_id,path) VALUES ($1,$2) RETURNING id",
    )
    .bind(library_id)
    .bind(path.path())
    .fetch_one(&mut *conn)
    .await?;
    save(conn, library_id, id, path, false).await?;
    Ok(id)
}

pub(crate) async fn replace(
    conn: &mut PgConnection,
    library_id: Uuid,
    id: Uuid,
    path: Prepared,
) -> Result<()> {
    let paths = list(&mut *conn, library_id).await?;
    let previous = paths
        .iter()
        .find(|saved| saved.id == id)
        .ok_or(sqlx::Error::RowNotFound)?;
    let read = folders(conn, std::slice::from_ref(&path)).await?;
    check_folder(&mut *conn, library_id, &path, Some(previous), &read).await?;
    if !path.same_location(previous) {
        check_empty(conn, library_id, id).await?;
        if paths
            .iter()
            .any(|saved| saved.id != id && path.same_location(saved))
        {
            return Err(Conflict::PathExists.into());
        }
        // The link root was allowed for the old folder only.
        sqlx::query("DELETE FROM libraries_config WHERE library_id=$1 AND library_path_id=$2 AND key='link_root'")
            .bind(library_id)
            .bind(id)
            .execute(&mut *conn)
            .await?;
        sqlx::query("UPDATE library_paths SET path=$3 WHERE library_id=$1 AND id=$2")
            .bind(library_id)
            .bind(id)
            .bind(path.path())
            .execute(&mut *conn)
            .await?;
    }
    let same_endpoint = path.same_endpoint(previous);
    save(conn, library_id, id, path, same_endpoint).await
}

async fn check_empty(conn: &mut PgConnection, library_id: Uuid, id: Uuid) -> Result<()> {
    // The row lock also fences new file foreign keys against a removal.
    sqlx::query("SELECT id FROM library_paths WHERE library_id=$1 AND id=$2 FOR UPDATE")
        .bind(library_id)
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    let occupied: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM library_files WHERE library_path_id=$1)
             OR EXISTS (SELECT FROM scan_checkpoints WHERE library_path_id=$1)",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    if occupied {
        return Err(Conflict::PathInUse.into());
    }
    Ok(())
}

pub(crate) async fn delete(conn: &mut PgConnection, library_id: Uuid, id: Uuid) -> Result<()> {
    check_empty(conn, library_id, id).await?;
    let has_other: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM library_paths WHERE library_id=$1 AND id<>$2)",
    )
    .bind(library_id)
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    if !has_other {
        return Err(Conflict::LastPath.into());
    }
    sqlx::query("DELETE FROM library_paths WHERE library_id=$1 AND id=$2")
        .bind(library_id)
        .bind(id)
        .execute(conn)
        .await?;
    Ok(())
}

pub(crate) async fn set_local(
    conn: &mut PgConnection,
    library_id: Uuid,
    id: Uuid,
    path: &str,
) -> Result<()> {
    sqlx::query("UPDATE library_paths SET local_path=nullif($3,'') WHERE library_id=$1 AND id=$2")
        .bind(library_id)
        .bind(id)
        .bind(path)
        .execute(conn)
        .await?;
    Ok(())
}

pub(crate) async fn set(
    conn: &mut PgConnection,
    library_id: Uuid,
    path_id: Option<Uuid>,
    name: &str,
    value: &str,
) -> Result<()> {
    let scope = if path_id.is_some() {
        Scope::Path
    } else {
        Scope::Library
    };
    Key::lookup(scope, name)?.parse(value)?;
    sqlx::query(
        "INSERT INTO libraries_config(library_id,library_path_id,key,value,updated_at)
         VALUES ($1,$2,$3,$4,clock_timestamp())
         ON CONFLICT (library_id,library_path_id,key) DO UPDATE SET
            value=excluded.value,updated_at=excluded.updated_at",
    )
    .bind(library_id)
    .bind(path_id)
    .bind(name)
    .bind(value)
    .execute(conn)
    .await?;
    Ok(())
}

async fn save(
    conn: &mut PgConnection,
    library_id: Uuid,
    id: Uuid,
    path: Prepared,
    same_endpoint: bool,
) -> Result<()> {
    match path {
        Prepared::Local { .. } => {
            set_local(conn, library_id, id, "").await?;
            sqlx::query("DELETE FROM libraries_config WHERE library_id=$1 AND library_path_id=$2 AND key IN ('smb_host','smb_port','smb_share','smb_credential','smb_credential_scheme')")
                .bind(library_id).bind(id).execute(&mut *conn).await?;
            set(conn, library_id, Some(id), "share_type", "file").await?;
        }
        Prepared::Smb {
            location,
            credentials,
            local_path,
        } => {
            if let Some(path) = local_path {
                set_local(conn, library_id, id, &path).await?;
            }
            let port = location.port.to_string();
            for (name, value) in [
                ("share_type", "smb"),
                ("smb_host", &location.host),
                ("smb_port", &port),
                ("smb_share", &location.share),
            ] {
                set(conn, library_id, Some(id), name, value).await?;
            }
            match credentials {
                Credentials::Keep if same_endpoint => {}
                Credentials::Keep | Credentials::Guest => {
                    sqlx::query("DELETE FROM libraries_config WHERE library_id=$1 AND library_path_id=$2 AND key IN ('smb_credential','smb_credential_scheme')")
                        .bind(library_id).bind(id).execute(&mut *conn).await?;
                }
                Credentials::Replace { username, password } => {
                    let cipher = smb::seal_path(library_id, id, &username, &password)?;
                    set(conn, library_id, Some(id), "smb_credential", &cipher).await?;
                    set(
                        conn,
                        library_id,
                        Some(id),
                        "smb_credential_scheme",
                        smb::SCHEME,
                    )
                    .await?;
                }
            }
        }
    }
    Ok(())
}
