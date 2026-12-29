//! Everything Heya keeps for itself lives under one directory:
//! `HEYA_DATA_DIR`, or `.data` in the working directory.
use std::{path::PathBuf, sync::LazyLock};

static ROOT: LazyLock<PathBuf> = LazyLock::new(|| {
    let root = std::env::var_os("HEYA_DATA_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| PathBuf::from(".data"), PathBuf::from);
    // Resolve once so a later change of directory cannot move the data.
    std::path::absolute(&root).unwrap_or(root)
});

/// A directory under the data root. Callers create it when they use it.
pub fn dir(name: &str) -> PathBuf {
    ROOT.join(name)
}
