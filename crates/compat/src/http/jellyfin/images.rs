//! Pictures of titles and people.
//!
//! Many apps ask for a picture without saying who they are. They send back the
//! tag that they got for it, and that names the sign-in. For apps that drop the
//! tag, the sign-ins at their network address count: see [`super::near`].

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
    music, near,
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

/// Titles with an age limit at or above this are never served without a token
/// or signed picture tag.
const AMBIENT_AGE_CAP: i16 = 16;

/// Who asks for a picture. This opens nothing else.
pub(super) struct Viewer {
    /// Never empty. Each of them must be allowed to see the picture.
    callers: Vec<Caller>,
    /// True when authorized only by recent signed Jellyfin activity at the same
    /// network address (no token and no signed tag).
    ambient: bool,
}

impl FromRequestParts<PgPool> for Viewer {
    type Rejection = Refusal;
    async fn from_request_parts(parts: &mut Parts, pool: &PgPool) -> Answer<Self> {
        // A token that is no longer valid is never replaced by anything else.
        if says_token(parts) {
            let caller = Caller::from_request_parts(parts, pool).await?;
            return Ok(Self {
                callers: vec![caller],
                ambient: false,
            });
        }
        let names = Names::from_request_parts(parts, pool)
            .await
            .map_err(|_| Refusal::SignedOut)?;
        let params = Params::read(parts.uri.query().unwrap_or_default());
        let shown = named(&names, "item").map_err(|_| Refusal::SignedOut)?;
        let tagged = match params.get("tag") {
            Some(tag) => match address::viewer(pool, shown, tag).await {
                Ok(caller) => Some(caller),
                // The tag is of an old sign-in, or of another server.
                Err(Refusal::SignedOut) => None,
                Err(other) => return Err(other),
            },
            None => None,
        };
        let (callers, ambient) = match tagged {
            Some(caller) => (vec![caller], false),
            None => (near::callers(pool, parts).await?, true),
        };
        let account = params.id("userid")?;
        if callers.iter().all(|caller| caller.is(account).is_err()) {
            return Err(Refusal::Forbidden);
        }
        Ok(Self { callers, ambient })
    }
}

/// What an ID in the address of a picture stands for.
#[derive(Clone, PartialEq)]
enum Shown {
    /// The title whose picture it is, such as the album of a song.
    Title(Uuid),
    /// A person, with the photo.
    Person(String),
}

async fn look(
    pool: &PgPool,
    caller: &Caller,
    item: Uuid,
    kind: &str,
    ambient: bool,
) -> Answer<Shown> {
    let title = match exists(pool, caller, item).await {
        // A song has the cover of its album.
        Ok(()) if music::kind_of(pool, caller, item).await? == Some("track") => {
            sqlx::query_scalar("SELECT parent_id FROM entities WHERE id=$1")
                .bind(item)
                .fetch_one(pool)
                .await?
        }
        Ok(()) => item,
        // It can still be a playlist, which has that of its first song.
        Err(Refusal::Missing) if kind == "primary" => {
            match playlists::cover(pool, caller, item).await? {
                Some(album) => album,
                None => {
                    let photo = photo(pool, caller, item, ambient).await?;
                    return photo.map(Shown::Person).ok_or(Refusal::Missing);
                }
            }
        }
        Err(other) => return Err(other),
    };
    if ambient {
        let mature: bool = sqlx::query_scalar(
            "WITH RECURSIVE up AS (
                 SELECT id, parent_id, min_age, 0 AS step FROM entities WHERE id=ANY($1)
                 UNION ALL
                 SELECT p.id, p.parent_id, p.min_age, up.step+1
                 FROM up JOIN entities p ON p.id=up.parent_id WHERE up.step<3
             )
             SELECT EXISTS(SELECT FROM up WHERE min_age>=$2)",
        )
        .bind([item, title])
        .bind(AMBIENT_AGE_CAP)
        .fetch_one(pool)
        .await?;
        if mature {
            return Err(Refusal::Missing);
        }
    }
    // A request without a token comes to the copy of the server for all ages.
    if caller.rights.age.below_18() {
        let explicit: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM entities
             WHERE id=ANY($1) AND kind IN ('track','album') AND min_age>=18)",
        )
        .bind([item, title])
        .fetch_one(pool)
        .await?;
        if explicit {
            return Err(Refusal::Missing);
        }
    }
    Ok(Shown::Title(title))
}

pub(super) async fn read(
    Viewer { callers, ambient }: Viewer,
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
    let mut shown = None;
    for caller in &callers {
        let seen = look(&pool, caller, item, kind, ambient).await?;
        // The same playlist can begin with another song for somebody else.
        if shown.get_or_insert_with(|| seen.clone()) != &seen {
            return Err(Refusal::Missing);
        }
    }
    let account = callers.first().ok_or(Refusal::SignedOut)?.rights.account;
    match shown.ok_or(Refusal::Missing)? {
        Shown::Title(title) => {
            for (role, shape) in roles {
                let width = width(&params, *shape);
                let found = client::picture(&pool, account, title, role, width, format)
                    .await
                    .map_err(Refusal::from)?;
                if let Some(found) = found {
                    return answer(found, &headers);
                }
            }
        }
        Shown::Person(photo) => {
            let width = width(&params, 2.0 / 3.0);
            if let Some(found) = client::portrait_picture(item, &photo, width, format).await {
                return answer(found, &headers);
            }
        }
    }
    Err(Refusal::Missing)
}

async fn photo(
    pool: &PgPool,
    caller: &Caller,
    person: Uuid,
    ambient: bool,
) -> Answer<Option<String>> {
    Ok(sqlx::query_scalar(concat!(
        "SELECT p.photo FROM people p WHERE p.id=$1 AND p.photo IS NOT NULL
           AND EXISTS (SELECT FROM item_credits c JOIN entities e ON c.credit_type='person' AND e.id=c.entity_id
               WHERE c.person_id=p.id AND e.available AND e.library_id=ANY($2)
                 AND (NOT $4 OR coalesce(e.min_age,0)<$5)",
        age_open!("e", "$3"),
        ")"
    ))
    .bind(person)
    .bind(&caller.rights.libraries)
    .bind(caller.rights.account)
    .bind(ambient)
    .bind(AMBIENT_AGE_CAP)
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
