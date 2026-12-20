//! Only pinned, versioned Essentia models are loaded. Model files stay out of the repository.
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

pub const BASE: &str = "discogs-effnet-bsdynamic-1";
pub const VERSION: &str = "discogs-1-mel96-v1";
pub fn manifest() -> BTreeMap<String, String> {
    serde_json::from_str(include_str!("manifest.json")).expect("model manifest")
}
pub fn directory() -> Result<PathBuf> {
    Ok(crate::storage::dir("models/sonic/v1"))
}
pub fn path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.onnx"))
}
fn valid(bytes: &[u8], expected: &str) -> bool {
    hex::encode(Sha256::digest(bytes)) == expected
}

pub async fn prepare() -> Result<PathBuf> {
    static FETCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = FETCH.lock().await;
    let dir = directory()?;
    tokio::fs::create_dir_all(&dir).await?;
    let client = reqwest::Client::builder()
        .https_only(true)
        .timeout(Duration::from_secs(90))
        .build()?;
    for (name, expected) in manifest() {
        let dest = path(&dir, &name);
        if let Ok(bytes) = tokio::fs::read(&dest).await
            && valid(&bytes, &expected)
        {
            continue;
        }
        let suffix = if name == BASE {
            format!("feature-extractors/discogs-effnet/{name}.onnx")
        } else {
            format!("classification-heads/{name}/{name}-discogs-effnet-1.onnx")
        };
        let mut r = client
            .get(format!("https://essentia.upf.edu/models/{suffix}"))
            .send()
            .await?
            .error_for_status()?;
        let mut data = Vec::new();
        while let Some(chunk) = r.chunk().await? {
            ensure!(
                data.len() + chunk.len() <= 24 << 20,
                "unexpected model size"
            );
            data.extend_from_slice(&chunk);
        }
        ensure!(valid(&data, &expected), "model checksum mismatch");
        let temp = dir.join(format!("{}.partial", Uuid::new_v4()));
        tokio::fs::write(&temp, &data).await?;
        if let Err(e) = tokio::fs::rename(&temp, &dest).await {
            let _ = tokio::fs::remove_file(temp).await;
            if !tokio::fs::read(&dest)
                .await
                .is_ok_and(|bytes| valid(&bytes, &expected))
            {
                return Err(e.into());
            }
        }
    }
    Ok(dir)
}
