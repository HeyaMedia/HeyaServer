use futures_util::TryStreamExt;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use super::{
    ApiError,
    client::{Identity, Session, hidden, unauthorized},
};
use crate::{account, library::inventory::same_file};

#[derive(Serialize, JsonSchema)]
pub(super) struct Ticket {
    /// Resolve against the server origin. The ticket permits this file only.
    url: String,
    expires_in_seconds: u32,
}

pub(super) async fn ticket(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Ticket>, ApiError> {
    let token = account::token();
    let result = sqlx::query(
        "INSERT INTO file_ticket (digest,session_digest,file_id,stamp)
        SELECT $1,$2,f.id,f.stamp FROM library_file f JOIN library_access a USING(library_id)
        WHERE f.id=$3 AND a.account_id=$4 AND f.missing_since IS NULL AND NOT f.retired
          AND f.class IN ('primary','extra') AND NOT(f.probe ? 'error')
          AND f.probe->>'encrypted' IS DISTINCT FROM 'true'",
    )
    .bind(account::digest(&token))
    .bind(session.digest)
    .bind(id)
    .bind(session.user)
    .execute(&pool)
    .await
    .map_err(ApiError::unavailable)?;
    if result.rows_affected() == 0 {
        return Err(hidden());
    }
    Ok(Json(Ticket {
        url: format!("/v1/files/{id}/content?ticket={token}"),
        expires_in_seconds: 4 * 3600,
    }))
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct Access {
    ticket: Option<String>,
}

#[derive(sqlx::FromRow)]
pub(super) struct LocalFile {
    root_path: String,
    link_root: Option<String>,
    pub path: String,
    pub stamp: String,
    container: Option<String>,
}

pub(super) async fn open(file: &LocalFile) -> Result<(tokio::fs::File, PathBuf, u64), ApiError> {
    let changed = || ApiError::new(StatusCode::CONFLICT, "rescan_required");
    crate::library::smb::check_before_open(&file.root_path, &file.stamp)
        .await
        .map_err(|_| changed())?;
    let path = tokio::fs::canonicalize(PathBuf::from(&file.root_path).join(&file.path))
        .await
        .map_err(|_| changed())?;
    if !path.starts_with(&file.root_path)
        && !file.link_root.as_ref().is_some_and(|p| path.starts_with(p))
    {
        return Err(hidden());
    }
    let handle = tokio::fs::File::open(&path).await.map_err(|_| changed())?;
    let meta = handle.metadata().await.map_err(|_| changed())?;
    if !same_file(&path, &meta, &file.stamp) {
        return Err(changed());
    }
    let size = meta.len();
    Ok((handle, path, size))
}

/// Only scanned sidecars can be read here. Recheck both the grant and the file stamp.
pub(super) async fn artwork(
    session: super::client::Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Response, ApiError> {
    let file=sqlx::query_as::<_, LocalFile>(
        "SELECT l.root_path,l.link_root,f.path,f.stamp,NULL::text AS container
         FROM library_file f JOIN library l ON l.id=f.library_id JOIN library_access a ON a.library_id=l.id
         WHERE f.id=$1 AND a.account_id=$2 AND f.class='artwork' AND NOT f.retired
         AND f.missing_since IS NULL")
        .bind(id).bind(session.user).fetch_one(&pool).await?;
    let (mut reader, _, len) = open(&file).await?;
    if !(12..=16 * 1024 * 1024).contains(&len) {
        return Err(hidden());
    }
    let mut magic = [0; 12];
    reader.read_exact(&mut magic).await.map_err(|_| hidden())?;
    let mime = if magic.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if magic.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if magic.starts_with(b"RIFF") && &magic[8..] == b"WEBP" {
        "image/webp"
    } else if magic.starts_with(b"GIF8") {
        "image/gif"
    } else {
        return Err(hidden());
    };
    reader.rewind().await.map_err(|_| hidden())?;
    Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, len)
        .header("x-content-type-options", "nosniff")
        .body(Body::from_stream(ReaderStream::new(reader.take(len))))
        .map_err(ApiError::unavailable)
}

fn mime(path: &str, container: Option<&str>) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match (
        container.unwrap_or("").split(',').next().unwrap_or(""),
        ext.as_str(),
    ) {
        ("mov", "m4a" | "m4b") => "audio/mp4",
        ("mov", _) => "video/mp4",
        ("matroska", "webm") => "video/webm",
        ("matroska", _) => "video/x-matroska",
        ("mp3", _) => "audio/mpeg",
        ("flac", _) => "audio/flac",
        ("aac", _) => "audio/aac",
        ("wav", _) => "audio/wav",
        ("ogg", _) => "audio/ogg",
        (_, "pdf") => "application/pdf",
        (_, "epub") => "application/epub+zip",
        (_, "cbz") => "application/vnd.comicbook+zip",
        (_, "txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn range(value: &str, size: u64) -> Option<(u64, u64)> {
    if size == 0 {
        return None;
    }
    let (a, b) = value.strip_prefix("bytes=")?.split_once('-')?;
    if a.is_empty() {
        let n = b.parse::<u64>().ok()?;
        return (n > 0).then_some((size.saturating_sub(n), size - 1));
    }
    let start = a.parse::<u64>().ok()?;
    let end = if b.is_empty() {
        size - 1
    } else {
        b.parse::<u64>().ok()?.min(size - 1)
    };
    (start <= end).then_some((start, end))
}

#[derive(sqlx::FromRow)]
struct DeliveryFile {
    #[sqlx(flatten)]
    file: LocalFile,
    playback_id: Option<uuid::Uuid>,
}

pub(super) async fn content(
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(access): Query<Access>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let (credential, ticket) = if let Some(token) = access.ticket {
        (token, true)
    } else {
        let (scheme, token) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split_once(' '))
            .ok_or_else(unauthorized)?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Err(unauthorized());
        }
        (token.to_owned(), false)
    };
    if credential.len() != 64 {
        return Err(unauthorized());
    }
    let delivery: DeliveryFile = sqlx::query_as(
        "SELECT l.root_path,l.link_root,f.path,f.stamp,f.probe#>>'{format,format_name}' AS container,p.id playback_id
         FROM library_file f JOIN library l ON l.id=f.library_id JOIN library_access g ON g.library_id=l.id
         JOIN account a ON a.id=g.account_id JOIN login_session s ON s.account_id=a.id
         LEFT JOIN playback p ON $3 AND p.ticket=$2
         WHERE (p.id IS NULL OR p.plan->>'action'='direct') AND f.id=$1 AND f.missing_since IS NULL AND NOT f.retired
           AND f.class IN ('primary','extra') AND NOT(f.probe ? 'error')
           AND f.probe->>'encrypted' IS DISTINCT FROM 'true' AND a.enabled AND s.expires_at>now()
           AND (CASE WHEN $3 THEN EXISTS(SELECT FROM file_ticket t WHERE t.digest=$2 AND t.session_digest=s.digest
             AND t.file_id=f.id AND t.stamp=f.stamp AND t.expires_at>now()) ELSE s.digest=$2 END)")
        .bind(id).bind(account::digest(&credential)).bind(ticket).fetch_optional(&pool).await
        .map_err(ApiError::unavailable)?.ok_or_else(hidden)?;
    let file = delivery.file;
    let (mut handle, _, size) = open(&file).await?;
    let mut builder = Response::builder()
        .header(header::ACCEPT_RANGES, "bytes")
        .header(
            header::CONTENT_TYPE,
            mime(&file.path, file.container.as_deref()),
        )
        .header("x-content-type-options", "nosniff");
    let length = if let Some(raw) = headers.get(header::RANGE) {
        let Some((start, end)) = raw.to_str().ok().and_then(|v| range(v, size)) else {
            return Ok((
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{size}"))],
            )
                .into_response());
        };
        handle
            .seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(|_| ApiError::new(StatusCode::CONFLICT, "rescan_required"))?;
        builder = builder
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
        end - start + 1
    } else {
        size
    };
    let reader = super::traffic::Transfer::new(handle.take(length));
    let stream = ReaderStream::with_capacity(reader, 64 * 1024);
    // HEAD does not poll the stream. Count bytes as they leave the reader,
    // and stop a long response if the player or an administrator revokes it.
    let body = if let Some(id) = delivery.playback_id {
        Body::from_stream(futures_util::stream::try_unfold(
            (stream, pool, 0_i64, 0_u64, Instant::now()),
            move |(mut stream, pool, mut pending, mut sent, mut since)| async move {
                let Some(bytes) = stream.try_next().await? else {
                    return Ok::<_, std::io::Error>(None);
                };
                sent += bytes.len() as u64;
                pending += bytes.len() as i64;
                if sent == length || pending >= 4 << 20 || since.elapsed() >= Duration::from_secs(1)
                {
                    let updated=sqlx::query("UPDATE playback p SET delivered_bytes=delivered_bytes+$2,last_read_at=now()
                        FROM file_ticket t JOIN login_session s ON s.digest=t.session_digest
                        JOIN account a ON a.id=s.account_id JOIN library_file f ON f.id=t.file_id
                        JOIN library_access g ON g.account_id=a.id AND g.library_id=f.library_id
                        WHERE p.id=$1 AND p.ticket=t.digest AND a.enabled AND s.expires_at>now() AND t.expires_at>now()
                        AND f.stamp=t.stamp AND NOT f.retired AND f.missing_since IS NULL")
                        .bind(id).bind(pending).execute(&pool).await.map_err(std::io::Error::other)?;
                    if updated.rows_affected() == 0 {
                        return Err(std::io::Error::other("playback ended"));
                    }
                    pending = 0;
                    since = Instant::now();
                }
                Ok(Some((bytes, (stream, pool, pending, sent, since))))
            },
        ))
    } else {
        Body::from_stream(stream)
    };
    builder
        .header(header::CONTENT_LENGTH, length)
        .body(body)
        .map_err(ApiError::unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_ranges() {
        for (request, expected) in [
            ("bytes=1-3", Some((1, 3))),
            ("bytes=0-99", Some((0, 8))),
            ("bytes=-2", Some((7, 8))),
            ("bytes=5-", Some((5, 8))),
            ("bytes=-0", None),
            ("bytes=4-1", None),
            ("bytes=9-", None),
            ("bytes=0-1,4-5", None),
        ] {
            assert_eq!(range(request, 9), expected);
        }
        assert_eq!(range("bytes=0-", 0), None);
    }
}
