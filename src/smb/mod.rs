//! Native SMB shares through an in-process client. Every `smb2` type stays in
//! this module. Paths are relative to the share root and keep the spelling the
//! server lists, with no Unicode normalization.
mod client;
pub(crate) mod secret;
mod server;
mod url;

pub(crate) use client::{Client, File, Purpose, client, forget, shares};
pub(crate) use secret::{Password, SCHEME, open, seal, seal_path};
pub(crate) use server::{Server, load_path};
pub(crate) use url::{Location, is_url};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    NotFound,
    /// Offline, disconnected or busy. Retry later.
    Unreachable,
    /// An open file was replaced or changed on the server. Open it again.
    Changed,
    Denied,
    Other,
}

impl Kind {
    /// The problem code that the admin API and the CLI report.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Unreachable => "smb_unreachable",
            Self::Denied => "smb_denied",
            Self::NotFound => "smb_not_found",
            Self::Changed | Self::Other => "smb_failed",
        }
    }
}

#[derive(Debug)]
pub(crate) struct Error {
    pub(crate) kind: Kind,
    message: String,
}

impl Error {
    pub(crate) fn new(kind: Kind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<smb2::Error> for Error {
    fn from(error: smb2::Error) -> Self {
        use smb2::ErrorKind::*;
        let kind = match error.kind() {
            NotFound | InvalidName | NotADirectory | IsADirectory => Kind::NotFound,
            AccessDenied | AuthRequired | SigningRequired | GuestSessionRefused => Kind::Denied,
            FileChanged => Kind::Changed,
            ConnectionLost | TimedOut | SessionExpired | HostLookupFailed | SharingViolation
            | DfsTargetUnreachable => Kind::Unreachable,
            _ if error.is_retryable() => Kind::Unreachable,
            _ => Kind::Other,
        };
        // Client errors may carry login details. Report only the error category.
        Self::new(kind, kind.code())
    }
}

/// A listed or stat'ed name. Times are nanoseconds since the Unix epoch.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(crate) name: String,
    pub(crate) is_dir: bool,
    /// A junction, symlink or other reparse point. Do not descend into it.
    pub(crate) reparse: bool,
    pub(crate) size: u64,
    pub(crate) modified_ns: Option<i64>,
    /// ChangeTime. Some servers report one value for every file, so treat it as a hint.
    pub(crate) changed_ns: Option<i64>,
    pub(crate) created_ns: Option<i64>,
    /// The server's file ID. Unique within one volume.
    pub(crate) file_id: Option<u64>,
}

/// Check the requested directory without scanning or using the client pool.
pub(crate) async fn directory(
    location: &Location,
    username: Option<Password>,
    password: Option<Password>,
) -> Result<(), Error> {
    let server = Server {
        id: uuid::Uuid::nil(),
        host: location.host.clone(),
        port: location.port,
        share: location.share.clone(),
        username,
        password,
        updated_at: chrono::Utc::now(),
    };
    let entry = client::probe_directory(server, &location.path).await?;
    if entry.is_dir && !entry.reparse {
        Ok(())
    } else {
        Err(Error::new(Kind::NotFound, "not a directory"))
    }
}

fn nanos(time: smb2::pack::FileTime) -> Option<i64> {
    // FILETIME counts 100 ns ticks from 1601. Zero means unset.
    const UNIX: i64 = 116_444_736_000_000_000;
    i64::try_from(time.0)
        .ok()
        .filter(|ticks| *ticks != 0)?
        .checked_sub(UNIX)?
        .checked_mul(100)
}
