//! Folder listings for the library path picker. Only folder names leave here,
//! never file names or contents.
use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use tokio::sync::Semaphore;

use super::*;
use crate::smb;

/// Long enough for a NAS to spin up its disks.
const LIMIT: Duration = Duration::from_secs(15);
const ROOT_LIMIT: Duration = Duration::from_secs(3);
const DEFAULT_ENTRIES: usize = 500;
const MAX_ENTRIES: usize = 2000;

/// A blocked system call cannot be cancelled. A permit stays with its thread, so
/// a dead mount holds only this many.
static READERS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(16)));

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/folders",
        get_with(folders, |op| {
            let op = admin(op, "adminFolders");
            let op = errors::<403>(op, &["admin_required", "root_not_allowed", "folder_denied"]);
            let op = errors::<404>(op, &["not_found", "folder_not_found"]);
            let op = errors::<429>(op, &["busy"]);
            let op = errors::<502>(
                op,
                &[
                    "folder_failed",
                    "smb_unreachable",
                    "smb_denied",
                    "smb_not_found",
                    "smb_failed",
                ],
            );
            errors::<504>(op, &["folder_timeout"])
                .summary("List folders on the server or in a saved SMB connection")
                .response::<200, Json<Listing>>()
        }),
    )
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "FolderQuery")]
struct Filter {
    /// An absolute folder on the server, or a folder within `share`. Omit it to
    /// list the starting points, or the root of the share.
    path: Option<String>,
    /// The ID of a library's SMB path. Its host and saved login are used.
    connection: Option<Uuid>,
    /// A share on the server of `connection`. Omit it to list the shares.
    share: Option<String>,
    /// Include names that start with a dot.
    #[serde(default)]
    hidden: bool,
    /// Defaults to 500. Maximum 2000.
    limit: Option<usize>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "FolderListing")]
struct Listing {
    /// The listed folder. Null for starting points and share lists.
    path: Option<String>,
    /// Null at a filesystem root, a share root or an allowed root.
    parent: Option<String>,
    /// The listed SMB share.
    share: Option<String>,
    folders: Vec<Folder>,
    /// More folders exist than the limit allows.
    truncated: bool,
}

#[derive(Serialize, JsonSchema)]
struct Folder {
    name: String,
    /// The value for the next request. Empty for a share.
    path: String,
    /// Null when unknown. SMB permissions show only when a folder is opened.
    readable: Option<bool>,
    /// Why this is a starting point.
    #[schemars(extend("enum" = ["home", "filesystem", "volume", "library", "allowed", null]))]
    source: Option<&'static str>,
}

async fn folders(
    _: Admin,
    State(pool): State<PgPool>,
    Query(q): Query<Filter>,
) -> Result<Json<Listing>> {
    let limit = q.limit.unwrap_or(DEFAULT_ENTRIES).clamp(1, MAX_ENTRIES);
    let listing = match (q.connection, q.path) {
        (Some(id), path) => shared(&pool, id, q.share, path, q.hidden, limit).await?,
        (None, _) if q.share.is_some() => return Err(invalid()),
        (None, None) => starting_points(&pool, limit).await?,
        (None, Some(path)) => local(PathBuf::from(path), q.hidden, limit).await?,
    };
    Ok(Json(listing))
}

fn timed_out() -> ApiError {
    ApiError::new(StatusCode::GATEWAY_TIMEOUT, "folder_timeout")
}

fn io_error(error: io::Error) -> ApiError {
    use io::ErrorKind::*;
    let (status, code) = match error.kind() {
        // A file is reported as missing, so that no response confirms one.
        NotFound | NotADirectory | InvalidFilename => (StatusCode::NOT_FOUND, "folder_not_found"),
        PermissionDenied => (StatusCode::FORBIDDEN, "folder_denied"),
        InvalidInput => return invalid(),
        TimedOut => return timed_out(),
        _ => (StatusCode::BAD_GATEWAY, "folder_failed"),
    };
    ApiError::new(status, code)
}

/// Run filesystem calls off the async workers and stop waiting after `wait`.
async fn bounded<T: Send + 'static>(
    wait: Duration,
    read: impl FnOnce(Instant) -> Result<T> + Send + 'static,
) -> Result<T> {
    let permit = READERS
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy"))?;
    let deadline = Instant::now() + wait;
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        read(deadline)
    });
    match tokio::time::timeout(wait, task).await {
        Ok(result) => result.map_err(ApiError::unavailable)?,
        Err(_) => Err(timed_out()),
    }
}

#[cfg(unix)]
fn readable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes()).is_ok_and(|path| {
        // SAFETY: `path` is a terminated string that outlives the call.
        unsafe { libc::access(path.as_ptr(), libc::R_OK | libc::X_OK) == 0 }
    })
}

#[cfg(not(unix))]
fn readable(_: &Path) -> bool {
    true
}

fn inside(allowed: &[PathBuf], path: &Path) -> bool {
    allowed.is_empty() || allowed.iter().any(|root| path.starts_with(root))
}

/// Sort names without case and cut the list at the limit.
fn cut(names: &mut Vec<String>, limit: usize) -> bool {
    names.sort_by_cached_key(|name| (name.to_lowercase(), name.clone()));
    let truncated = names.len() > limit;
    names.truncate(limit);
    truncated
}

async fn local(path: PathBuf, hidden: bool, limit: usize) -> Result<Listing> {
    if !path.is_absolute() {
        return Err(invalid());
    }
    let allowed = super::libraries::allowed();
    let forbidden = || ApiError::new(StatusCode::FORBIDDEN, "root_not_allowed");
    // Check the spelling first, so that nothing outside the roots is probed.
    if !inside(&allowed, &path) {
        return Err(forbidden());
    }
    bounded(LIMIT, move |deadline| {
        let path = path.canonicalize().map_err(io_error)?;
        if !inside(&allowed, &path) {
            return Err(forbidden());
        }
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&path).map_err(io_error)? {
            if Instant::now() >= deadline {
                return Err(timed_out());
            }
            let entry = entry.map_err(io_error)?;
            // A library path must be UTF-8.
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !hidden && name.starts_with('.') {
                continue;
            }
            let folder = entry.file_type().is_ok_and(|kind| {
                kind.is_dir()
                    || kind.is_symlink()
                        && std::fs::metadata(entry.path()).is_ok_and(|m| m.is_dir())
            });
            if folder {
                names.push(name);
            }
        }
        let truncated = cut(&mut names, limit);
        let mut folders = Vec::with_capacity(names.len());
        for name in names {
            if Instant::now() >= deadline {
                return Err(timed_out());
            }
            let child = path.join(&name);
            folders.push(Folder {
                readable: Some(readable(&child)),
                path: child.to_string_lossy().into_owned(),
                name,
                source: None,
            });
        }
        Ok(Listing {
            parent: path
                .parent()
                .filter(|parent| inside(&allowed, parent))
                .map(|parent| parent.to_string_lossy().into_owned()),
            path: Some(path.to_string_lossy().into_owned()),
            share: None,
            folders,
            truncated,
        })
    })
    .await
}

/// The folders that hold mounted volumes on this system.
fn volume_parents() -> Vec<PathBuf> {
    if cfg!(target_os = "macos") {
        return vec!["/Volumes".into()];
    }
    let mut parents: Vec<PathBuf> = vec!["/mnt".into(), "/media".into()];
    if let Some(user) = std::env::var_os("USER") {
        parents.push(Path::new("/media").join(&user));
        parents.push(Path::new("/run/media").join(&user));
    }
    parents
}

async fn starting_points(pool: &PgPool, limit: usize) -> Result<Listing> {
    let mut candidates: Vec<(PathBuf, &'static str)> = Vec::new();
    let allowed = super::libraries::allowed();
    if allowed.is_empty() {
        if let Some(home) = std::env::home_dir() {
            candidates.push((home, "home"));
        }
        candidates.push((std::path::MAIN_SEPARATOR_STR.into(), "filesystem"));
        // An unreadable or slow volume folder leaves the other starting points.
        let volumes = bounded(ROOT_LIMIT, |_| {
            let mut found = Vec::new();
            for parent in volume_parents() {
                let Ok(entries) = std::fs::read_dir(&parent) else {
                    continue;
                };
                for entry in entries.flatten() {
                    // On macOS the startup volume is a link to `/`, listed above.
                    if !entry.file_name().to_string_lossy().starts_with('.')
                        && entry.file_type().is_ok_and(|kind| kind.is_dir())
                    {
                        found.push(entry.path());
                    }
                }
            }
            found.sort();
            Ok(found)
        })
        .await
        .unwrap_or_default();
        candidates.extend(volumes.into_iter().map(|path| (path, "volume")));
    } else {
        candidates.extend(allowed.iter().map(|path| (path.clone(), "allowed")));
    }
    let libraries: Vec<String> = sqlx::query_scalar(
        "SELECT p.path FROM library_paths p JOIN libraries l ON l.id=p.library_id
         JOIN libraries_config c ON c.library_id=p.library_id AND c.library_path_id=p.id
         WHERE l.removed_at IS NULL AND c.key='share_type' AND c.value='file' ORDER BY p.path",
    )
    .fetch_all(pool)
    .await?;
    let holders: Vec<&Path> = libraries
        .iter()
        .filter_map(|path| Path::new(path).parent())
        .collect();
    candidates.extend(
        holders
            .iter()
            .filter(|parent| inside(&allowed, parent))
            // A folder inside another starting point is one step away from it.
            .filter(|parent| {
                !holders
                    .iter()
                    .any(|h| h != *parent && parent.starts_with(h))
            })
            .map(|parent| (parent.to_path_buf(), "library")),
    );
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|(path, _)| seen.insert(path.clone()));
    let truncated = candidates.len() > limit;
    candidates.truncate(limit);

    // Check each one alone, so that a sleeping mount delays only itself.
    let checks = candidates.into_iter().map(|(path, source)| async move {
        let checked = path.clone();
        let state = bounded(ROOT_LIMIT, move |_| {
            std::fs::metadata(&checked)
                .map(|meta| meta.is_dir() && readable(&checked))
                .map_err(io_error)
        })
        .await;
        let readable = match state {
            Ok(readable) => Some(readable),
            Err(error) if error.status() == StatusCode::NOT_FOUND => return None,
            Err(_) => None,
        };
        let path = path.to_string_lossy().into_owned();
        Some(Folder {
            name: Path::new(&path)
                .file_name()
                .map_or_else(|| path.clone(), |name| name.to_string_lossy().into_owned()),
            path,
            readable,
            source: Some(source),
        })
    });
    Ok(Listing {
        path: None,
        parent: None,
        share: None,
        folders: futures_util::future::join_all(checks)
            .await
            .into_iter()
            .flatten()
            .collect(),
        truncated,
    })
}

fn smb_error(error: smb::Error) -> ApiError {
    ApiError::new(StatusCode::BAD_GATEWAY, error.kind.code())
}

async fn shared(
    pool: &PgPool,
    id: Uuid,
    share: Option<String>,
    path: Option<String>,
    hidden: bool,
    limit: usize,
) -> Result<Listing> {
    let (library, root): (Uuid, String) = sqlx::query_as(
        "SELECT p.library_id,p.path FROM library_paths p
         JOIN libraries_config c ON c.library_id=p.library_id AND c.library_path_id=p.id
         WHERE p.id=$1 AND c.key='share_type' AND c.value='smb'",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    let mut server = smb::load_path(pool, library, id, &root)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or(sqlx::Error::RowNotFound)?;
    let Some(share) = share else {
        if path.is_some() {
            return Err(invalid());
        }
        let mut names = tokio::time::timeout(LIMIT, smb::shares(&server))
            .await
            .map_err(|_| timed_out())?
            .map_err(smb_error)?;
        names.retain(|name| hidden || !name.starts_with('.'));
        let truncated = cut(&mut names, limit);
        return Ok(Listing {
            path: None,
            parent: None,
            share: None,
            folders: names
                .into_iter()
                .map(|name| Folder {
                    name,
                    path: String::new(),
                    readable: None,
                    source: None,
                })
                .collect(),
            truncated,
        });
    };
    // Reuse the address rules for the share and folder names.
    let location = smb::Location::new(
        &server.host,
        server.port,
        &share,
        path.as_deref().unwrap_or_default(),
    )
    .map_err(|_| invalid())?;
    server.share = location.share;
    let client = smb::client(&server, smb::Purpose::Scan);
    let entries = tokio::time::timeout(LIMIT, client.list(&location.path))
        .await
        .map_err(|_| timed_out())?
        .map_err(smb_error)?;
    // Scans never follow reparse points, so they cannot be library folders.
    let mut names: Vec<String> = entries
        .into_iter()
        .filter(|entry| entry.is_dir && !entry.reparse)
        .map(|entry| entry.name)
        .filter(|name| hidden || !name.starts_with('.'))
        .collect();
    let truncated = cut(&mut names, limit);
    let folder = location.path;
    Ok(Listing {
        parent: (!folder.is_empty()).then(|| {
            folder
                .rsplit_once('/')
                .map_or_else(String::new, |(parent, _)| parent.to_owned())
        }),
        folders: names
            .into_iter()
            .map(|name| Folder {
                path: if folder.is_empty() {
                    name.clone()
                } else {
                    format!("{folder}/{name}")
                },
                name,
                readable: None,
                source: None,
            })
            .collect(),
        path: Some(folder),
        share: Some(server.share),
        truncated,
    })
}
