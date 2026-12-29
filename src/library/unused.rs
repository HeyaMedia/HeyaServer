//! What Heya made for files and titles that no library has any more: seek
//! previews and indexes, loudness curves and converted subtitles. Only its own
//! data directory is cleaned here. What it wrote beside the media is counted.
//! Pictures, fingerprints and uploads are swept by the hourly `cleanup`.
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::Result;
use sqlx::PgPool;
use uuid::Uuid;

/// A file that was made this recently may not be in the database yet.
const NEW: Duration = Duration::from_secs(24 * 60 * 60);

/// One kind of data that nothing needs.
struct Found {
    kind: &'static str,
    paths: Vec<PathBuf>,
}

/// The entries of a folder that were not made just now. None when it is not there.
fn old_entries(folder: &Path) -> std::io::Result<Vec<PathBuf>> {
    let listing = match std::fs::read_dir(folder) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let now = SystemTime::now();
    let mut found = Vec::new();
    for entry in listing {
        let entry = entry?;
        let made = entry.metadata()?.modified()?;
        if now.duration_since(made).is_ok_and(|age| age > NEW) {
            found.push(entry.path());
        }
    }
    Ok(found)
}

fn name(path: &Path) -> &str {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
}

async fn listed(folder: &'static str) -> Result<Vec<PathBuf>> {
    let folder = crate::storage::dir(folder);
    Ok(tokio::task::spawn_blocking(move || old_entries(&folder)).await??)
}

async fn find(pool: &PgPool) -> Result<Vec<Found>> {
    // Read after the folders, so that a file that was added meanwhile is known.
    let curves = listed("waveforms/v2").await?;
    let subtitles = listed("styled-subtitles").await?;
    let previews = crate::http::prepared::unused(pool).await?;
    // The row of a missing file counts: it may come back as it was.
    let files: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id,content_stamp FROM library_files WHERE class IN ('primary','extra')",
    )
    .fetch_all(pool)
    .await?;
    let ids: HashSet<Uuid> = files.iter().map(|file| file.0).collect();
    let texts: HashSet<String> = files
        .iter()
        .map(|(id, stamp)| crate::http::styled_name(*id, stamp))
        .collect();
    let curves = curves.into_iter().filter(|path| {
        // `<file>-<version>`
        let id = name(path).get(..36).and_then(|id| Uuid::try_parse(id).ok());
        id.is_some_and(|id| !ids.contains(&id))
    });
    let subtitles = subtitles.into_iter().filter(|path| {
        let name = name(path);
        name.len() == 64 && !texts.contains(name)
    });
    Ok(vec![
        Found {
            kind: "seek_previews",
            paths: previews,
        },
        Found {
            kind: "loudness_curves",
            paths: curves.collect(),
        },
        Found {
            kind: "converted_subtitles",
            paths: subtitles.collect(),
        },
        Found {
            // An earlier version wrote them for an administrator to read.
            kind: "scan_reports",
            paths: listed("scan-reports").await?,
        },
    ])
}

/// The files and bytes at these paths, and with `remove` they are gone.
fn measure(paths: &[PathBuf], remove: bool) -> (i64, i64) {
    let mut total = (0, 0);
    for path in paths {
        let mut own = (0, 0);
        for entry in walkdir::WalkDir::new(path).into_iter().flatten() {
            if let Ok(meta) = entry.metadata()
                && meta.is_file()
            {
                own.0 += 1;
                own.1 += meta.len() as i64;
            }
        }
        if remove {
            let gone = if path.is_dir() {
                std::fs::remove_dir_all(path)
            } else {
                std::fs::remove_file(path)
            };
            if let Err(error) = gone {
                tracing::warn!(%error, "could not remove unused data");
                continue;
            }
        }
        total.0 += own.0;
        total.1 += own.1;
    }
    total
}

/// Details, pictures and previews that Heya wrote beside media that is gone,
/// with everything in their folder. They stay: only their number is told.
const BESIDE: &str = "SELECT count(*),coalesce(sum(s.size_bytes),0)::bigint FROM file_operations s
    CROSS JOIN LATERAL (SELECT CASE WHEN s.path LIKE '%/%'
        THEN regexp_replace(s.path,'/[^/]*$','') ELSE '' END COLLATE \"C\" AS folder) d
    WHERE s.operation='save' AND s.finished_at IS NOT NULL AND d.folder<>'' AND s.original_sha256 IS NULL
      AND NOT EXISTS (SELECT FROM library_files v WHERE v.library_path_id=s.library_path_id
          AND v.status<>'missing' AND v.class IN ('primary','extra')
          AND v.path>=d.folder||'/' AND v.path<d.folder||'0')";

/// Count what nothing needs, and with `remove` delete it. Returns the files and
/// bytes that are gone.
pub async fn run(pool: &PgPool, remove: bool) -> Result<(i64, i64)> {
    let mut gone = (0, 0);
    let mut kinds = Vec::new();
    for Found { kind, paths } in find(pool).await? {
        let (files, bytes) = tokio::task::spawn_blocking(move || measure(&paths, remove)).await?;
        if remove {
            gone.0 += files;
            gone.1 += bytes;
            kinds.push((kind, 0, 0));
        } else {
            kinds.push((kind, files, bytes));
        }
    }
    let (files, bytes): (i64, i64) = sqlx::query_as(BESIDE).fetch_one(pool).await?;
    kinds.push(("beside_media", files, bytes));
    let mut tx = pool.begin().await?;
    for (kind, files, bytes) in kinds {
        sqlx::query(
            "INSERT INTO unused_data(kind,files,bytes) VALUES($1,$2,$3)
             ON CONFLICT(kind) DO UPDATE SET files=excluded.files,bytes=excluded.bytes,counted_at=now()",
        )
        .bind(kind)
        .bind(files)
        .bind(bytes)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(gone)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_was_named_is_removed() {
        let folder = tempfile::tempdir().unwrap();
        let (own, other) = (folder.path().join("own"), folder.path().join("other"));
        for path in [&own, &other] {
            std::fs::create_dir(path).unwrap();
            std::fs::write(path.join("1.vtt"), "text").unwrap();
        }
        // What was made just now is not looked at.
        assert!(old_entries(folder.path()).unwrap().is_empty());
        assert_eq!(measure(std::slice::from_ref(&own), false), (1, 4));
        assert!(own.exists());
        assert_eq!(measure(std::slice::from_ref(&own), true), (1, 4));
        assert!(!own.exists() && other.exists());
    }
}
