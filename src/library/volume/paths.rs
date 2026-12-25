//! Registration and updates of mixed local and SMB paths.
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgExecutor};
use uuid::Uuid;

use crate::{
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

/// Serialize CRUD with complete inventory runs and other path changes.
pub(crate) async fn lock(conn: &mut PgConnection, library_id: Uuid) -> Result<()> {
    if !library::lock_inventory(conn, library_id).await? {
        return Err(Conflict::ScanActive.into());
    }
    library::lock_live(conn, library_id).await?;
    Ok(())
}

pub(crate) async fn add(conn: &mut PgConnection, library_id: Uuid, path: Prepared) -> Result<Uuid> {
    if list(&mut *conn, library_id)
        .await?
        .iter()
        .any(|saved| path.same_location(saved))
    {
        return Err(Conflict::PathExists.into());
    }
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
