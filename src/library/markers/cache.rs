use super::{Episode, audio::Signature};
use sha2::{Digest, Sha256};
use std::{io::Write, path::PathBuf};
use tokio::io::AsyncReadExt;

const MAGIC: &[u8; 8] = b"HEYAMRK1";
const MAX_POINTS: usize = 8192;
const HEADER_BYTES: usize = MAGIC.len() + 32 + 32;
const MAX_BYTES: usize = HEADER_BYTES + 4 + MAX_POINTS * 4;

pub(super) struct Cache {
    root: PathBuf,
    path: PathBuf,
    key: [u8; 32],
}

impl Cache {
    pub(super) fn new(episode: &Episode) -> Self {
        let mut digest = Sha256::new();
        digest.update(episode.id.as_bytes());
        digest.update(episode.duration_ms.to_le_bytes());
        digest.update(episode.content_stamp.as_bytes());

        // One slot per file, with collisions replacing the previous occupant.
        // 16,384 slots at about 32 KiB each keep the cache bounded to about 513 MiB.
        let slot = episode.id.as_u128() & 0x3fff;
        let root = crate::storage::dir("markers");
        let path = root.join(format!("fingerprint-{slot:04x}.bin"));
        Self {
            root,
            path,
            key: digest.finalize().into(),
        }
    }

    /// The credits of a movie file, in their own slot. The outer value says
    /// whether the file was read.
    pub(super) async fn load_credits(&self) -> Option<Option<(i64, i64)>> {
        let bytes = tokio::fs::read(self.credits_path()).await.ok()?;
        let (key, values) = bytes.split_at_checked(32)?;
        if key != self.key || values.len() != 16 {
            return None;
        }
        let start = i64::from_le_bytes(values[..8].try_into().ok()?);
        let end = i64::from_le_bytes(values[8..].try_into().ok()?);
        Some((end > start).then_some((start, end)))
    }

    pub(super) async fn save_credits(&self, found: Option<(i64, i64)>) {
        let (start, end) = found.unwrap_or((0, 0));
        let mut bytes = self.key.to_vec();
        bytes.extend_from_slice(&start.to_le_bytes());
        bytes.extend_from_slice(&end.to_le_bytes());
        // Cache I/O is best effort. A broken file is read as absent.
        let _ = tokio::fs::create_dir_all(&self.root).await;
        let _ = tokio::fs::write(self.credits_path(), bytes).await;
    }

    fn credits_path(&self) -> PathBuf {
        let name = self.path.file_name().unwrap_or_default().to_string_lossy();
        self.root.join(name.replace("fingerprint-", "credits-"))
    }

    pub(super) async fn load(&self, tail_ms: i64) -> Option<Signature> {
        let file = tokio::fs::File::open(&self.path).await.ok()?;
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .ok()?;
        if bytes.len() > MAX_BYTES {
            return None;
        }
        let (header, payload) = bytes.split_at_checked(HEADER_BYTES)?;
        let (opening_len, points) = payload.split_at_checked(4)?;
        if !header.starts_with(MAGIC)
            || header[MAGIC.len()..MAGIC.len() + 32] != self.key
            || header[MAGIC.len() + 32..] != Sha256::digest(payload)[..]
        {
            return None;
        }
        let (points, remainder) = points.as_chunks::<4>();
        if !remainder.is_empty() {
            return None;
        }
        let opening_len = u32::from_le_bytes(opening_len.try_into().ok()?) as usize;
        let (opening, ending) = points.split_at_checked(opening_len)?;
        Some(Signature {
            opening: opening.iter().copied().map(i32::from_le_bytes).collect(),
            ending: ending.iter().copied().map(i32::from_le_bytes).collect(),
            tail_ms,
        })
    }

    pub(super) async fn save(&self, signature: &Signature) {
        let count = signature.opening.len() + signature.ending.len();
        if count > MAX_POINTS {
            return;
        }
        let mut payload = Vec::with_capacity(4 + count * 4);
        payload.extend_from_slice(&(signature.opening.len() as u32).to_le_bytes());
        for point in signature.opening.iter().chain(&signature.ending) {
            payload.extend_from_slice(&point.to_le_bytes());
        }
        let (root, path, key) = (self.root.clone(), self.path.clone(), self.key);
        // Cache I/O is best effort. A reader sees the old or the complete new file.
        let _ = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(&root)?;
            let mut temp = tempfile::NamedTempFile::new_in(&root)?;
            temp.write_all(MAGIC)?;
            temp.write_all(&key)?;
            temp.write_all(&Sha256::digest(&payload))?;
            temp.write_all(&payload)?;
            temp.persist(path).map_err(|error| error.error)?;
            Ok(())
        })
        .await;
    }
}
