//! Directories in saved SMB shares, read through `crate::smb`.
use std::{io, path::Path, sync::Arc};

use axum::body::Bytes;
use futures_util::future::BoxFuture;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Entry, Error, Handle, Identity, Kind, Opened, Remote, Root, Stat};
use crate::smb::{self, Client, Purpose};

#[derive(Clone)]
pub(super) struct Share {
    path_id: Uuid,
    client: Arc<Client>,
    /// The library root, relative to the share.
    root: String,
    /// The canonical URL of the library root.
    url: String,
    /// A file ID is unique within its share.
    share_url: String,
    device: Option<(u64, u64)>,
}

impl From<smb::Error> for Error {
    fn from(error: smb::Error) -> Self {
        match error.kind {
            smb::Kind::NotFound => Self::NotFound(io::Error::new(io::ErrorKind::NotFound, error)),
            smb::Kind::Unreachable => {
                Self::Unreachable(io::Error::new(io::ErrorKind::NotConnected, error))
            }
            smb::Kind::Changed => Self::Changed,
            smb::Kind::Denied => Self::Io(io::Error::new(io::ErrorKind::PermissionDenied, error)),
            smb::Kind::Other => Self::Io(io::Error::other(error)),
        }
    }
}

fn stat(entry: &smb::Entry) -> Stat {
    Stat {
        kind: if entry.reparse {
            Kind::Symlink
        } else if entry.is_dir {
            Kind::Directory
        } else {
            Kind::File
        },
        size: entry.size,
        modified_ns: entry.modified_ns.unwrap_or_default(),
        changed_ns: entry.changed_ns,
        created_ns: entry.created_ns,
        // Samba gives the oldest time that it knows. When that is the time of
        // change, it says nothing about the arrival: other programs set it to
        // the day of release.
        arrived_ns: entry
            .created_ns
            .filter(|_| entry.created_ns != entry.modified_ns),
        file_id: entry.file_id.filter(|&id| id != 0),
        device: None,
    }
}

impl Share {
    /// Use this path's address, credentials and share-relative folder.
    pub(super) async fn open(
        conn: &mut PgConnection,
        root: &Root,
        purpose: Purpose,
    ) -> Result<Self, Error> {
        let mut share = Self::unasked(conn, root, purpose).await?;
        share.reconcile_device(conn, root).await?;
        Ok(share)
    }

    /// The same without a question to the server.
    pub(super) async fn unasked(
        conn: &mut PgConnection,
        root: &Root,
        purpose: Purpose,
    ) -> Result<Self, Error> {
        let server = smb::load_path(&mut *conn, root.library_id, root.id, &root.root_path)
            .await
            .map_err(io::Error::other)?
            .ok_or_else(|| Error::NotFound(io::ErrorKind::NotFound.into()))?;
        Ok(Self {
            path_id: root.id,
            client: smb::client(&server, purpose),
            url: server.location(&root.root_path).url(),
            share_url: server.location("").url(),
            root: root.root_path.clone(),
            device: None,
        })
    }

    fn observed(&self, entry: &smb::Entry) -> Stat {
        let mut out = stat(entry);
        if let (Some((live, saved)), Some(id)) = (self.device, out.file_id)
            && id >> 32 == live
        {
            out.file_id = Some((saved << 32) | (id & 0xffff_ffff));
        }
        out
    }

    // Some Samba exports encode a volatile mount device number in the high
    // word. Require the exact saved root proof and three distinct witnesses
    // before mapping that word. Never replace the saved identity on mismatch.
    pub(super) async fn reconcile_device(
        &mut self,
        conn: &mut PgConnection,
        root: &Root,
    ) -> Result<(), Error> {
        let saved: Option<String> = sqlx::query_scalar(
            "SELECT value FROM libraries_config WHERE library_path_id=$1 AND key='scan_root_identity'",
        ).bind(root.id).fetch_optional(&mut *conn).await.map_err(io::Error::other)?;
        let Some(saved) = saved else { return Ok(()) };
        let current = self.client.root_identity(&self.root).await?;
        let (Some(serial), Some(id)) = (current.volume_serial, stat(&current.entry).file_id) else {
            return Ok(());
        };
        let matches = |id: u64| {
            let stable = format!("smb:{}/{}:{serial}:{id}", current.host, current.share);
            hex::encode(Sha256::digest(stable.as_bytes())) == saved
        };
        if matches(id) || id >> 32 == 0 {
            return Ok(());
        }
        let proof = format!("{saved}:{serial}:{id}");
        let mut cached = self.client.mount_proof.lock().await;
        if let Some((key, device, at)) = cached.as_ref()
            && key == &proof
            && at.elapsed() < std::time::Duration::from_secs(300)
        {
            self.device = Some((id >> 32, *device));
            return Ok(());
        }
        let files: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT f.path,f.content_stamp,d.value FROM library_files f
             JOIN library_files_details d ON d.file_id=f.id AND d.key='object_key' AND d.ordinal=0
             WHERE f.library_path_id=$1 AND f.class='primary' AND f.status='ok' AND NOT f.rescan_needed
             ORDER BY f.id LIMIT 10",
        ).bind(root.id).fetch_all(conn).await.map_err(io::Error::other)?;
        let mut verified = std::collections::BTreeSet::new();
        for (path, expected, object) in files {
            let Some(old) = object
                .rsplit(':')
                .nth(1)
                .and_then(|v| v.parse::<u64>().ok())
            else {
                continue;
            };
            let device = old >> 32;
            if device == 0 || device == id >> 32 || !matches((device << 32) | (id & 0xffff_ffff)) {
                continue;
            }
            let path = Path::new(&path);
            let entry = match self.client.stat(&self.path(path)?).await {
                Ok(entry) => entry,
                Err(error) if matches!(error.kind, smb::Kind::NotFound) => continue,
                Err(error) => return Err(error.into()),
            };
            let mut observed = stat(&entry);
            if observed.kind != Kind::File
                || observed.created_ns.is_none()
                || observed.file_id != Some((id & !0xffff_ffff) | (old & 0xffff_ffff))
            {
                continue;
            }
            observed.file_id = Some(old);
            if self.stamp(path, &observed) == expected
                && self.object_key(&observed).as_ref() == Some(&object)
            {
                verified.insert(old);
                if verified.len() >= 3 {
                    self.device = Some((id >> 32, device));
                    *cached = Some((proof, device, std::time::Instant::now()));
                    break;
                }
            }
        }
        Ok(())
    }

    fn path(&self, path: &Path) -> Result<String, Error> {
        let path = path
            .to_str()
            .ok_or_else(|| Error::Io(io::ErrorKind::InvalidInput.into()))?;
        Ok(format!("{}/{path}", self.root))
    }
}

// ChangeTime is not maintained by every server, so stamps never use it.
fn stamp(path: &Path, stat: &Stat) -> String {
    match stat.file_id {
        Some(id) => format!("smb:{id}:{}:{}", stat.size, stat.modified_ns),
        None => format!(
            "smb-path:{}:{}:{}",
            stat.size,
            stat.modified_ns,
            path.display()
        ),
    }
}

impl Remote for Share {
    fn list<'a>(&'a self, dir: &'a Path) -> BoxFuture<'a, Result<Vec<Entry>, Error>> {
        Box::pin(async move {
            let listed = self.client.list(&self.path(dir)?).await?;
            Ok(listed
                .into_iter()
                .map(|entry| {
                    let stat = self.observed(&entry);
                    Entry {
                        name: entry.name.into(),
                        kind: stat.kind,
                        stat: Some(stat),
                    }
                })
                .collect())
        })
    }

    fn stat<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Stat, Error>> {
        Box::pin(async move { Ok(self.observed(&self.client.stat(&self.path(path)?).await?)) })
    }

    fn open<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Opened, Error>> {
        Box::pin(async move {
            let file = self.client.open(&self.path(path)?).await?;
            let stat = self.observed(file.info());
            Ok((Arc::new(file) as Arc<dyn Handle>, stat))
        })
    }

    fn stamp(&self, path: &Path, stat: &Stat) -> String {
        let within_share = Path::new(&self.root).join(path);
        format!("{}:{}", self.share_url, stamp(&within_share, stat))
    }

    fn object_key(&self, stat: &Stat) -> Option<String> {
        Some(format!(
            "{}:{}:{}",
            self.share_url,
            stat.file_id?,
            stat.created_ns.unwrap_or_default()
        ))
    }

    fn owner(&self) -> Option<super::kept::Owner> {
        Some((self.path_id, self.client.purpose()))
    }

    fn current(&self) -> bool {
        self.client.pooled()
    }

    /// The host, share, volume serial and file ID of the root directory, or
    /// its URL when the server has no IDs.
    fn identity(&self) -> BoxFuture<'_, Result<Identity, Error>> {
        Box::pin(async move {
            let root = self.client.root_identity(&self.root).await?;
            let stat = self.observed(&root.entry);
            if stat.kind != Kind::Directory {
                return Err(Error::Io(io::Error::other(
                    "library root is offline or changed",
                )));
            }
            let stable = match (root.volume_serial, stat.file_id) {
                (Some(serial), Some(id)) => {
                    format!("smb:{}/{}:{serial}:{id}", root.host, root.share)
                }
                _ => format!("smb:{}", self.url),
            };
            Ok(Identity {
                stable,
                generation: stamp(Path::new(""), &stat),
            })
        })
    }
}

impl Handle for smb::File {
    fn read_at(&self, offset: u64, len: usize) -> BoxFuture<'_, Result<Bytes, Error>> {
        Box::pin(async move {
            Ok(Bytes::from(
                smb::File::read_at(self, offset, len as u64).await?,
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, is_dir: bool, reparse: bool, file_id: Option<u64>) -> smb::Entry {
        smb::Entry {
            name: name.into(),
            is_dir,
            reparse,
            size: 9,
            modified_ns: Some(1_700_000_000_000_000_000),
            changed_ns: Some(42),
            created_ns: Some(1_600_000_000_000_000_000),
            file_id,
        }
    }

    #[test]
    fn entries_map_to_stats() {
        let file = stat(&entry("a.mkv", false, false, Some(7)));
        assert_eq!(
            file,
            Stat {
                kind: Kind::File,
                size: 9,
                modified_ns: 1_700_000_000_000_000_000,
                changed_ns: Some(42),
                created_ns: Some(1_600_000_000_000_000_000),
                arrived_ns: Some(1_600_000_000_000_000_000),
                file_id: Some(7),
                device: None,
            }
        );
        let mut oldest = entry("oldest", false, false, None);
        oldest.modified_ns = oldest.created_ns;
        assert_eq!(stat(&oldest).arrived_ns, None);
        assert_eq!(stat(&entry("TV", true, false, None)).kind, Kind::Directory);
        assert_eq!(stat(&entry("link", true, true, None)).kind, Kind::Symlink);
        assert_eq!(stat(&entry("zero", false, false, Some(0))).file_id, None);
        let mut unset = entry("unset", false, false, None);
        unset.modified_ns = None;
        assert_eq!(stat(&unset).modified_ns, 0);
    }

    #[test]
    fn stamps_ignore_change_time_and_fall_back_to_the_path() {
        let path = Path::new("Movies/a.mkv");
        let mut file = stat(&entry("a.mkv", false, false, Some(7)));
        assert_eq!(stamp(path, &file), "smb:7:9:1700000000000000000");
        file.changed_ns = Some(43);
        assert_eq!(stamp(path, &file), "smb:7:9:1700000000000000000");
        file.size = 10;
        assert_ne!(stamp(path, &file), "smb:7:9:1700000000000000000");
        file.file_id = None;
        assert_eq!(
            stamp(path, &file),
            "smb-path:10:1700000000000000000:Movies/a.mkv"
        );
    }

    #[test]
    fn errors_keep_their_meaning() {
        let error = |kind| Error::from(smb::Error::new(kind, "test"));
        assert!(matches!(error(smb::Kind::Changed), Error::Changed));
        assert!(matches!(error(smb::Kind::NotFound), Error::NotFound(_)));
        assert!(
            matches!(error(smb::Kind::Denied), Error::Io(e) if e.kind() == io::ErrorKind::PermissionDenied)
        );
        let lost = error(smb::Kind::Unreachable);
        assert!(matches!(lost, Error::Unreachable(_)));
        // Outages survive the trip through readers and anyhow.
        let lost = anyhow::Error::from(io::Error::from(lost));
        assert!(super::super::unreachable(&lost) && !super::super::changed(&lost));
    }
}
