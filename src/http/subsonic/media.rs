//! The files of songs, and pictures.

use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::Response,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    SWITCH,
    answer::{Answer, Refusal},
    params::Params,
    session::Caller,
};
use crate::{
    http::{
        client::{self, PictureFormat},
        files,
        playback::{self, WholeSong},
    },
    rights,
};

/// The files of a song, the one that Heya names in lists first.
async fn files_of(pool: &PgPool, caller: &Caller, song: Uuid) -> Answer<Vec<Uuid>> {
    let found: Vec<Uuid> = sqlx::query_scalar(concat!(
        "SELECT f.id FROM entities e JOIN libraries l ON l.id=e.library_id AND l.kind::text='music'
         JOIN entity_files m ON m.entity_id=e.id JOIN library_files f ON f.id=m.file_id
         WHERE e.id=$1 AND e.kind='track' AND e.available AND e.library_id=ANY($2)
           AND f.class='primary' AND f.status='ok'
         ORDER BY ",
        super::songs::best_file!()
    ))
    .bind(song)
    .bind(&caller.rights.libraries)
    .fetch_all(pool)
    .await?;
    if found.is_empty() {
        return Err(Refusal::Missing);
    }
    Ok(found)
}

/// The first file within the music limit of the account.
async fn allowed(pool: &PgPool, caller: &Caller, song: Uuid) -> Answer<Uuid> {
    for file in files_of(pool, caller, song).await? {
        let allowed = rights::original_allowed(pool, &caller.rights, file)
            .await
            .map_err(|error| {
                tracing::error!(%error, "could not read the quality of a song");
                Refusal::Unavailable
            })?;
        if allowed {
            return Ok(file);
        }
    }
    Err(Refusal::Forbidden(
        "The song is above the music quality of this account.",
    ))
}

async fn send(pool: &PgPool, caller: &Caller, file: Uuid, headers: &HeaderMap) -> Answer<Response> {
    let ticket = files::standing_ticket(pool, &caller.heya(), file, files::Sends::Original).await?;
    // Turning the API off deletes the tickets. This one can be newer than that.
    if !SWITCH.enabled(pool).await? {
        return Err(Refusal::Unavailable);
    }
    Ok(files::send(pool.clone(), file, ticket, true, headers).await?)
}

/// The original, or a smaller copy in M4A when the app or the music limit of the
/// account asks for one. The protocol leaves the format to the server.
pub(super) async fn stream(
    pool: &PgPool,
    caller: &Caller,
    params: &Params,
    headers: &HeaderMap,
) -> Answer<Response> {
    let files = files_of(pool, caller, params.id("id")?).await?;
    let most = params.number("maxBitRate", 0, 10_000)?;
    let wish = u32::try_from(most)
        .ok()
        .filter(|most| *most > 0 && params.get("format") != Some("raw"));
    match playback::whole_song(pool, &caller.heya(), &files, wish, headers).await? {
        WholeSong::Original(file) => send(pool, caller, file, headers).await,
        WholeSong::Copy(answer) => {
            // As in `send`.
            if !SWITCH.enabled(pool).await? {
                return Err(Refusal::Unavailable);
            }
            Ok(answer)
        }
    }
}

/// To keep a file is another right than to play it.
pub(super) async fn download(
    pool: &PgPool,
    caller: &Caller,
    params: &Params,
    headers: &HeaderMap,
) -> Answer<Response> {
    let song = params.id("id")?;
    files_of(pool, caller, song).await?;
    if !caller.rights.permissions.may_download {
        return Err(Refusal::Forbidden("This account cannot download."));
    }
    let file = allowed(pool, caller, song).await?;
    let mut answer = send(pool, caller, file, headers).await?;
    if answer.status() != StatusCode::RANGE_NOT_SATISFIABLE {
        answer.headers_mut().insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment"),
        );
    }
    Ok(answer)
}

/// The cover of an album, or of the album of a song, or the picture of an artist.
pub(super) async fn cover(
    pool: &PgPool,
    caller: &Caller,
    params: &Params,
    headers: &HeaderMap,
) -> Answer<Response> {
    let id = params.id("id")?;
    let width = match params.number("size", 0, 4_000)? {
        0 => None,
        size => u32::try_from(size).ok(),
    };
    let found: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT CASE WHEN e.kind='track' THEN e.parent_id ELSE e.id END,e.kind
         FROM entities e JOIN libraries l ON l.id=e.library_id AND l.kind::text='music'
         WHERE e.id=$1 AND e.available AND e.library_id=ANY($2)
           AND e.kind IN ('artist','album','track')",
    )
    .bind(id)
    .bind(&caller.rights.libraries)
    .fetch_optional(pool)
    .await?;
    let (shown, kind) = found.ok_or(Refusal::Missing)?;
    let role = if kind == "artist" {
        "portrait"
    } else {
        "cover"
    };
    // Not every app reads WebP, and none of them says so reliably.
    let webp = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("image/webp"));
    let format = if webp {
        PictureFormat::Webp
    } else {
        PictureFormat::Older
    };
    let picture = client::picture(pool, caller.rights.account, shown, role, width, format)
        .await?
        .ok_or(Refusal::Missing)?;
    let mut answer = Response::new(Body::from(picture.data));
    let headers = answer.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(picture.mime));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=604800"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Accept"));
    Ok(answer)
}
