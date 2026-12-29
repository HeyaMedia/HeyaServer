//! Native filesystem events signal that a library may have changed.
//! The regular scanner remains the authority, including after offline periods.

use sqlx::PgPool;
use uuid::Uuid;

/// Why a library with watching enabled is not fully watched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    FolderUnavailable,
    PermissionDenied,
    LimitReached,
    Other,
    /// The local folder of a share is not proven to be the scanned one.
    NotUsed,
}

impl Failure {
    const ALL: [Self; 5] = [
        Self::FolderUnavailable,
        Self::PermissionDenied,
        Self::LimitReached,
        Self::Other,
        Self::NotUsed,
    ];

    fn code(self) -> &'static str {
        match self {
            Self::FolderUnavailable => "folder_unavailable",
            Self::PermissionDenied => "permission_denied",
            Self::LimitReached => "watch_limit_reached",
            Self::Other => "watch_failed",
            Self::NotUsed => "local_not_used",
        }
    }

    pub fn io(error: &std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
                Self::FolderUnavailable
            }
            // Linux says so when it gives out no more watches.
            std::io::ErrorKind::StorageFull => Self::LimitReached,
            #[cfg(unix)]
            _ if error.raw_os_error() == Some(libc::EMFILE) => Self::LimitReached,
            _ => Self::Other,
        }
    }

    pub fn of(error: &anyhow::Error) -> Self {
        error
            .downcast_ref::<std::io::Error>()
            .map_or(Self::Other, Self::io)
    }
}

// The watcher can run in a worker process. It publishes its state as shared
// advisory locks, which PostgreSQL drops when that process stops.
pub fn lock_name(id: Uuid, failure: Option<Failure>) -> String {
    match failure {
        None => format!("heya:watch:{id}"),
        Some(failure) => format!("heya:watch:{id}:{}", failure.code()),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Status {
    Off,
    Watching,
    /// The library has no local folder. A share tells of no changes.
    Unsupported,
    Failed(&'static str),
}

/// The state of one library's watcher. `local` is whether it has a local folder.
pub async fn status(pool: &PgPool, id: Uuid, enabled: bool, local: bool) -> sqlx::Result<Status> {
    if !local {
        return Ok(Status::Unsupported);
    }
    if !enabled {
        return Ok(Status::Off);
    }
    // Failures come first: one unwatched folder outweighs the watched ones.
    let names: Vec<String> = Failure::ALL
        .into_iter()
        .map(Some)
        .chain([None])
        .map(|failure| lock_name(id, failure))
        .collect();
    let held: Option<i64> = sqlx::query_scalar(
        "SELECT min(n.position) FROM unnest($1::text[]) WITH ORDINALITY n(name,position)
         CROSS JOIN LATERAL (SELECT hashtextextended(n.name,0) AS key) k
         JOIN pg_locks l ON l.locktype='advisory' AND l.granted AND l.objsubid=1
             AND l.classid=((k.key>>32)&4294967295)::oid AND l.objid=(k.key&4294967295)::oid
             AND l.database=(SELECT oid FROM pg_database WHERE datname=current_database())",
    )
    .bind(&names)
    .fetch_one(pool)
    .await?;
    Ok(match held {
        Some(position) => Failure::ALL
            .get(position as usize - 1)
            .map_or(Status::Watching, |failure| Status::Failed(failure.code())),
        // No worker holds a lock yet, or no worker is running.
        None => Status::Failed("not_running"),
    })
}
