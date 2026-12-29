//! Logs that an app sends after it failed. They lie in `app-reports` in the data
//! directory, for the administrator. The app writes them, so they can name
//! titles and addresses, and none of it goes to the log of the server.

use std::{
    io::{self, Write},
    path::Path,
};

use axum::{Json, body::Bytes};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    answer::{Answer, Refusal},
    session::Caller,
};

const LARGEST: usize = 1024 * 1024;
const KEPT: usize = 20;

pub(super) async fn keep(_: Caller, body: Bytes) -> Answer<Json<Value>> {
    if body.is_empty() || body.len() > LARGEST {
        return Err(Refusal::Invalid("request"));
    }
    let kept =
        tokio::task::spawn_blocking(move || save(&crate::storage::dir("app-reports"), &body));
    match kept.await {
        Ok(Ok(name)) => {
            tracing::info!(target: "heya::http::jellyfin::reports", name, "kept the report of an app");
            Ok(Json(json!({"FileName": name})))
        }
        Ok(Err(error)) => {
            tracing::warn!(target: "heya::http::jellyfin::reports", %error, "could not keep the report of an app");
            Err(Refusal::Unavailable)
        }
        Err(_) => Err(Refusal::Unavailable),
    }
}

/// Write one report and remove the oldest ones. Returns the name of the file.
fn save(dir: &Path, report: &[u8]) -> io::Result<String> {
    std::fs::create_dir_all(dir)?;
    // The name starts with the time, so the names are in order.
    let name = format!("{}.log", Uuid::now_v7().simple());
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(dir.join(&name))?.write_all(report)?;

    let mut names: Vec<_> = std::fs::read_dir(dir)?
        .filter_map(|entry| Some(entry.ok()?.file_name()))
        .filter(|name| Path::new(name).extension().is_some_and(|end| end == "log"))
        .collect();
    names.sort_unstable();
    for old in names.iter().rev().skip(KEPT) {
        match std::fs::remove_file(dir.join(old)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_reports_stay() {
        let dir = std::env::temp_dir().join(format!("heya-reports-{}", Uuid::now_v7()));
        let names: Vec<_> = (0..KEPT + 3)
            .map(|n| save(&dir, n.to_string().as_bytes()).unwrap())
            .collect();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), KEPT);
        assert!(!dir.join(&names[2]).exists());
        assert_eq!(std::fs::read(dir.join(&names[3])).unwrap(), b"3");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
