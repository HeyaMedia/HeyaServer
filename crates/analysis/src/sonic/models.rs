//! Only pinned Essentia, CLAP2 and Beat This! files are loaded. Model files stay out of the repository.
use anyhow::Result;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub const BASE: &str = "discogs-effnet-bsdynamic-1";
pub const VERSION: &str = "discogs-1-mel96-v1";
pub const AUDIO: &str = "clap2/audio";
pub const TEXT: &str = "clap2/text";
pub const TOKENIZER: &str = "clap2/text_words.json";
/// Finds beats, and what it reads: 128 bands of a sound at 22,050 Hz.
pub const BEATS: &str = "beat-this/beats";
pub const MEL: &str = "beat-this/mel";
/// Stored with each CLAP vector. A new model gets a new name, and then only
/// the CLAP vectors are made again.
pub const CLAP_VERSION: &str = "clap2-small-audioxl-v1";
const WORDS: &str = "https://huggingface.co/laion/clap2-small-audioxl-s1B/resolve/c36ea6e8f98edc0e2ae847c6cf534f72655337d0";
/// The two encoders, converted to ONNX. The repository also holds the script
/// that converts them.
const CONVERTED: &str = "https://github.com/HeyaMedia/HeyaModels/releases/download/clap2-small-1";

const BEAT_THIS: &str = "https://raw.githubusercontent.com/danigb/beat-this-rs/1ae768e78f1ad83b0ed3886241dc29ffde853c40/models";
/// The license wants to lie beside the files.
const NOTICE: &str = include_str!("beat-this-license.txt");

/// The classifiers that read what the Essentia encoder writes.
pub fn is_head(name: &str) -> bool {
    name != BASE && !name.contains('/')
}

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
        AUDIO => (format!("{CONVERTED}/clap2-small-audio.onnx"), 85_122_070),
        TEXT => (format!("{CONVERTED}/clap2-small-text.onnx"), 124_377_570),
        TOKENIZER => (format!("{WORDS}/tokenizer.json"), 3_559_421),
        BEATS => (format!("{BEAT_THIS}/beat_this_small.onnx"), 10_555_592),
        MEL => (format!("{BEAT_THIS}/mel_spectrogram.onnx"), 270_742),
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

/// Hashes the whole file. The text encoder alone is 124 MB.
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
}

impl Model {
    /// Whether this is the beat finder, and it is here.
    pub fn finds_beats(&self) -> bool {
        self.installed && self.name == BEATS
    }
}

fn purpose(name: &str) -> &'static str {
    match name {
        AUDIO => "Describes how a track sounds, for search by description",
        TEXT => "Reads search descriptions",
        TOKENIZER => "Splits search descriptions into words",
        BEATS => "Finds the beats of songs, for mixing",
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
        // One part of the beat finder, which is counted with the other.
        .filter(|name| name != MEL)
        .map(|name| {
            let files: &[&str] = if name == BEATS {
                &[BEATS, MEL]
            } else {
                &[&name]
            };
            let found: Option<u64> = files.iter().map(|name| installed(dir, name)).sum();
            let download: usize = files.iter().map(|name| source(name).1).sum();
            Model {
                purpose: purpose(&name),
                installed: found.is_some(),
                size_bytes: found.unwrap_or(download as u64),
                size_exact: found.is_some() || name.contains('/'),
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
    fetch(|_| true).await
}

/// The CLAP2 files, for a song that has the rest.
pub async fn prepare_clap() -> Result<PathBuf> {
    fetch(|name| name.starts_with("clap2/")).await
}

/// The files of the beat finder. None while they cannot be had, as on a server
/// that is offline: then it asks again after an hour.
pub async fn beats() -> Option<PathBuf> {
    static KNOWN: tokio::sync::Mutex<Option<(Instant, Option<PathBuf>)>> =
        tokio::sync::Mutex::const_new(None);
    let mut known = KNOWN.lock().await;
    if let Some((at, dir)) = known.as_ref()
        && (dir.is_some() || at.elapsed() < Duration::from_secs(3600))
    {
        return dir.clone();
    }
    let dir = match fetch(|name| name.starts_with("beat-this/")).await {
        Ok(dir) => Some(dir),
        Err(error) => {
            tracing::warn!(target: "heya::sonic::models", error=%format!("{error:#}"), "no model to find beats with");
            None
        }
    };
    *known = Some((Instant::now(), dir.clone()));
    dir
}

async fn fetch(wanted: impl Fn(&str) -> bool) -> Result<PathBuf> {
    static FETCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = FETCH.lock().await;
    let dir = directory()?;
    for folder in ["clap2", "beat-this"] {
        tokio::fs::create_dir_all(dir.join(folder)).await?;
    }
    if wanted(BEATS) {
        tokio::fs::write(dir.join("beat-this/LICENSE.txt"), NOTICE).await?;
    }
    let client = crate::pinned::client()?;
    for (name, expected) in manifest() {
        if !wanted(&name) {
            continue;
        }
        let (url, most) = source(&name);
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
        // The beat finder is two files and one model.
        assert_eq!(found.len(), manifest().len() - 1);
        assert!(found.iter().all(|model| !model.installed));
        assert!(
            found
                .iter()
                .all(|model| model.purpose != "Scores a track feature")
        );
        let beats = found.iter().find(|model| model.name == BEATS).unwrap();
        assert_eq!(beats.size_bytes, 10_555_592 + 270_742);
        let text = found.iter().find(|model| model.name == TEXT).unwrap();
        assert_eq!((text.size_bytes, text.size_exact), (124_377_570, true));
    }
}
