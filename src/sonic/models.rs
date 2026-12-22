//! Only pinned Essentia and CLAP files are loaded. Model files stay out of the repository.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::AsyncWriteExt;

pub const BASE: &str = "discogs-effnet-bsdynamic-1";
pub const VERSION: &str = "discogs-1-mel96-v1";
pub const AUDIO: &str = "clap/audio_model";
pub const TEXT: &str = "clap/text_model";
pub const TOKENIZER: &str = "clap/text_words.json";
const CLAP: &str = "https://huggingface.co/Xenova/clap-htsat-unfused/resolve/c28f2883575e590e04d3146ff0713c2448d691ba";

pub fn manifest() -> BTreeMap<String, String> {
    serde_json::from_str(include_str!("manifest.json")).expect("model manifest")
}
pub fn directory() -> Result<PathBuf> {
    Ok(crate::storage::dir("models/sonic/v1"))
}
pub fn path(dir: &Path, name: &str) -> PathBuf {
    if name == TOKENIZER {
        dir.join(name)
    } else {
        dir.join(format!("{name}.onnx"))
    }
}

fn source(name: &str) -> (String, usize) {
    let essentia = "https://essentia.upf.edu/models";
    match name {
        AUDIO => (format!("{CLAP}/onnx/audio_model.onnx"), 117_528_416),
        TEXT => (format!("{CLAP}/onnx/text_model.onnx"), 501_513_769),
        TOKENIZER => (format!("{CLAP}/tokenizer.json"), 2_108_774),
        BASE => (
            format!("{essentia}/feature-extractors/discogs-effnet/{name}.onnx"),
            24 << 20,
        ),
        _ => (
            format!("{essentia}/classification-heads/{name}/{name}-discogs-effnet-1.onnx"),
            1 << 20,
        ),
    }
}

/// Hash in bounded chunks on a blocking thread. The text encoder alone is 500 MB.
pub fn verified(dir: &Path, name: &str) -> Result<PathBuf> {
    let dest = path(dir, name);
    let mut file = std::fs::File::open(&dest)?;
    ensure!(
        file.metadata()?.len() <= source(name).1 as u64,
        "unexpected model size"
    );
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
        hex::encode(hash.finalize()) == manifest()[name],
        "model checksum mismatch: {name}"
    );
    Ok(dest)
}

/// One pinned model file and whether this server has it.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct Model {
    name: String,
    purpose: &'static str,
    /// The file is present and matches its pinned checksum.
    pub installed: bool,
    /// The size on disk when installed. Otherwise the download size.
    size_bytes: u64,
    /// False when `size_bytes` is only an upper bound for the download.
    size_exact: bool,
}

fn purpose(name: &str) -> &'static str {
    match name {
        AUDIO => "Describes how a track sounds, for search by description",
        TEXT => "Reads search descriptions",
        TOKENIZER => "Splits search descriptions into words",
        BASE => "Finds music styles and similar tracks",
        "danceability" => "Scores how danceable a track is",
        "voice_instrumental" => "Tells vocal tracks from instrumentals",
        "mood_acoustic" => "Scores an acoustic mood",
        "mood_aggressive" => "Scores an aggressive mood",
        "mood_electronic" => "Scores an electronic mood",
        "mood_happy" => "Scores a happy mood",
        "mood_party" => "Scores a party mood",
        "mood_relaxed" => "Scores a relaxed mood",
        "mood_sad" => "Scores a sad mood",
        _ => "Scores a track feature",
    }
}

/// Hash a file once for each size and modification time.
fn installed(dir: &Path, name: &str) -> Option<u64> {
    type Seen = BTreeMap<PathBuf, (u64, std::time::SystemTime, bool)>;
    static SEEN: std::sync::Mutex<Seen> = std::sync::Mutex::new(BTreeMap::new());
    let dest = path(dir, name);
    let meta = std::fs::metadata(&dest).ok()?;
    let (size, modified) = (meta.len(), meta.modified().ok()?);
    let seen = SEEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&dest)
        .filter(|seen| (seen.0, seen.1) == (size, modified))
        .map(|seen| seen.2);
    let good = seen.unwrap_or_else(|| {
        let good = verified(dir, name).is_ok();
        SEEN.lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(dest, (size, modified, good));
        good
    });
    good.then_some(size)
}

fn list(dir: &Path) -> Vec<Model> {
    manifest()
        .into_keys()
        .map(|name| {
            let found = installed(dir, &name);
            Model {
                purpose: purpose(&name),
                installed: found.is_some(),
                size_bytes: found.unwrap_or(source(&name).1 as u64),
                size_exact: found.is_some() || name.starts_with("clap/"),
                name,
            }
        })
        .collect()
}

pub async fn inventory() -> Result<Vec<Model>> {
    let dir = directory()?;
    Ok(tokio::task::spawn_blocking(move || list(&dir)).await?)
}

pub async fn prepare() -> Result<PathBuf> {
    prepare_for(true).await
}

pub async fn prepare_for(discogs: bool) -> Result<PathBuf> {
    static FETCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = FETCH.lock().await;
    let dir = directory()?;
    tokio::fs::create_dir_all(dir.join("clap")).await?;
    let client = reqwest::Client::builder()
        .https_only(true)
        .timeout(Duration::from_secs(300))
        .build()?;
    for (name, expected) in manifest() {
        if !discogs && !name.starts_with("clap/") {
            continue;
        }
        let check = {
            let dir = dir.clone();
            let name = name.clone();
            move || verified(&dir, &name)
        };
        if tokio::task::spawn_blocking(check.clone()).await?.is_ok() {
            continue;
        }
        let (url, max) = source(&name);
        let mut response = client.get(url).send().await?.error_for_status()?;
        let (file, temp) = tempfile::NamedTempFile::new_in(&dir)?.into_parts();
        let mut file = tokio::fs::File::from_std(file);
        let mut size = 0;
        let mut hash = Sha256::new();
        while let Some(chunk) = response.chunk().await? {
            size += chunk.len();
            ensure!(size <= max, "unexpected model size: {name}");
            hash.update(&chunk);
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        drop(file);
        ensure!(
            hex::encode(hash.finalize()) == expected,
            "model checksum mismatch: {name}"
        );
        if let Err(e) = temp.persist(path(&dir, &name)) {
            // Another process may have published the same verified file.
            tokio::task::spawn_blocking(check).await?.context(e.error)?;
        }
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_every_pinned_model_and_rejects_a_wrong_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(path(dir.path(), BASE), b"not the model").unwrap();
        let found = list(dir.path());
        assert_eq!(found.len(), manifest().len());
        assert!(found.iter().all(|model| !model.installed));
        assert!(
            found
                .iter()
                .all(|model| model.purpose != "Scores a track feature")
        );
        let text = found.iter().find(|model| model.name == TEXT).unwrap();
        assert_eq!((text.size_bytes, text.size_exact), (501_513_769, true));
    }
}
