//! Pictures of titles and people.
//!
//! Many apps ask for a picture without saying who they are. They send back the
//! tag that they got for it, and that names the sign-in. Without either, there
//! is no picture.

use axum::{
    body::Body,
    extract::{FromRequestParts, State},
    http::{HeaderMap, StatusCode, header, request::Parts},
    response::Response,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    address,
    answer::{Answer, Refusal},
    lists::{Names, exists, named},
    music,
    params::Params,
    playlists,
    session::{Caller, says_token},
};
use crate::{
    http::client::{self, PictureFormat},
    rights::age_open,
};

/// The width that an app asks for. It can also give a height, of which the
/// shape of the picture makes a width.
fn width(params: &Params, shape: f64) -> Option<u32> {
    let read = |name| params.get(name)?.parse::<f64>().ok().filter(|n| *n >= 1.0);
    let wide = ["fillwidth", "maxwidth", "width"]
        .into_iter()
        .find_map(read);
    let high = ["fillheight", "maxheight", "height"]
        .into_iter()
        .find_map(read);
    wide.or(high.map(|high| high * shape))
        .map(|width| width.min(4_000.0).round() as u32)
}

/// WebP is what Heya keeps. An app that does not name it gets an older format.
fn format(params: &Params, headers: &HeaderMap) -> PictureFormat {
    let accepts = headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| value.contains("image/webp"));
    match params.get("format").map(str::to_ascii_lowercase).as_deref() {
        Some("webp") => PictureFormat::Webp,
        Some(_) => PictureFormat::Older,
        None if accepts => PictureFormat::Webp,
        None => PictureFormat::Older,
    }
}

/// Who asks for a picture. This opens nothing else.
pub(super) struct Viewer(Caller);

impl FromRequestParts<PgPool> for Viewer {
    type Rejection = Refusal;
    async fn from_request_parts(parts: &mut Parts, pool: &PgPool) -> Answer<Self> {
        // A token that is no longer valid is never replaced by the tag.
        if says_token(parts) {
            return Caller::from_request_parts(parts, pool).await.map(Self);
        }
        let names = Names::from_request_parts(parts, pool)
            .await
            .map_err(|_| Refusal::SignedOut)?;
        let params = Params::read(parts.uri.query().unwrap_or_default());
        let (Ok(shown), Some(tag)) = (named(&names, "item"), params.get("tag")) else {
            return Err(Refusal::SignedOut);
        };
        let caller = address::viewer(pool, shown, tag).await?;
        caller.is(params.id("userid")?)?;
        Ok(Self(caller))
    }
}

pub(super) async fn read(
    Viewer(caller): Viewer,
    State(pool): State<PgPool>,
    names: Names,
    params: Params,
    headers: HeaderMap,
) -> Answer {
    let item = named(&names, "item")?;
    let kind = names.get("kind").map(String::as_str).unwrap_or_default();
    // Heya shows one picture of each kind.
    if names.get("index").is_some_and(|index| index != "0") {
        return Err(Refusal::Missing);
    }
    let roles: &[(&str, f64)] = match kind {
        "primary" => &[
            ("poster", 2.0 / 3.0),
            ("still", 16.0 / 9.0),
            ("cover", 1.0),
            ("portrait", 1.0),
        ],
        "backdrop" | "art" => &[("backdrop", 16.0 / 9.0)],
        "thumb" => &[("still", 16.0 / 9.0)],
        "logo" => &[("logo", 2.5)],
        _ => return Err(Refusal::Missing),
    };
    let format = format(&params, &headers);
    let account = caller.rights.account;
    let mut shown = item;
    let title = match exists(&pool, &caller, item).await {
        Ok(()) => {
            // A song has the cover of its album.
            if music::kind_of(&pool, &caller, item).await? == Some("track") {
                shown = sqlx::query_scalar("SELECT parent_id FROM entities WHERE id=$1")
                    .bind(item)
                    .fetch_one(&pool)
                    .await?;
            }
            true
        }
        // It can still be a playlist, which has that of its first song.
        Err(Refusal::Missing) if kind == "primary" => {
            match playlists::cover(&pool, &caller, item).await? {
                Some(album) => {
                    shown = album;
                    true
                }
                None => false,
            }
        }
        // Or a person.
        Err(Refusal::Missing) => false,
        Err(other) => return Err(other),
    };
    for (role, shape) in roles.iter().filter(|_| title) {
        let found = client::picture(&pool, account, shown, role, width(&params, *shape), format)
            .await
            .map_err(Refusal::from)?;
        if let Some(found) = found {
            return answer(found, &headers);
        }
    }
    if !title
        && kind == "primary"
        && let Some(photo) = photo(&pool, &caller, item).await?
        && let Some(found) =
            client::portrait_picture(item, &photo, width(&params, 2.0 / 3.0), format).await
    {
        return answer(found, &headers);
    }
    Err(Refusal::Missing)
}

async fn photo(pool: &PgPool, caller: &Caller, person: Uuid) -> Answer<Option<String>> {
    Ok(sqlx::query_scalar(concat!(
        "SELECT p.photo FROM people p WHERE p.id=$1 AND p.photo IS NOT NULL
           AND EXISTS (SELECT FROM credits c JOIN entities e ON e.id=c.entity_id
               WHERE c.person_id=p.id AND e.available AND e.library_id=ANY($2)",
        age_open!("e", "$3"),
        ")"
    ))
    .bind(person)
    .bind(&caller.rights.libraries)
    .bind(caller.rights.account)
    .fetch_optional(pool)
    .await?)
}

fn answer(picture: client::Picture, headers: &HeaderMap) -> Answer {
    let tag = picture.etag();
    let known = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|value| value.trim().trim_start_matches("W/") == tag);
    let mut response = Response::new(if known {
        Body::empty()
    } else {
        Body::from(picture.data)
    });
    let headers = response.headers_mut();
    if let Ok(tag) = tag.parse() {
        headers.insert(header::ETAG, tag);
    }
    headers.insert(
        header::VARY,
        "Accept, Authorization".parse().expect("plain text"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        "private, max-age=604800".parse().expect("plain text"),
    );
    if known {
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        return Ok(response);
    }
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        picture.mime.parse().expect("plain text"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        "nosniff".parse().expect("plain text"),
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_height_gives_a_width() {
        assert_eq!(width(&Params::read("maxHeight=300"), 2.0 / 3.0), Some(200));
        assert_eq!(
            width(&Params::read("fillWidth=100&fillHeight=300"), 1.0),
            Some(100)
        );
        assert_eq!(width(&Params::read("maxWidth=x"), 1.0), None);
    }

    #[test]
    fn webp_is_only_sent_to_an_app_that_reads_it() {
        let mut headers = HeaderMap::new();
        assert!(format(&Params::default(), &headers) == PictureFormat::Older);
        headers.insert(header::ACCEPT, "image/avif,image/webp".parse().unwrap());
        assert!(format(&Params::default(), &headers) == PictureFormat::Webp);
        assert!(format(&Params::read("format=Jpg"), &headers) == PictureFormat::Older);
    }
}
