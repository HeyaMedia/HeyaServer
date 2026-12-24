use std::{
    collections::HashMap,
    future::Future,
    sync::{
        Arc, LazyLock, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use smb2::{ClientConfig, ErrorKind, FileReader, ListOptions, SmbClient, Tree, client::Connection};
use tokio::sync::RwLock;
use uuid::Uuid;

use super::{Entry, Error, Kind, Server, nanos, url};

/// A silent server fails requests after this. Shorter limits misjudge a NAS
/// that is spinning up its disks.
const RESPONSE: Duration = Duration::from_secs(15);
const IDLE: Duration = Duration::from_secs(300);

/// Scans and playback use separate connections, so a scan cannot starve streaming.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Purpose {
    Scan,
    Playback,
}

type Key = (Uuid, String, Purpose);
static CLIENTS: LazyLock<Mutex<HashMap<Key, Arc<Client>>>> = LazyLock::new(Default::default);

/// The pooled client for a server's share. It connects on first use and
/// disconnects after five idle minutes.
pub(crate) fn client(server: &Server, purpose: Purpose) -> Arc<Client> {
    let mut clients = CLIENTS.lock().unwrap_or_else(|e| e.into_inner());
    let key = (server.id, server.share.clone(), purpose);
    match clients.get(&key) {
        Some(client) if client.server.updated_at == server.updated_at => client.clone(),
        _ => {
            let client = Arc::new(Client::new(server.clone(), purpose));
            clients.insert(key, client.clone());
            client
        }
    }
}

/// Drop the pooled clients of a changed or deleted server. Holders keep theirs until they let go.
pub(crate) fn forget(id: Uuid) {
    CLIENTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(server, ..), _| *server != id);
}

/// One `SmbClient` and its share. Read-only.
pub(crate) struct Client {
    server: Server,
    purpose: Purpose,
    live: tokio::sync::Mutex<Option<Arc<Live>>>,
    used: Mutex<Instant>,
    /// Running operations and open files. The connection stays while any remain.
    active: AtomicUsize,
    /// A verified Samba device renumbering for this path and connection pool.
    pub(crate) mount_proof: tokio::sync::Mutex<Option<(String, u64, Instant)>>,
}

struct Live {
    _client: SmbClient, // keeps the reviver and its credentials
    conn: Connection,
    tree: RwLock<Arc<Tree>>,
}

impl Live {
    async fn connect(server: &Server) -> smb2::Result<Self> {
        let mut client = SmbClient::connect(config(server)).await?;
        let tree = client.connect_share(&server.share).await?;
        Ok(Self {
            conn: client.connection().clone(),
            _client: client,
            tree: RwLock::new(Arc::new(tree)),
        })
    }
}

pub(super) fn config(server: &Server) -> ClientConfig {
    let (domain, username) = match &server.username {
        Some(name) => match name.expose().split_once('\\') {
            Some((domain, user)) => (domain.into(), user.into()),
            None => (String::new(), name.expose().to_owned()),
        },
        None => (String::new(), "Guest".into()),
    };
    ClientConfig {
        addr: url::addr(&server.host, server.port),
        username,
        domain,
        password: server
            .password
            .as_ref()
            .map(|p| p.expose().to_owned())
            .unwrap_or_default(),
        auto_reconnect: true,
        response_timeout: Some(RESPONSE),
        ..Default::default()
    }
}

/// Keeps a client connected while an operation runs or a file is open.
struct Hold(Arc<Client>);

impl Hold {
    fn new(client: &Arc<Client>) -> Self {
        client.active.fetch_add(1, Ordering::AcqRel);
        Self(client.clone())
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        *self.0.used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        self.0.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Close the connection once nothing has used it for `IDLE`.
async fn idle(pooled: Weak<Client>) {
    let mut wait = IDLE;
    loop {
        tokio::time::sleep(wait).await;
        let Some(client) = pooled.upgrade() else {
            return;
        };
        let mut live = client.live.lock().await;
        let quiet = client
            .used
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed();
        if client.active.load(Ordering::Acquire) > 0 {
            wait = IDLE;
        } else if quiet >= IDLE {
            *live = None;
            tracing::debug!(server = %client.server.id, purpose = ?client.purpose, "closed idle SMB connection");
            return;
        } else {
            wait = IDLE - quiet;
        }
    }
}

/// Identifies a directory in the share. The 32-bit volume serial is not unique on its own.
#[derive(Clone, Debug)]
pub(crate) struct RootIdentity {
    pub(crate) host: String,
    pub(crate) share: String,
    pub(crate) volume_serial: Option<u32>,
    /// The directory, with its file ID when the server has one.
    pub(crate) entry: Entry,
}

impl Client {
    fn new(server: Server, purpose: Purpose) -> Self {
        Self {
            server,
            purpose,
            live: Default::default(),
            used: Mutex::new(Instant::now()),
            active: AtomicUsize::new(0),
            mount_proof: tokio::sync::Mutex::new(None),
        }
    }

    async fn live(self: &Arc<Self>) -> Result<Arc<Live>, Error> {
        let mut slot = self.live.lock().await;
        if let Some(live) = &*slot {
            return Ok(live.clone());
        }
        let live = Arc::new(Live::connect(&self.server).await?);
        tracing::debug!(server = %self.server.id, purpose = ?self.purpose, "connected SMB share");
        tokio::spawn(idle(Arc::downgrade(self)));
        *slot = Some(live.clone());
        Ok(live)
    }

    /// Revive the session and attach the share again, once for every task that saw it fail.
    async fn recover(&self, live: &Live, stale: &Arc<Tree>) -> Result<Arc<Tree>, Error> {
        live.conn.reconnect_if_needed().await?;
        let mut slot = live.tree.write().await;
        if Arc::ptr_eq(&slot, stale) {
            let mut conn = live.conn.clone();
            *slot = Arc::new(Tree::connect(&mut conn, &self.server.share).await?);
            tracing::info!(server = %self.server.id, purpose = ?self.purpose, "reconnected SMB share");
        }
        Ok(slot.clone())
    }

    /// Run a read-only operation. After a lost session, recover and retry once.
    async fn run<T, F, Fut>(self: &Arc<Self>, op: F) -> Result<T, Error>
    where
        F: Fn(Arc<Tree>, Connection) -> Fut,
        Fut: Future<Output = smb2::Result<T>>,
    {
        let _hold = Hold::new(self);
        let live = self.live().await?;
        let tree = live.tree.read().await.clone();
        match op(tree.clone(), live.conn.clone()).await {
            Err(error) if error.kind() == ErrorKind::ConnectionLost => {
                let tree = self.recover(&live, &tree).await?;
                Ok(op(tree, live.conn.clone()).await?)
            }
            result => Ok(result?),
        }
    }

    /// Every entry except `.` and `..`, with file IDs when the server has them.
    pub(crate) async fn list(self: &Arc<Self>, dir: &str) -> Result<Vec<Entry>, Error> {
        let dir = url::path(dir)?;
        let dir = dir.as_str();
        let options = ListOptions::new().index_numbers(true);
        let entries =
            self.run(|tree, mut conn| async move {
                tree.list_directory_with(&mut conn, dir, options).await
            })
            .await?;
        Ok(entries
            .into_iter()
            .filter(|e| e.name != "." && e.name != "..")
            .map(|e| Entry {
                is_dir: e.is_directory,
                reparse: e.attributes.is_reparse_point(),
                size: e.size,
                modified_ns: nanos(e.modified),
                changed_ns: nanos(e.changed),
                created_ns: nanos(e.created),
                file_id: e.index_number,
                name: e.name,
            })
            .collect())
    }

    /// One round trip, including the file ID.
    pub(crate) async fn stat(self: &Arc<Self>, path: &str) -> Result<Entry, Error> {
        let path = url::path(path)?;
        let at = path.as_str();
        let (info, id) = self
            .run(|tree, mut conn| async move { tree.stat_with_identity(&mut conn, at).await })
            .await?;
        Ok(entry(&path, &info, id.map(|id| id.index_number)))
    }

    pub(crate) async fn root_identity(self: &Arc<Self>, path: &str) -> Result<RootIdentity, Error> {
        let path = url::path(path)?;
        let at = path.as_str();
        let (info, id) = self
            .run(|tree, mut conn| async move { tree.stat_with_identity(&mut conn, at).await })
            .await?;
        Ok(RootIdentity {
            host: self.server.host.clone(),
            share: self.server.share.clone(),
            volume_serial: id.map(|id| id.volume_serial),
            entry: entry(&path, &info, id.map(|id| id.index_number)),
        })
    }

    /// Total and free bytes of the share.
    pub(crate) async fn space(self: &Arc<Self>) -> Result<(u64, u64), Error> {
        let info = self
            .run(|tree, mut conn| async move { tree.fs_info(&mut conn).await })
            .await?;
        Ok((info.total_bytes, info.free_bytes))
    }

    pub(crate) async fn open(self: &Arc<Self>, path: &str) -> Result<File, Error> {
        let path = url::path(path)?;
        let at = path.as_str();
        let hold = Hold::new(self);
        let (tree, reader) = self
            .run(|tree, conn| async move {
                let reader = tree.open_file_reader(conn, at).await?;
                Ok((tree, reader))
            })
            .await?;
        let info = entry(
            &path,
            reader.info(),
            reader.version().identity.map(|id| id.index_number),
        );
        Ok(File {
            hold,
            info,
            reader: RwLock::new((tree, Arc::new(reader))),
        })
    }
}

fn entry(path: &str, info: &smb2::FileInfo, file_id: Option<u64>) -> Entry {
    Entry {
        name: path.rsplit('/').next().unwrap_or_default().into(),
        is_dir: info.is_directory,
        reparse: info.attributes.is_reparse_point(),
        size: info.size,
        modified_ns: nanos(info.modified),
        changed_ns: nanos(info.changed),
        created_ns: nanos(info.created),
        file_id,
    }
}

/// An open file. Reads at different offsets may run concurrently.
pub(crate) struct File {
    hold: Hold,
    info: Entry,
    reader: RwLock<(Arc<Tree>, Arc<FileReader>)>,
}

impl File {
    /// Attributes from the open, including the file ID when the server has one.
    pub(crate) fn info(&self) -> &Entry {
        &self.info
    }

    /// Up to `len` bytes. Fewer only at the end of the file. After a lost
    /// session the file is opened again, or fails with `Kind::Changed`.
    pub(crate) async fn read_at(&self, offset: u64, len: u64) -> Result<Vec<u8>, Error> {
        let (tree, reader) = self.reader.read().await.clone();
        match reader.read_at(offset, len).await {
            Err(error) if error.kind() == ErrorKind::ConnectionLost => {
                let client = &self.hold.0;
                let live = client.live().await?;
                let fresh = client.recover(&live, &tree).await?;
                let mut slot = self.reader.write().await;
                if Arc::ptr_eq(&slot.1, &reader) {
                    let reopened = fresh.reopen_file_reader(live.conn.clone(), &reader).await?;
                    *slot = (fresh, Arc::new(reopened));
                }
                let reader = slot.1.clone();
                drop(slot);
                Ok(reader.read_at(offset, len).await?)
            }
            result => Ok(result?),
        }
    }
}

/// The disk shares of a server, without the administrative ones, using a temporary client.
pub(crate) async fn shares(server: &Server) -> Result<Vec<String>, Error> {
    let mut client = SmbClient::connect(config(server)).await?;
    let shares = client.list_shares().await?;
    Ok(shares.into_iter().map(|share| share.name).collect())
}

/// Validate a directory using a temporary client, before the path is committed.
pub(super) async fn probe_directory(server: Server, path: &str) -> Result<Entry, Error> {
    let client = Arc::new(Client::new(server, Purpose::Scan));
    tokio::time::timeout(RESPONSE, client.stat(path))
        .await
        .map_err(|_| Error::new(Kind::Unreachable, "SMB server did not answer in time"))?
}
