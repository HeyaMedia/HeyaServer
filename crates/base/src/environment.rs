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
