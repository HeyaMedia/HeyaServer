//! The files themselves, as they are, whole or in parts.
//!
//! A stream uses one of Heya's own tickets, so limits, the number of streams
//! and the end of a sign-in work as for Heya's own players.

use std::collections::HashMap;

use axum::{
    extract::{FromRequestParts, Path, State},
    http::{HeaderMap, Method, StatusCode, request::Parts},
    response::Response,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    address,
    answer::{Answer, Refusal},
    conversion,
    lists::{Names, exists, named},
    media, music,
    params::Params,
    session::{Caller, says_token},
};
use crate::{
    http::{apps::music::files_of, files},
    rights,
};

/// A file of a title that the request may open. A player shows either a token,
/// or the ID that its app got for the file.
pub(super) struct Opened {
    pub(super) caller: Caller,
    pub(super) title: Uuid,
    pub(super) file: Uuid,
}

impl FromRequestParts<PgPool> for Opened {
    type Rejection = Refusal;
    async fn from_request_parts(parts: &mut Parts, pool: &PgPool) -> Answer<Self> {
        let names = Path::<HashMap<String, String>>::from_request_parts(parts, pool)
            .await
            .map_err(|_| Refusal::Invalid("itemId"))?;
        let params = Params::read(parts.uri.query().unwrap_or_default());
        // The address of a subtitle has the file in its path.
        let source = match names.get("source") {
            Some(source) => Some(source.as_str()),
            None => params.get("mediasourceid"),
        };
        // A token that is no longer valid is never replaced by the ID.
        if says_token(parts) {
            let caller = Caller::from_request_parts(parts, pool).await?;
            let named = named(&names, "item")?;
            let (title, version) = match exists(pool, &caller, named).await {
                Ok(()) => (named, None),
                Err(Refusal::Missing) => {
                    let (title, file) = media::version(pool, &caller, named)
                        .await?
                        .ok_or(Refusal::Missing)?;
                    exists(pool, &caller, title).await?;
                    (title, Some(file))
                }
                Err(refusal) => return Err(refusal),
            };
            let chosen = match version {
                Some(file) => Some(file),
                None => media::chosen(pool, &caller, title, source).await?,
            };
            let file = match chosen {
                Some(file) => file,
                // Its route decides whether the account gets a smaller copy.
                None if music::kind_of(pool, &caller, title).await? == Some("track") => {
                    *files_of(pool, &caller.rights, title)
                        .await?
                        .first()
                        .ok_or(Refusal::Missing)?
                }
                None => media::best(pool, &caller, title).await?,
            };
            return Ok(Self {
                caller,
                title,
                file,
            });
        }
        let source = source.and_then(|text| Uuid::parse_str(text).ok());
        let (Ok(title), Some(source)) = (named(&names, "item"), source) else {
            return Err(Refusal::SignedOut);
        };
        let (caller, file) = address::open(pool, title, source).await?;
        caller.is(params.id("userid")?)?;
        Ok(Self {
            caller,
            title,
            file,
        })
    }
}

pub(super) async fn send(
    pool: PgPool,
    caller: &Caller,
    file: Uuid,
    headers: &HeaderMap,
) -> Answer<Response> {
    let ticket =
        files::standing_ticket(&pool, &caller.heya(), file, files::Sends::Original).await?;
    // Turning the API off deletes the tickets. This one can be newer than that.
    if !super::SWITCH.enabled(&pool).await? {
        return Err(Refusal::Missing);
    }
    Ok(files::send(pool, file, ticket, true, headers).await?)
}

/// `stream`, or `stream.mkv` and such. The ending changes nothing.
pub(super) async fn stream(
    opened: Opened,
    State(pool): State<PgPool>,
    names: Names,
    params: Params,
    method: Method,
    headers: HeaderMap,
) -> Answer<Response> {
    let name = names.get("name").map(String::as_str).unwrap_or_default();
    if matches!(name, "master.m3u8" | "main.m3u8") {
        return conversion::playlist(&pool, opened, &params, method == Method::HEAD).await;
    }
    let known = match name.strip_prefix("stream") {
        // These ask for a playlist, which has another name here.
        Some(".m3u8" | ".mpd") => false,
        Some(ending) => ending.is_empty() || ending.starts_with('.'),
        None => false,
    };
    // Heya converts only for a player that takes HLS.
    if !known || params.flag("static") == Some(false) {
        return Err(Refusal::Unsupported);
    }
    send(pool, &opened.caller, opened.file, &headers).await
}

/// To keep a file is another right than to play it, and needs a token.
pub(super) async fn download(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
    params: Params,
    headers: HeaderMap,
) -> Answer<Response> {
    let title = named(&names, "item")?;
    exists(&pool, &caller, title).await?;
    let source = params.get("mediasourceid");
    let file = match media::chosen(&pool, &caller, title, source).await? {
        Some(file) => file,
        None => media::best(&pool, &caller, title).await?,
    };
    if !rights::download_allowed(&pool, &caller.rights, file).await? {
        return Err(Refusal::Forbidden);
    }
    let mut answer = send(pool, &caller, file, &headers).await?;
    if answer.status() != StatusCode::RANGE_NOT_SATISFIABLE {
        answer.headers_mut().insert(
            axum::http::header::CONTENT_DISPOSITION,
            axum::http::HeaderValue::from_static("attachment"),
        );
    }
    Ok(answer)
}
