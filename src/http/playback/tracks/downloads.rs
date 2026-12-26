//! Downloaded subtitles. Each one is a WebVTT file in the data folder, named by
//! its content, and a `file_streams` row of the media file. Every account that
//! can see the media file can play it. Nothing is written to a library path.
use std::{
    collections::HashSet,
    io::Write,
    path::{Path as FsPath, PathBuf},
    sync::{LazyLock, Mutex},
};

use aide::axum::{ApiRouter, routing::delete_with};
use axum::{
    extract::{Path, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

use super::super::{ApiError, Result, Session, hidden, live, protected, render, saved};
use super::{ExternalSubtitle, Track, external_track_id, label};

/// The most downloads that one media file keeps.
const PER_FILE: i64 = 32;

pub(super) fn directory() -> PathBuf {
    crate::storage::dir("subtitles")
}

/// The download that a subtitle track comes from.
#[derive(Clone, Serialize, JsonSchema)]
#[schemars(rename = "DownloadedSubtitle")]
pub(in crate::http::playback) struct Downloaded {
    /// Delete it with `DELETE /v1/files/{file}/subtitles/{id}`.
    id: Uuid,
    provider: String,
    /// The provider's release name.
    release: Option<String>,
    hearing_impaired: bool,
    /// This account can delete it.
    removable: bool,
}

// Tracks that left the list: deleted, or their file is gone. A player can still
// ask for one while it seeks or changes quality. That means Off, not an error.
static GONE: LazyLock<Mutex<HashSet<i32>>> = LazyLock::new(Mutex::default);

pub(super) fn gone(track: i32) -> bool {
    GONE.lock().unwrap().contains(&track)
}

fn forget(track: i32) {
    let mut gone = GONE.lock().unwrap();
    if gone.len() >= 4096 {
        gone.clear();
    }
    gone.insert(track);
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    name: String,
    language: Option<String>,
    release: Option<String>,
    provider: Option<String>,
    forced: bool,
    hearing_impaired: bool,
    removable: bool,
    stamp: String,
}

// The list and the reader both require the account's current grant.
const ROWS: &str = "
    SELECT stream.id,stream.external_path AS name,stream.language,stream.title AS release,
        stream.provider,stream.is_forced AS forced,stream.hearing_impaired,
        (a.is_admin OR stream.downloaded_by IS NOT DISTINCT FROM a.id) AS removable,
        f.content_stamp AS stamp
    FROM file_streams stream JOIN library_files f ON f.id=stream.file_id
    JOIN library_paths root ON root.id=f.library_path_id JOIN libraries l ON l.id=root.library_id
    JOIN library_access g ON g.library_id=l.id JOIN accounts a ON a.id=g.account_id
    WHERE f.id=$1 AND a.id=$2 AND NOT a.disabled AND l.removed_at IS NULL AND f.status='ok'
      AND (a.max_age IS NULL OR age_allows_file(a.id,f.id))
      AND f.class IN ('primary','extra') AND stream.kind='subtitle' AND stream.source='download'";

/// A stored file, when it is a regular file within the sidecar limit.
async fn open(name: &str) -> Option<crate::library::volume::File> {
    use crate::library::volume::{Kind, Volume};
    // A volume compares real paths, and the data directory may be behind a link.
    let root = tokio::fs::canonicalize(directory()).await.ok()?;
    let volume = Volume::local(root.to_str()?, None);
    let name = FsPath::new(name);
    let stat = volume.stat(name).await.ok()?;
    if stat.kind != Kind::File || !(1..=render::MAX_SIDECAR).contains(&stat.size) {
        return None;
    }
    volume.checked(name, &volume.stamp(name, &stat)).await.ok()
}

pub(super) async fn listing(
    pool: &PgPool,
    account: Uuid,
    file: Uuid,
) -> Result<Vec<(Track, ExternalSubtitle)>> {
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{ROWS} ORDER BY stream.hearing_impaired,stream.id"
    )))
    .bind(file)
    .bind(account)
    .fetch_all(pool)
    .await?;
    let mut tracks = Vec::new();
    for row in rows {
        let id = external_track_id(row.id);
        // A lost file hides its track. The row stays, so a restored file returns.
        if open(&row.name).await.is_none() {
            forget(id);
            continue;
        }
        let language = row.language.unwrap_or_else(|| "und".into());
        let provider = row.provider.unwrap_or_default();
        let mut name = label(&language).to_owned();
        if provider == "opensubtitles" {
            name.push_str(" · OpenSubtitles");
        }
        if row.hearing_impaired {
            name.push_str(" · SDH");
        }
        if row.forced {
            name.push_str(" · Forced");
        }
        tracks.push((
            Track {
                commentary: false,
                hearing_impaired: row.hearing_impaired,
                channels: None,
                id,
                language,
                label: name,
                codec: "webvtt".into(),
                default: false,
                forced: row.forced,
                external: true,
                selected: false,
                downloaded: Some(Downloaded {
                    id: row.id,
                    provider,
                    release: row.release,
                    hearing_impaired: row.hearing_impaired,
                    removable: row.removable,
                }),
            },
            ExternalSubtitle {
                file_id: row.id,
                revision: row.stamp,
            },
        ));
    }
    Ok(tracks)
}

/// The WebVTT of a download. `None` when the selection is not a download.
pub(super) async fn delivery(
    pool: &PgPool,
    account: Uuid,
    file: Uuid,
    selection: &ExternalSubtitle,
) -> Result<Option<Vec<u8>>> {
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!("{ROWS} AND stream.id=$3")))
        .bind(file)
        .bind(account)
        .bind(selection.file_id)
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.stamp != selection.revision {
        return Err(ApiError::new(StatusCode::CONFLICT, "rescan_required"));
    }
    let reader = open(&row.name).await.ok_or_else(hidden)?;
    let len = reader.size();
    let mut bytes = Vec::new();
    reader
        .take(render::MAX_SIDECAR + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(ApiError::unavailable)?;
    if bytes.len() as u64 != len {
        return Err(hidden());
    }
    Ok(Some(bytes))
}

/// The download of this file at the provider, if the media file has it already
/// and it still is on the disk.
pub(super) async fn kept(pool: &PgPool, file: Uuid, remote: i64) -> Result<Option<Uuid>> {
    let row: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT id,external_path FROM file_streams
         WHERE file_id=$1 AND source='download' AND provider=$2 AND provider_file=$3 LIMIT 1",
    )
    .bind(file)
    .bind(super::opensubtitles::NAME)
    .bind(remote)
    .fetch_optional(pool)
    .await?;
    let Some((id, name)) = row else {
        return Ok(None);
    };
    Ok(open(&name).await.map(|_| id))
}

/// Whether the media file can keep one more download.
pub(super) async fn room(pool: &PgPool, file: Uuid) -> Result<bool> {
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM file_streams WHERE file_id=$1 AND source='download'",
    )
    .bind(file)
    .fetch_one(pool)
    .await?;
    Ok(kept < PER_FILE)
}

/// Serialize writers and the sweep, in this process and in the worker. The lock
/// ends with the transaction.
async fn lock(conn: &mut PgConnection) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('heya.subtitles',0))")
        .execute(conn)
        .await?;
    Ok(())
}

/// Write the file whole, under a name from its content, and return the name.
/// Insert its row in the same transaction, which holds off the sweep.
pub(super) async fn store(conn: &mut PgConnection, data: Vec<u8>) -> Result<String> {
    crate::runtime::keeps_files().map_err(ApiError::unavailable)?;
    lock(conn).await?;
    tokio::task::spawn_blocking(move || -> std::io::Result<String> {
        let name = format!("{}.vtt", hex::encode(Sha256::digest(&data)));
        let root = directory();
        std::fs::create_dir_all(&root)?;
        let mut temp = tempfile::NamedTempFile::new_in(&root)?;
        temp.write_all(&data)?;
        temp.as_file().sync_all()?;
        temp.persist(root.join(&name))
            .map_err(|error| error.error)?;
        Ok(name)
    })
    .await
    .map_err(ApiError::unavailable)?
    .map_err(ApiError::unavailable)
}

/// Remove stored files that no row names: after a delete, or when the media file
/// or its library left the database.
pub(crate) async fn sweep(pool: &PgPool) -> anyhow::Result<u64> {
    let mut tx = pool.begin().await?;
    lock(&mut tx).await?;
    let kept: HashSet<String> =
        sqlx::query_scalar("SELECT external_path FROM file_streams WHERE source='download'")
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
    let removed = tokio::task::spawn_blocking(move || -> std::io::Result<u64> {
        let entries = match std::fs::read_dir(directory()) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };
        let mut removed = 0;
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            // Only the names that Heya writes here, and interrupted writes.
            if (name.ends_with(".vtt") || name.starts_with(".tmp"))
                && !kept.contains(name)
                && entry.file_type()?.is_file()
            {
                std::fs::remove_file(entry.path())?;
                removed += 1;
            }
        }
        Ok(removed)
    })
    .await??;
    tx.commit().await?;
    Ok(removed)
}

#[derive(Deserialize, JsonSchema)]
struct Stored {
    id: Uuid,
    subtitle: Uuid,
}

pub(in crate::http::playback) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/files/{id}/subtitles/{subtitle}",
        delete_with(delete, |op| {
            protected(op)
                .id("deleteSubtitle")
                .tag("Playback")
                .summary("Delete a downloaded subtitle")
                .description("Allowed to an administrator and to the account that downloaded it.")
                .response::<204, ()>()
        }),
    )
}

async fn delete(
    session: Session,
    State(pool): State<PgPool>,
    Path(Stored { id, subtitle }): Path<Stored>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    let downloader: Option<Uuid> = sqlx::query_scalar(
        "SELECT stream.downloaded_by
         FROM file_streams stream JOIN library_files f ON f.id=stream.file_id
         JOIN library_paths root ON root.id=f.library_path_id
         JOIN libraries l ON l.id=root.library_id
         WHERE stream.id=$1 AND f.id=$2 AND stream.source='download' AND l.removed_at IS NULL
           AND ($4 OR EXISTS (SELECT FROM library_access g
                WHERE g.library_id=l.id AND g.account_id=$3))
         FOR UPDATE OF stream",
    )
    .bind(subtitle)
    .bind(id)
    .bind(session.user)
    .bind(session.admin)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(hidden)?;
    if !session.admin && downloader != Some(session.user) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "not_permitted"));
    }
    // A stream that shows it keeps playing. Without this, the row would take
    // its playback sessions with it.
    sqlx::query(
        "UPDATE playback_sessions SET subtitle_stream_id=NULL,subtitle_codec=NULL
         WHERE subtitle_stream_id=$1",
    )
    .bind(subtitle)
    .execute(&mut *tx)
    .await?;
    saved::drop_subtitle(&mut tx, subtitle).await?;
    sqlx::query("DELETE FROM file_streams WHERE id=$1")
        .bind(subtitle)
        .execute(&mut *tx)
        .await?;
    if session.admin {
        crate::db::audit(&mut tx, Some(session.user), "subtitle.deleted", subtitle).await?;
    }
    tx.commit().await?;
    forget(external_track_id(subtitle));
    live::drop_subtitle(subtitle);
    if let Err(error) = sweep(&pool).await {
        tracing::warn!(%error, "could not remove a deleted subtitle file");
    }
    Ok(StatusCode::NO_CONTENT)
}
