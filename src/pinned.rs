//! Files that Heya downloads once and knows by their checksum.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{io::Read, path::Path, time::Duration};
use tokio::io::AsyncWriteExt;

pub fn client() -> Result<reqwest::Client> {
    Ok(crate::outbound::builder()
        .https_only(true)
        .user_agent("Heya")
        .timeout(Duration::from_secs(300))
        .build()?)
}

/// Hash in bounded chunks. Call it on a blocking thread.
pub fn verify(path: &Path, most: usize, expected: &str) -> Result<()> {
    let mut file = std::fs::File::open(path)?;
    ensure!(file.metadata()?.len() <= most as u64, "unexpected size");
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 128 << 10];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    ensure!(
        hex::encode(hash.finalize()) == expected,
        "checksum mismatch: {}",
        path.display()
    );
    Ok(())
}

/// Put the file in its place, unless the right one is there. The folder exists.
pub async fn fetch(
    client: &reqwest::Client,
    url: &str,
    most: usize,
    expected: &str,
    dest: &Path,
) -> Result<()> {
    let check = {
        let (dest, expected) = (dest.to_owned(), expected.to_owned());
        move || verify(&dest, most, &expected)
    };
    if tokio::task::spawn_blocking(check.clone()).await?.is_ok() {
        return Ok(());
    }
    // A test that needs a model supplies it in the local cache.
    ensure!(!crate::outbound::testing(), "missing test fixture");
    let mut response = client.get(url).send().await?.error_for_status()?;
    let folder = dest.parent().context("a file needs a folder")?;
    let (file, temp) = tempfile::NamedTempFile::new_in(folder)?.into_parts();
    let mut file = tokio::fs::File::from_std(file);
    let mut size = 0;
    let mut hash = Sha256::new();
    while let Some(chunk) = response.chunk().await? {
        size += chunk.len();
        ensure!(size <= most, "unexpected size: {url}");
        hash.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);
    ensure!(
        hex::encode(hash.finalize()) == expected,
        "checksum mismatch: {url}"
    );
    if let Err(e) = temp.persist(dest) {
        // Another process may have published the same verified file.
        tokio::task::spawn_blocking(check).await?.context(e.error)?;
    }
    Ok(())
}
