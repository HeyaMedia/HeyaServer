use anyhow::{Result, ensure};

/// The value of a variable, or what is in the file that `NAME_FILE` names, as
/// container secrets are given. An empty one counts as none.
pub fn secret(name: &str) -> Result<Option<String>> {
    let set = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let file = format!("{name}_FILE");
    let Some(path) = set(&file) else {
        return Ok(set(name));
    };
    ensure!(set(name).is_none(), "Set {name} or {file}, not both.");
    let text = std::fs::read_to_string(&path)
        .map_err(|error| anyhow::anyhow!("{file}: {path} cannot be read by {}: {error}", me()))?;
    let text = text.trim_end_matches(['\r', '\n']);
    ensure!(!text.is_empty(), "{file}: {path} is empty.");
    Ok(Some(text.to_owned()))
}

/// Who this process is, for a message about a folder that it may not use.
pub fn me() -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(own) = std::fs::metadata("/proc/self") {
            return format!("user {}", own.uid());
        }
    }
    "the user that runs Heya".into()
}

static DEVELOPMENT: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    matches!(
        std::env::var("HEYA_DEVELOPMENT").as_deref(),
        Ok("true" | "1")
    )
});

/// Whether this is a second server on the database of a running one. It answers
/// requests, but starts no work of its own, writes to no other service and
/// stores no file that a row would name: the running server has another disk.
pub fn development() -> bool {
    *DEVELOPMENT
}

/// Refuse to store a file that only this computer would have.
pub fn keeps_files() -> anyhow::Result<()> {
    anyhow::ensure!(
        !development(),
        "a development server stores no files for the database of another server"
    );
    Ok(())
}

/// Service tests that watch several successive maintenance passes need not
/// wait a minute between them. The work and its due dates stay unchanged.
pub fn pass_interval(normal: std::time::Duration) -> std::time::Duration {
    if cfg!(debug_assertions) && std::env::var_os("HEYA_TEST_FAST_PASSES").is_some() {
        normal.min(std::time::Duration::from_millis(250))
    } else {
        normal
    }
}
