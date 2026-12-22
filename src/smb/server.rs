use anyhow::{Context, Result, ensure};
use sqlx::PgExecutor;
use uuid::Uuid;

use crate::keys::{CredentialScheme, Key, ParsedValue, Scope, ShareType};

use super::{Location, Password, secret};

/// The connection settings and decrypted credential for one library path.
#[derive(Clone, Debug)]
pub(crate) struct Server {
    pub(crate) id: Uuid,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) share: String,
    pub(crate) username: Option<Password>,
    pub(crate) password: Option<Password>,
    /// A configuration update replaces pooled clients.
    pub(crate) updated_at: crate::Timestamp,
}

impl Server {
    pub(crate) fn location(&self, path: &str) -> Location {
        Location {
            host: self.host.clone(),
            port: self.port,
            share: self.share.clone(),
            path: path.into(),
        }
    }
}

pub(crate) async fn load_path(
    db: impl PgExecutor<'_>,
    library_id: Uuid,
    path_id: Uuid,
    root_path: &str,
) -> Result<Option<Server>> {
    let rows: Vec<(String, String, crate::Timestamp)> = sqlx::query_as(
        "SELECT c.key,c.value,c.updated_at FROM libraries_config c
         JOIN library_paths p ON p.library_id=c.library_id AND p.id=c.library_path_id
         JOIN libraries l ON l.id=p.library_id
         WHERE p.library_id=$1 AND p.id=$2 AND p.path=$3 AND l.removed_at IS NULL
           AND c.key IN ('share_type','smb_host','smb_port','smb_share','smb_credential','smb_credential_scheme')",
    ).bind(library_id).bind(path_id).bind(root_path).fetch_all(db).await?;
    let Some(updated_at) = rows.iter().map(|row| row.2).max() else {
        return Ok(None);
    };
    let value = |name| -> Result<_> {
        rows.iter()
            .find(|row| row.0 == name)
            .map(|row| Ok(Key::lookup(Scope::Path, name)?.parse(&row.1)?))
            .transpose()
    };
    let required = |name| value(name)?.context("incomplete SMB path settings");
    ensure!(
        matches!(
            required("share_type")?.parsed(),
            ParsedValue::ShareType(ShareType::Smb)
        ),
        "expected an SMB path"
    );
    let host = required("smb_host")?;
    let share = required("smb_share")?;
    let port = required("smb_port")?;
    let ParsedValue::Unsigned(port) = port.parsed() else {
        anyhow::bail!("invalid SMB port")
    };
    let location = Location::new(
        host.public_text().context("invalid SMB host")?,
        u16::try_from(port)?,
        share.public_text().context("invalid SMB share")?,
        root_path,
    )?;
    let (username, password) = match (value("smb_credential")?, value("smb_credential_scheme")?) {
        (None, None) => (None, None),
        (Some(credential), Some(scheme))
            if matches!(
                scheme.parsed(),
                ParsedValue::CredentialScheme(CredentialScheme::Aes256GcmV1)
            ) =>
        {
            let cipher = credential.secret_text().context("invalid SMB credential")?;
            let (username, password) = secret::open_path(library_id, path_id, cipher)?;
            (Some(username), Some(password))
        }
        _ => anyhow::bail!("unsupported SMB credential scheme"),
    };
    Ok(Some(Server {
        id: path_id,
        host: location.host,
        port: location.port,
        share: location.share,
        username,
        password,
        updated_at,
    }))
}
