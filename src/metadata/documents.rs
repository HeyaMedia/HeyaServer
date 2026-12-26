//! Immutable provider editions. A database pointer is published only after the file is durable.
use anyhow::{Context, Result, ensure};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use serde_json::Value;
use sqlx::{Acquire, PgConnection};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use uuid::Uuid;

const MAX_DOCUMENT_BYTES: u64 = 64 * 1024 * 1024;
const GRACE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

fn root() -> PathBuf {
    crate::storage::dir("metadata")
}

fn shard(key: &str) -> &str {
    &key[30..32]
}

fn valid_key(key: &str) -> bool {
    key.len() == 32
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn path(key: &str) -> PathBuf {
    root().join(shard(key)).join(format!("{key}.json.gz"))
}

/// The same file in an older copy of the data folder, for a development server
/// that has the later ones only. Nothing is written there.
fn elsewhere(path: &Path) -> Option<File> {
    let copy = std::env::var_os("HEYA_DEVELOPMENT_RECORDS")?;
    let name = path.strip_prefix(root()).ok()?;
    File::open(Path::new(&copy).join(name)).ok()
}

pub(crate) async fn document(key: &str) -> Result<Value> {
    ensure!(valid_key(key), "invalid metadata document key");
    let path = path(key);
    tokio::task::spawn_blocking(move || {
        let file = File::open(&path)
            .or_else(|error| elsewhere(&path).ok_or(error))
            .context("open metadata document")?;
        let mut bytes = Vec::new();
        GzDecoder::new(file)
            .take(MAX_DOCUMENT_BYTES + 1)
            .read_to_end(&mut bytes)
            .context("decompress metadata document")?;
        ensure!(
            bytes.len() as u64 <= MAX_DOCUMENT_BYTES,
            "metadata document exceeds size limit"
        );
        serde_json::from_slice(&bytes).context("decode metadata document")
    })
    .await?
}

// Writers share this lock until they commit their pointer. Collection takes it
// alone, so that no written file is still waiting for its pointer.
async fn lock(conn: &mut PgConnection) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(68423187, 1902)")
        .execute(conn)
        .await?;
    Ok(())
}

async fn share(conn: &mut PgConnection) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared(68423187, 1902)")
        .execute(conn)
        .await?;
    Ok(())
}

/// The caller must commit the pointer using the same transaction.
pub(super) async fn write(tx: &mut super::Tx<'_>, value: Value) -> Result<String> {
    crate::runtime::keeps_files()?;
    share(tx).await?;
    let key = Uuid::now_v7().simple().to_string();
    let path = path(&key);
    tokio::task::spawn_blocking(move || {
        let dir = path.parent().context("missing metadata shard")?;
        fs::create_dir_all(dir)?;
        let temp = dir.join(format!("{key}.tmp"));
        let result = (|| -> Result<()> {
            let bytes = serde_json::to_vec(&value)?;
            ensure!(
                bytes.len() as u64 <= MAX_DOCUMENT_BYTES,
                "metadata document exceeds size limit"
            );
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            let mut gzip = GzEncoder::new(file, Compression::default());
            gzip.write_all(&bytes)?;
            gzip.finish()?.sync_all()?;
            fs::rename(&temp, &path)?;
            #[cfg(unix)]
            {
                File::open(dir)?.sync_all()?;
                File::open(root())?.sync_all()?;
                if let Some(parent) = root().parent() {
                    File::open(parent)?.sync_all()?;
                }
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result.context("write metadata document")?;
        Ok(key)
    })
    .await?
}

async fn remove(path: &Path) -> Result<bool> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// Start the grace period when an unreferenced file is first seen. Its creation
/// time may be much older than the pointer replacement that unreferenced it.
pub(crate) async fn gc_documents(conn: &mut PgConnection) -> Result<u64> {
    let mut tx = conn.begin().await?;
    lock(&mut tx).await?;
    let cutoff = SystemTime::now();
    let referenced: HashSet<String> = sqlx::query_scalar(
        // An undo puts a replaced match back, with its document.
        "SELECT document_key FROM entity_metadata WHERE document_key IS NOT NULL
         UNION SELECT document_key FROM metadata_undo
         WHERE document_key IS NOT NULL AND undone_at IS NULL",
    )
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    tx.commit().await?;
    // Every publication uses a fresh key. Files created after the snapshot
    // cannot belong to it and must be left for a later pass.
    let mut removed = 0;
    for number in 0..=u8::MAX {
        let dir = root().join(format!("{number:02x}"));
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let filename = name.strip_suffix(".gc").unwrap_or(name);
            let Some(key) = filename
                .strip_suffix(".json.gz")
                .or_else(|| filename.strip_suffix(".tmp"))
            else {
                continue;
            };
            if !valid_key(key) || !dir.ends_with(shard(key)) || !entry.file_type().await?.is_file()
            {
                continue;
            }
            let file = dir.join(filename);
            let marker = dir.join(format!("{filename}.gc"));
            if name != filename {
                if !tokio::fs::try_exists(&file).await? {
                    remove(&marker).await?;
                }
                continue;
            }
            if filename.ends_with(".json.gz") && referenced.contains(key) {
                continue;
            }
            let info = match entry.metadata().await {
                Ok(info) => info,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };
            if info.modified()? >= cutoff {
                continue;
            }
            match tokio::fs::metadata(&marker).await {
                Ok(info) => {
                    if info.modified()?.elapsed().is_ok_and(|age| age >= GRACE) {
                        removed += u64::from(remove(&file).await?);
                        remove(&marker).await?;
                    }
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    match tokio::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&marker)
                        .await
                    {
                        Ok(_) => {}
                        Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                        Err(err) => return Err(err.into()),
                    }
                }
                Err(err) => return Err(err.into()),
            }
        }
    }
    Ok(removed)
}
