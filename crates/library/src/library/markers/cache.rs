use super::{Episode, audio::Signature};
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    path::{Path, PathBuf},
};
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
        Self::within(&crate::storage::dir("markers"), episode)
    }

    fn within(folder: &Path, episode: &Episode) -> Self {
        let mut digest = Sha256::new();
        digest.update(episode.id.as_bytes());
        digest.update(episode.duration_ms.to_le_bytes());
        digest.update(episode.content_stamp.as_bytes());

        // Each file has its own slot, so no file takes the place of another.
        // A slot is written when its file is read and holds at most 32 KiB:
        // about 2.3 GiB for 72,000 episodes. The daily cleanup removes the
        // slots of files that left the library. The last byte of the ID, which
        // is random, spreads them over 256 folders.
        let root = folder.join(format!("{:02x}", episode.id.as_bytes()[15]));
        let path = root.join(format!("fingerprint-{}.bin", episode.id));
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

#[cfg(test)]
use ::server::library::markers::sweep;
#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use uuid::Uuid;

    fn episode(id: u128) -> Episode {
        Episode {
            id: Uuid::from_u128(id),
            library_path_id: Uuid::nil(),
            path: String::new(),
            content_stamp: "stamp".into(),
            number: 1,
            duration_ms: 1_400_000,
        }
    }

    fn signature(point: i32) -> Signature {
        Signature {
            opening: vec![point],
            ending: vec![point + 1],
            tail_ms: 0,
        }
    }

    #[tokio::test]
    async fn every_file_keeps_its_own_slot() {
        let folder = tempfile::tempdir().unwrap();
        // The same last bits: one slot of 16,384 held one of these only.
        let (first, second) = (episode(0x1_0007), episode(0x2_0007));
        for (episode, point) in [(&first, 1), (&second, 3)] {
            let cache = Cache::within(folder.path(), episode);
            cache.save(&signature(point)).await;
            cache.save_credits(Some((point.into(), 90))).await;
        }
        for (episode, point) in [(&first, 1), (&second, 3)] {
            let cache = Cache::within(folder.path(), episode);
            assert_eq!(cache.load(0).await.unwrap().opening, [point]);
            assert_eq!(cache.load_credits().await, Some(Some((point.into(), 90))));
        }
    }

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn slots_of_files_that_left_are_removed() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("marker_cache_test").await;
        crate::db::migrate(&pool).await?;
        let (library, path, here) = (Uuid::now_v7(), Uuid::now_v7(), episode(0x0107));
        sqlx::query("INSERT INTO libraries (id,name,kind) VALUES($1,'Slots','tv')")
            .bind(library)
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO library_paths (id,library_id,path) VALUES($1,$2,'/tv')")
            .bind(path)
            .bind(library)
            .execute(&pool)
            .await?;
        sqlx::query(
            "INSERT INTO library_files
                 (id,library_id,library_path_id,path,size_bytes,modified_at,class,content_stamp,status)
             VALUES($1,$2,$3,'a.mkv',1,now(),'primary','stamp','missing')",
        )
        .bind(here.id)
        .bind(library)
        .bind(path)
        .execute(&pool)
        .await?;
        let folder = tempfile::tempdir()?;
        let gone = episode(0x0207);
        for episode in [&here, &gone] {
            Cache::within(folder.path(), episode)
                .save(&signature(1))
                .await;
        }
        let old = folder.path().join("fingerprint-0007.bin");
        let list = folder.path().join("anime-list-mini.json");
        std::fs::write(&old, "earlier naming")?;
        std::fs::write(&list, "[]")?;
        assert_eq!(sweep(&pool, folder.path()).await?, 2);
        assert!(!old.exists() && list.exists());
        assert!(Cache::within(folder.path(), &here).load(0).await.is_some());
        assert!(Cache::within(folder.path(), &gone).load(0).await.is_none());
        Ok(())
    }
}
