use futures_util::TryStreamExt;
use std::time::{Duration, Instant};

use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::{ReaderStream, StreamReader};
use uuid::Uuid;

use super::{
    ApiError,
    client::{Identity, Session, hidden, unauthorized},
};
use crate::{
    account,
    library::volume::{self, MediaInput, Purpose, Volume, range},
};

// Shared by token reads, bearer playback checks, and transition locking.
macro_rules! active_ticket {
    ($select:literal, $filter:literal $(, $joins:literal)?) => {
        concat!(
            $select,
            " FROM playback_sessions p
            JOIN account_sessions s ON s.id=p.account_session_id AND s.account_id=p.account_id
            JOIN accounts a ON a.id=s.account_id
            JOIN library_files f ON f.id=p.file_id
            JOIN library_paths root ON root.id=f.library_path_id
            JOIN libraries l ON l.id=root.library_id
            JOIN library_access g ON g.account_id=a.id AND g.library_id=l.id
            LEFT JOIN file_streams v ON v.id=p.video_stream_id AND v.file_id=f.id AND v.kind='video' AND v.source='embedded'
            LEFT JOIN file_streams au ON au.id=p.audio_stream_id AND au.file_id=f.id AND au.kind='audio' AND au.source='embedded'
            LEFT JOIN file_streams sub ON sub.id=p.subtitle_stream_id AND sub.file_id=f.id AND sub.kind='subtitle'
            LEFT JOIN library_files sidecar ON sub.source='sidecar' AND sidecar.library_path_id=f.library_path_id
                AND sidecar.path=sub.external_path AND sidecar.class='sidecar' AND sidecar.status='ok'
            LEFT JOIN LATERAL (SELECT CASE sub.source WHEN 'download' THEN f.content_stamp
                WHEN 'sidecar' THEN sidecar.content_stamp END AS stamp) subtitle ON true ",
            $($joins,)?
            " WHERE p.expires_at>clock_timestamp() AND p.file_stamp=f.content_stamp
              AND s.expires_at>clock_timestamp() AND s.revoked_at IS NULL AND NOT a.disabled
              AND l.removed_at IS NULL AND f.status='ok' AND f.class IN ('primary','extra')
              AND (a.max_age IS NULL OR age_allows_file(a.id,f.id))
              AND (p.video_stream_id IS NULL OR v.id IS NOT NULL)
              AND (p.audio_stream_id IS NULL OR au.id IS NOT NULL)
              AND (p.subtitle_stream_id IS NULL OR sub.id IS NOT NULL)
              AND (sub.source IS DISTINCT FROM 'sidecar' OR sidecar.id IS NOT NULL)
              AND (p.entity_id IS NULL OR EXISTS (
                  SELECT FROM entity_files link JOIN entities e ON e.id=link.entity_id
                  WHERE link.file_id=f.id AND e.id=p.entity_id AND e.library_id=l.id AND e.available)) ",
            $filter,
        )
    };
}
pub(super) use active_ticket;

#[derive(Serialize, JsonSchema)]
pub(super) struct Ticket {
    /// Resolve against the server origin. The ticket permits this file only.
    url: String,
    expires_in_seconds: u32,
}

/// Refuse the original of a file that the account may only have in a lower
/// quality. Ask after checking that the file is open to the account at all.
pub(super) async fn check_original(
    conn: &mut sqlx::PgConnection,
    rights: &crate::rights::Rights,
    file: Uuid,
) -> Result<(), ApiError> {
    if crate::rights::original_allowed_on(conn, rights, file)
        .await
        .map_err(ApiError::unavailable)?
    {
        Ok(())
    } else {
        Err(ApiError::new(StatusCode::FORBIDDEN, "quality_not_allowed"))
    }
}

pub(super) async fn ticket(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Ticket>, ApiError> {
    let token = account::token();
    let mut tx = crate::db::begin_unsynced(&pool).await?;
    let expires_in_seconds = issue(
        &mut tx,
        &session,
        id,
        &account::digest(&token),
        Sends::Original,
    )
    .await?;
    tx.commit().await?;
    Ok(Json(Ticket {
        url: format!("/v1/files/{id}/content?ticket={token}"),
        expires_in_seconds: expires_in_seconds as u32,
    }))
}

/// What a ticket is for.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Sends {
    Original,
    /// A smaller copy, within the limits of the account.
    Copy,
}

/// The digest of the ticket that this sign-in has for a file, or of a new one.
/// It is for players that do not know tickets, and ask for many parts of a file
/// at once. All of them share one. The caller sends a smaller copy with `Copy`,
/// also when the original is above the limits of the account.
pub(super) async fn standing_ticket(
    pool: &PgPool,
    session: &Session,
    id: Uuid,
    sends: Sends,
) -> Result<Vec<u8>, ApiError> {
    const FIND: &str = "SELECT p.ticket_hash FROM playback_sessions p
         JOIN library_files f ON f.id=p.file_id AND f.content_stamp=p.file_stamp
         WHERE p.account_session_id=$1 AND p.account_id=$2 AND p.file_id=$3 AND p.mode='direct'
           AND p.container IS NULL AND p.expires_at>clock_timestamp()+interval '1 minute'
           AND EXISTS (SELECT FROM accounts a WHERE a.id=p.account_id
               AND (a.max_age IS NULL OR age_allows_file(a.id,f.id)))
         ORDER BY p.created_at DESC LIMIT 1";
    let find = || {
        sqlx::query_scalar::<_, Vec<u8>>(FIND)
            .bind(session.id)
            .bind(session.user)
            .bind(id)
    };
    if sends == Sends::Original {
        // The ticket that is there can be the one of a copy.
        let mut conn = pool.acquire().await?;
        check_original(&mut conn, &session.rights, id).await?;
    }
    if let Some(found) = find().fetch_optional(pool).await? {
        return Ok(found);
    }
    let mut tx = crate::db::begin_unsynced(pool).await?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('heya.standing_ticket:'||$1::text||$2::text,0))",
    )
    .bind(session.id)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    // Another part may have made it while this one waited.
    if let Some(found) = find().fetch_optional(&mut *tx).await? {
        return Ok(found);
    }
    let digest = account::digest(&account::token());
    issue(&mut tx, session, id, &digest, sends).await?;
    tx.commit().await?;
    Ok(digest)
}

/// Store a ticket for a file, within what the account may do now. Returns the
/// seconds until it ends.
async fn issue(
    tx: &mut sqlx::PgConnection,
    session: &Session,
    id: Uuid,
    digest: &[u8],
    sends: Sends,
) -> Result<i32, ApiError> {
    if !crate::rights::stream_free(tx, &session.rights, session.id, id).await? {
        return Err(ApiError::new(StatusCode::CONFLICT, "stream_limit"));
    }
    // The limits must still be the ones of the request, until the ticket exists.
    // The account row is locked first, as in a change of the limits.
    if !crate::rights::unchanged(tx, &session.rights).await? {
        return Err(ApiError::new(StatusCode::CONFLICT, "playback_changed"));
    }
    let expires_in_seconds: i32 = sqlx::query_scalar(
        "INSERT INTO playback_sessions (id,account_id,account_session_id,file_id,ticket_hash,file_stamp,expires_at,mode,outside)
         SELECT $1,s.account_id,s.id,f.id,$2,f.content_stamp,least(s.expires_at,now()+interval '4 hours'),'direct',$6
         FROM library_files f JOIN library_paths root ON root.id=f.library_path_id
         JOIN libraries l ON l.id=root.library_id
         JOIN library_access g ON g.library_id=l.id
         JOIN account_sessions s ON s.account_id=g.account_id
         JOIN accounts a ON a.id=s.account_id
         WHERE f.id=$3 AND s.id=$4 AND s.token_hash=$5 AND s.revoked_at IS NULL
           AND s.expires_at>clock_timestamp() AND NOT a.disabled AND l.removed_at IS NULL
           AND f.status='ok' AND f.class IN ('primary','extra')
           AND (a.max_age IS NULL OR age_allows_file(a.id,f.id))
         RETURNING floor(extract(epoch FROM expires_at-created_at))::integer",
    )
    .bind(Uuid::now_v7())
    .bind(digest)
    .bind(id)
    .bind(session.id)
    .bind(&session.digest)
    .bind(session.rights.from_outside)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(hidden)?;
    if sends == Sends::Original {
        // The file is open to the account. Is the original within its limits?
        check_original(tx, &session.rights, id).await?;
    }
    Ok(expires_in_seconds)
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct Release {
    /// The `ticket` value of the URL to give back.
    ticket: String,
}

/// End a ticket of this sign-in before it expires. A ticket that is gone or
/// belongs to another sign-in gets the same answer and stays as it is.
pub(super) async fn release(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(release): Query<Release>,
) -> Result<StatusCode, ApiError> {
    sqlx::query(
        "DELETE FROM playback_sessions WHERE ticket_hash=$1 AND file_id=$2
           AND account_session_id=$3 AND mode='direct' AND container IS NULL",
    )
    .bind(account::digest(&release.ticket))
    .bind(id)
    .bind(session.id)
    .execute(&pool)
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct Access {
    ticket: Option<String>,
}

/// A scanned file relative to its own library path.
#[derive(Clone, sqlx::FromRow)]
pub(super) struct LocalFile {
    pub library_path_id: Uuid,
    pub path: String,
    pub stamp: String,
    container: Option<String>,
}

/// Changes when the file's bytes do. It never shows the stamp it is made from.
pub(super) fn version(file_id: Uuid, stamp: &str) -> String {
    hex::encode(account::digest(&format!("{file_id}:{stamp}")))
}

/// The range asked for, unless `If-Range` names another version. Then the
/// client gets the whole file, so that it never joins parts of two.
pub(super) fn requested_range<'a>(headers: &'a HeaderMap, etag: &str) -> Option<&'a HeaderValue> {
    let current = headers
        .get(header::IF_RANGE)
        .is_none_or(|v| v.as_bytes() == etag.as_bytes());
    headers.get(header::RANGE).filter(|_| current)
}

/// Open the file only while it matches the scanned stamp.
pub(super) async fn open(pool: &PgPool, file: &LocalFile) -> Result<volume::File, ApiError> {
    let path = std::path::Path::new(&file.path);
    let folder = file.library_path_id;
    let opened = volume::pulse::answered(folder, async {
        match Volume::still_open(folder, path, &file.stamp).await {
            Some(opened) => opened,
            None => {
                let volume = volume::for_path(pool, folder, Purpose::Playback).await?;
                volume.handy(path, &file.stamp).await
            }
        }
    })
    .await;
    opened.map_err(|error| match error {
        volume::Error::Outside => hidden(),
        volume::Error::Unreachable(_) if volume::pulse::silent(folder).is_some() => {
            ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "disks_do_not_answer")
        }
        volume::Error::Unreachable(_) | volume::Error::Io(_) => ApiError::unavailable(error),
        volume::Error::NotFound(_) | volume::Error::Changed => {
            ApiError::new(StatusCode::CONFLICT, "rescan_required")
        }
    })
}

/// A file that the account of a playback may read, as that answer said.
pub(super) async fn known(pool: &PgPool, id: Uuid) -> sqlx::Result<LocalFile> {
    sqlx::query_as(
        "SELECT library_path_id,path,content_stamp AS stamp,container FROM library_files
         WHERE id=$1 AND status='ok'",
    )
    .bind(id)
    .fetch_one(pool)
    .await
}

/// The FFmpeg input for a checked file.
pub(super) async fn input(pool: &PgPool, file: &LocalFile) -> Result<MediaInput, ApiError> {
    open(pool, file)
        .await?
        .input()
        .await
        .map_err(ApiError::unavailable)
}

/// Only scanned sidecars can be read here. Recheck both the grant and the file stamp.
pub(super) async fn artwork(
    session: super::client::Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Response, ApiError> {
    let file = sqlx::query_as::<_, LocalFile>(
        "SELECT f.library_path_id,f.path,f.content_stamp AS stamp,f.container
         FROM library_files f JOIN library_paths root ON root.id=f.library_path_id
         JOIN libraries l ON l.id=root.library_id JOIN library_access g ON g.library_id=l.id
         JOIN account_sessions s ON s.account_id=g.account_id JOIN accounts a ON a.id=s.account_id
         WHERE f.id=$1 AND s.id=$2 AND s.token_hash=$3 AND s.revoked_at IS NULL
           AND s.expires_at>clock_timestamp() AND NOT a.disabled AND l.removed_at IS NULL
           AND f.class='artwork' AND f.status='ok'
           AND (a.max_age IS NULL OR age_allows_file(a.id,f.id))",
    )
    .bind(id)
    .bind(session.id)
    .bind(&session.digest)
    .fetch_one(&pool)
    .await?;
    let mut reader = open(&pool, &file).await?;
    let len = reader.size();
    if !(12..=16 * 1024 * 1024).contains(&len) {
        return Err(hidden());
    }
    let mut magic = [0; 12];
    reader
        .read_exact(&mut magic)
        .await
        .map_err(ApiError::unavailable)?;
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
    reader.rewind().await.map_err(ApiError::unavailable)?;
    Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, len)
        .header("x-content-type-options", "nosniff")
        .body(Body::from_stream(ReaderStream::new(reader.take(len))))
        .map_err(ApiError::unavailable)
}

pub(super) fn mime(path: &str, container: Option<&str>) -> &'static str {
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

#[derive(sqlx::FromRow)]
struct DeliveryFile {
    #[sqlx(flatten)]
    file: LocalFile,
    playback_id: Option<Uuid>,
    subtitle_stamp: Option<String>,
    planned: bool,
    quiet: bool,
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
    if credential.len() != 64 || !credential.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(unauthorized());
    }
    send(pool, id, account::digest(&credential), ticket, &headers).await
}

/// The file, or the part that is asked for. `hash` is the digest of a ticket or
/// of an account's own token. It is checked again while the file is sent.
pub(super) async fn send(
    pool: PgPool,
    id: Uuid,
    hash: Vec<u8>,
    ticket: bool,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let query = if ticket {
        active_ticket!(
            "SELECT f.library_path_id,f.path,f.content_stamp AS stamp,f.container,
                    p.id AS playback_id,subtitle.stamp AS subtitle_stamp,p.container IS NOT NULL AS planned,
                    (a.max_streams IS NOT NULL OR p.outside) AND coalesce(p.last_read_at,p.created_at)<=clock_timestamp()-interval '60 seconds' AS quiet",
            "AND f.id=$1 AND p.ticket_hash=$2 AND p.mode='direct'"
        )
    } else {
        "SELECT f.library_path_id,f.path,f.content_stamp AS stamp,f.container,
                NULL::uuid AS playback_id,NULL::text AS subtitle_stamp,false AS planned,false AS quiet
         FROM library_files f JOIN library_paths root ON root.id=f.library_path_id
         JOIN libraries l ON l.id=root.library_id JOIN library_access g ON g.library_id=l.id
         JOIN accounts a ON a.id=g.account_id JOIN account_sessions s ON s.account_id=a.id
         WHERE f.id=$1 AND s.token_hash=$2 AND s.revoked_at IS NULL AND NOT a.disabled
           AND s.expires_at>clock_timestamp() AND l.removed_at IS NULL AND f.status='ok'
           AND f.class IN ('primary','extra')
           AND (a.max_age IS NULL OR age_allows_file(a.id,f.id))"
    };
    let delivery: DeliveryFile = sqlx::query_as(query)
        .bind(id)
        .bind(&hash)
        .fetch_optional(&pool)
        .await?
        .ok_or_else(hidden)?;
    let playback_id = delivery.playback_id;
    let planned = delivery.planned;
    let subtitle_stamp = delivery.subtitle_stamp;
    let quiet = delivery.quiet;
    // A ticket was checked when it was made, and a stricter limit removes it.
    // The account token has no such row: ask now, and while the file is sent.
    let limits = if ticket {
        None
    } else {
        let bearer = crate::rights::bearer(&pool, &hash)
            .await?
            .ok_or_else(unauthorized)?;
        let mut conn = pool.acquire().await?;
        check_original(&mut conn, &bearer.rights, id).await?;
        drop(conn);
        if !crate::rights::download_allowed(&pool, &bearer.rights, id).await? {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "download_not_allowed"));
        }
        Some((bearer.rights.limits, bearer.rights.from_outside))
    };
    if let Some(playback) = playback_id.filter(|_| planned) {
        super::playback::recall(&pool, playback).await?;
        super::playback::check_full_file(playback, subtitle_stamp.as_deref())?;
    }
    if let Some(playback) = playback_id.filter(|_| quiet)
        && !crate::rights::resume_stream(&pool, playback).await?
    {
        return Err(ApiError::new(StatusCode::CONFLICT, "stream_limit"));
    }
    let file = delivery.file;
    let handle = open(&pool, &file).await?;
    let size = handle.size();
    let etag = format!("\"{}\"", version(id, &file.stamp));
    let mut builder = Response::builder()
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, &etag)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(
            header::CONTENT_TYPE,
            mime(&file.path, file.container.as_deref()),
        )
        .header("x-content-type-options", "nosniff");
    let (start, length) = if let Some(raw) = requested_range(headers, &etag) {
        let Some((start, end)) = raw.to_str().ok().and_then(|v| range(v, size)) else {
            return Ok((
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{size}"))],
            )
                .into_response());
        };
        builder = builder
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
        (start, end - start + 1)
    } else {
        (0, size)
    };
    // The file was the scanned one when it was opened, so this is the storage.
    let parts = handle
        .stream(start, length)
        .await
        .map_err(ApiError::unavailable)?;
    let reader = super::traffic::Transfer::new(StreamReader::new(parts));
    let stream = ReaderStream::with_capacity(reader, 64 * 1024);
    // HEAD does not poll the stream. Count bytes as they leave the reader,
    // and stop a long response if the player or an administrator revokes it.
    let body = Body::from_stream(futures_util::stream::try_unfold(
        (
            stream,
            pool,
            hash,
            file.stamp,
            subtitle_stamp,
            0_i64,
            0_u64,
            Instant::now(),
        ),
        move |(mut stream, pool, hash, stamp, subtitle_stamp, mut pending, mut sent, mut since)| async move {
            let Some(bytes) = stream.try_next().await? else {
                return Ok::<_, std::io::Error>(None);
            };
            let first = sent == 0;
            sent += bytes.len() as u64;
            pending += bytes.len() as i64;
            if first
                || sent == length
                || pending >= 4 << 20
                || since.elapsed() >= Duration::from_secs(1)
            {
                // The check at the start of the request is still good, so nobody
                // waits for this one. A jump is often a request for a few bytes.
                // A report within milliseconds of the first byte may not count
                // yet, because only a noted read counts. The next report does.
                let checked = since.elapsed() < Duration::from_secs(1) && pending < 4 << 20;
                let active = if let Some(playback) = playback_id {
                    // A reader that stalled for long gave up its place.
                    if since.elapsed() >= crate::rights::QUIET_FOR
                        && !crate::rights::resume_stream(&pool, playback)
                            .await
                            .map_err(std::io::Error::other)?
                    {
                        return Err(std::io::Error::other("playback ended"));
                    }
                    if planned
                        && super::playback::check_direct_state(playback, subtitle_stamp.as_deref())
                            .is_err()
                    {
                        return Err(std::io::Error::other("playback ended"));
                    }
                    let update = sqlx::query(concat!(
                        "UPDATE playback_sessions SET last_read_at=clock_timestamp() WHERE id IN (",
                        active_ticket!("SELECT p.id", "AND p.id=$1 AND p.ticket_hash=$2 AND p.file_stamp=$3 AND p.mode='direct' AND subtitle.stamp IS NOT DISTINCT FROM $4"),
                        ")"
                    ))
                    .bind(playback).bind(hash.clone()).bind(stamp.clone()).bind(subtitle_stamp.clone());
                    let note = {
                        let pool = pool.clone();
                        async move {
                            let mut tx = crate::db::begin_unsynced(&pool).await?;
                            let updated = update.execute(&mut *tx).await?.rows_affected();
                            tx.commit().await?;
                            Ok::<_, sqlx::Error>(updated)
                        }
                    };
                    let active = if checked {
                        tokio::spawn(async move {
                            if let Err(error) = note.await {
                                tracing::debug!(%error, "could not note the read of a playback");
                            }
                        });
                        true
                    } else {
                        note.await.map_err(std::io::Error::other)? != 0
                    };
                    if active {
                        super::playback::record_direct_bytes(playback, pending);
                    }
                    active
                } else if checked {
                    true
                } else {
                    sqlx::query_as::<_, DeliveryFile>(query)
                        .bind(id)
                        .bind(&hash)
                        .fetch_optional(&pool)
                        .await
                        .map_err(std::io::Error::other)?
                        .is_some_and(|row| row.file.stamp == stamp)
                        && match crate::rights::bearer(&pool, &hash)
                            .await
                            .map_err(std::io::Error::other)?
                        {
                            // A changed limit ends it only when the file is over it now.
                            Some(now) => {
                                let outside = limits.is_some_and(|(_, outside)| outside);
                                let rights = now.rights.seen_from(outside);
                                (limits.is_some_and(|(limits, _)| limits == rights.limits)
                                    || crate::rights::original_allowed(&pool, &rights, id)
                                        .await
                                        .map_err(std::io::Error::other)?)
                                    && crate::rights::download_allowed(&pool, &rights, id)
                                        .await
                                        .map_err(std::io::Error::other)?
                            }
                            None => false,
                        }
                };
                if !active {
                    return Err(std::io::Error::other("playback ended"));
                }
                pending = 0;
                if !checked {
                    since = Instant::now();
                }
            }
            Ok(Some((
                bytes,
                (
                    stream,
                    pool,
                    hash,
                    stamp,
                    subtitle_stamp,
                    pending,
                    sent,
                    since,
                ),
            )))
        },
    ));
    builder
        .header(header::CONTENT_LENGTH, length)
        .body(body)
        .map_err(ApiError::unavailable)
}
