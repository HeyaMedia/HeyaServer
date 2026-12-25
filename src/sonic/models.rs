//! Only pinned Essentia and CLAP2 files are loaded. Model files stay out of the repository.
use anyhow::Result;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub const BASE: &str = "discogs-effnet-bsdynamic-1";
pub const VERSION: &str = "discogs-1-mel96-v1";
pub const AUDIO: &str = "clap2/audio";
pub const TEXT: &str = "clap2/text";
pub const TOKENIZER: &str = "clap2/text_words.json";
/// Stored with each CLAP vector. A new model gets a new name, and then only
/// the CLAP vectors are made again.
pub const CLAP_VERSION: &str = "clap2-small-audioxl-v1";
const WORDS: &str = "https://huggingface.co/laion/clap2-small-audioxl-s1B/resolve/c36ea6e8f98edc0e2ae847c6cf534f72655337d0";
/// Where the two converted model files can be downloaded. `scripts/clap2`
/// makes them. Until an address is stated, they are put into the model folder
/// by hand.
const CONVERTED: Option<&str> = None;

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

/// Where a file comes from, if anywhere, and its most bytes.
fn source(name: &str) -> (Option<String>, usize) {
    let essentia = "https://essentia.upf.edu/models";
    let converted = |file| CONVERTED.map(|base| format!("{base}/{file}"));
    match name {
        AUDIO => (converted("audio.onnx"), 85_122_070),
        TEXT => (converted("text.onnx"), 124_377_570),
        TOKENIZER => (Some(format!("{WORDS}/tokenizer.json")), 3_559_421),
        BASE => (
            Some(format!(
                "{essentia}/feature-extractors/discogs-effnet/{name}.onnx"
            )),
            24 << 20,
        ),
        _ => (
            Some(format!(
                "{essentia}/classification-heads/{name}/{name}-discogs-effnet-1.onnx"
            )),
            1 << 20,
        ),
    }
}

/// Hashes the whole file. The text encoder alone is 500 MB.
pub fn verified(dir: &Path, name: &str) -> Result<PathBuf> {
    let dest = path(dir, name);
    crate::pinned::verify(&dest, source(name).1, &manifest()[name])?;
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
    /// Installed, or there is an address to download it from.
    #[serde(skip)]
    pub obtainable: bool,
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

const MISSING: &str = "Not in the model folder, and there is no address to download it from yet";

/// Whether songs can get a CLAP vector. Says once in the log when they cannot.
pub async fn audio_ready() -> Result<bool> {
    // Asked at every play, so it looks at the one file. That file is hashed
    // once for each size and modification time.
    let ready = source(AUDIO).0.is_some() || {
        let dir = directory()?;
        tokio::task::spawn_blocking(move || installed(&dir, AUDIO).is_some()).await?
    };
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !ready && !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::warn!(
            path = %path(&directory()?, AUDIO).display(),
            "CLAP model not available, so search by description finds no new songs"
        );
    }
    Ok(ready)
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
            let obtainable = found.is_some() || source(&name).0.is_some();
            Model {
                purpose: if obtainable { purpose(&name) } else { MISSING },
                obtainable,
                installed: found.is_some(),
                size_bytes: found.unwrap_or(source(&name).1 as u64),
                size_exact: found.is_some() || name.starts_with("clap"),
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
    tokio::fs::create_dir_all(dir.join("clap2")).await?;
    let client = crate::pinned::client()?;
    for (name, expected) in manifest() {
        if !discogs && !name.starts_with("clap") {
            continue;
        }
        let (Some(url), most) = source(&name) else {
            continue;
        };
        crate::pinned::fetch(&client, &url, most, &expected, &path(&dir, &name)).await?;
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
        assert_eq!((text.size_bytes, text.size_exact), (124_377_570, true));
        // A file without an address cannot be had, and the list says so.
        assert!(!text.obtainable && text.purpose == MISSING);
    }
}
