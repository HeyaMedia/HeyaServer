use anyhow::Result;
use sqlx::PgPool;
use std::path::Path;
use uuid::Uuid;

/// Remove the slots of files that no library has any more, and those of the
/// earlier naming, which lay in the folder itself.
pub async fn sweep_cache(pool: &PgPool) -> Result<usize> {
    sweep(pool, &crate::storage::dir("markers")).await
}

fn slot(name: &str) -> Option<&str> {
    name.strip_prefix("fingerprint-")
        .or_else(|| name.strip_prefix("credits-"))?
        .strip_suffix(".bin")
}

async fn entries(folder: &Path) -> Result<Vec<tokio::fs::DirEntry>> {
    let mut read = match tokio::fs::read_dir(folder).await {
        Ok(read) => read,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut entries = Vec::new();
    while let Some(entry) = read.next_entry().await? {
        entries.push(entry);
    }
    Ok(entries)
}

pub async fn sweep(pool: &PgPool, folder: &Path) -> Result<usize> {
    let mut removed = 0;
    // One folder of slots at a time, so that few names are held at once.
    for entry in entries(folder).await? {
        if !entry.file_type().await?.is_dir() {
            // Other files of the folder, such as the list of anime, stay.
            if entry.file_name().to_str().and_then(slot).is_some() {
                tokio::fs::remove_file(entry.path()).await?;
                removed += 1;
            }
            continue;
        }
        let mut slots = Vec::new();
        for file in entries(&entry.path()).await? {
            let name = file.file_name();
            if let Some(id) = name
                .to_str()
                .and_then(slot)
                .and_then(|id| Uuid::try_parse(id).ok())
            {
                slots.push((id, file.path()));
            }
        }
        if slots.is_empty() {
            continue;
        }
        // A missing file keeps its slot: it may come back as it was.
        let ids: Vec<Uuid> = slots.iter().map(|slot| slot.0).collect();
        let gone: std::collections::HashSet<Uuid> = sqlx::query_scalar(
            "SELECT u.id FROM unnest($1::uuid[]) u(id)
             WHERE NOT EXISTS(SELECT FROM library_files f WHERE f.id=u.id)",
        )
        .bind(&ids)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
        for (id, file) in slots {
            if gone.contains(&id) {
                tokio::fs::remove_file(file).await?;
                removed += 1;
            }
        }
    }
    Ok(removed)
}
