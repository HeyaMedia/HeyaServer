//! The Japanese dictionary: fetched once, at the first use, and in memory only
//! while people read along.
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, ensure};

use super::romaji::Reader;

// The license of the dictionary is in LICENSES.md and in its folder.
const URL: &str =
    "https://github.com/lindera/lindera/releases/download/v7.4.3/lindera-ipadic-7.4.3.zip";
const SHA256: &str = "645f711b3e5f17deae814ffe64acbdb333b730122e5c1782d61d9c20eeccbc30";
const MOST: usize = 16 << 20;
const MOST_OPEN: u64 = 96 << 20;
const NAME: &str = "lindera-ipadic";
const IDLE: Duration = Duration::from_secs(600);
/// How long a failure to get it counts.
const AGAIN: Duration = Duration::from_secs(600);

pub(super) enum Dictionary {
    Ready(Arc<Reader>),
    /// It is on its way.
    Coming,
    /// It could not be had. The next try comes later.
    Away,
}

#[derive(Default)]
struct Held {
    reader: Option<Arc<Reader>>,
    used: Option<Instant>,
    coming: bool,
    failed: Option<Instant>,
}

static HELD: Mutex<Held> = Mutex::new(Held {
    reader: None,
    used: None,
    coming: false,
    failed: None,
});

fn held() -> std::sync::MutexGuard<'static, Held> {
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

/// The dictionary, or a start of getting it. This never waits for a download.
pub(super) fn get() -> Dictionary {
    let mut held = held();
    held.used = Some(Instant::now());
    if let Some(reader) = &held.reader {
        return Dictionary::Ready(reader.clone());
    }
    if held.coming {
        return Dictionary::Coming;
    }
    if held.failed.is_some_and(|at| at.elapsed() < AGAIN) {
        return Dictionary::Away;
    }
    held.coming = true;
    drop(held);
    tokio::spawn(async {
        let coming = Coming;
        let here = keep(open().await);
        drop(coming);
        if here {
            let_go().await;
        }
    });
    Dictionary::Coming
}

/// While this lives, the dictionary is on its way. A panic ends it too.
struct Coming;

impl Drop for Coming {
    fn drop(&mut self) {
        held().coming = false;
    }
}

/// Whether there is a dictionary now.
fn keep(found: anyhow::Result<Reader>) -> bool {
    let mut held = held();
    match found {
        Ok(reader) => {
            held.reader = Some(Arc::new(reader));
            held.failed = None;
            true
        }
        Err(error) => {
            tracing::warn!(error = format!("{error:#}"), "no dictionary for Japanese");
            held.failed = Some(Instant::now());
            false
        }
    }
}

/// Wait until nobody has used it for a while.
async fn let_go() {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let mut held = held();
        if held.used.is_none_or(|at| at.elapsed() >= IDLE) {
            held.reader = None;
            return;
        }
    }
}

async fn open() -> anyhow::Result<Reader> {
    let folder = crate::storage::dir("models/lyrics");
    let place = folder.join(format!("{NAME}-7.4.3"));
    if tokio::fs::try_exists(&place).await? {
        let here = place.clone();
        match tokio::task::spawn_blocking(move || Reader::open(&here)).await? {
            Ok(reader) => return Ok(reader),
            Err(error) => {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "damaged dictionary, fetching it again"
                );
                tokio::fs::remove_dir_all(&place).await?;
            }
        }
    }
    download(&folder, &place).await?;
    tokio::task::spawn_blocking(move || Reader::open(&place)).await?
}

async fn download(folder: &Path, place: &Path) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(folder).await?;
    // What is left behind here goes with this folder.
    let temp = tempfile::tempdir_in(folder)?;
    let zip = temp.path().join("dictionary.zip");
    crate::pinned::fetch(&crate::pinned::client()?, URL, MOST, SHA256, &zip).await?;
    let place = place.to_owned();
    tokio::task::spawn_blocking(move || {
        let opened = unpack(&zip, temp.path())?;
        // Another process may have been faster.
        std::fs::rename(opened, &place).or_else(|error| match place.exists() {
            true => Ok(()),
            false => Err(error),
        })?;
        Ok(())
    })
    .await?
}

/// The files of the dictionary, which all lie in one folder of the archive.
fn unpack(zip: &Path, folder: &Path) -> anyhow::Result<PathBuf> {
    let mut archive = zip::ZipArchive::new(std::fs::File::open(zip)?)?;
    let dest = folder.join(NAME);
    std::fs::create_dir(&dest)?;
    let mut left = MOST_OPEN;
    for number in 0..archive.len() {
        let file = archive.by_index(number)?;
        if file.is_dir() {
            continue;
        }
        let name = file.name()?;
        let name = name
            .strip_prefix(NAME)
            .and_then(|name| name.strip_prefix('/'))
            .filter(|name| !name.contains(['/', '\\']) && !name.starts_with('.'))
            .context("unexpected file in the dictionary")?
            .to_owned();
        let mut out = std::fs::File::create_new(dest.join(name))?;
        let size = std::io::copy(&mut file.take(left + 1), &mut out)?;
        ensure!(size <= left, "the dictionary is too large");
        left -= size;
    }
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn only_plain_files_of_its_own_folder_are_unpacked() {
        let write = |names: &[&str]| {
            let folder = tempfile::tempdir().unwrap();
            let path = folder.path().join("a.zip");
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
            for name in names {
                zip.start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                zip.write_all(b"x").unwrap();
            }
            zip.finish().unwrap();
            let found = unpack(&path, folder.path()).map(|dest| {
                let mut names: Vec<_> = std::fs::read_dir(dest)
                    .unwrap()
                    .map(|file| file.unwrap().file_name().into_string().unwrap())
                    .collect();
                names.sort();
                names
            });
            found.ok()
        };
        assert_eq!(
            write(&["lindera-ipadic/a.bin", "lindera-ipadic/NOTICE.txt"]).unwrap(),
            ["NOTICE.txt", "a.bin"]
        );
        for name in ["other/a", "lindera-ipadic/../a", "lindera-ipadic/b/a", "/a"] {
            assert!(write(&[name]).is_none(), "{name}");
        }
    }
}
