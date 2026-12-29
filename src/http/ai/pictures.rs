//! A cover for a playlist, painted by a picture model. The person sees it first
//! and keeps it by uploading it like any other cover. The name of the playlist,
//! its genres and its decade are sent, and no song or artist.
use aide::axum::{ApiRouter, routing::post_with};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use image::ImageFormat;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::{Task, Trouble, account, ask_whole, refused};
use crate::http::{
    ApiError,
    admin::errors,
    client::{Session, protected},
};

/// The most characters of a wish.
const LONGEST: usize = 300;
/// More than a square picture of medium quality takes with any listed model.
const MOST_TOKENS: i64 = 1_800;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/playlists/{id}/cover/suggestion",
        post_with(paint, |op| {
            let op = protected(op)
                .id("suggestPlaylistCover")
                .tag("Library")
                .summary("Paint a cover for a playlist")
                .description("Returns a square JPEG, PNG or WebP picture and stores nothing. It can take a minute. To keep the picture, upload it with `uploadPlaylistCover`.")
                .response::<200, Bytes>();
            let op = errors::<400>(op, &["invalid_input"]);
            let op = errors::<403>(op, account::REFUSED);
            let op = errors::<404>(op, &["not_found"]);
            errors::<409>(op, account::TROUBLES)
        }),
    )
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "CoverSuggestionPath")]
struct PlaylistPath {
    /// The playlist ID, `playlist-<uuid>` or the bare UUID.
    id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "CoverWish")]
struct Wish {
    /// What the picture shows, in own words, at most 300 characters.
    wish: Option<String>,
}

async fn paint(
    session: Session,
    State(pool): State<PgPool>,
    Path(PlaylistPath { id }): Path<PlaylistPath>,
    Json(data): Json<Wish>,
) -> Result<Response, ApiError> {
    let wish = data.wish.as_deref().map(str::trim).unwrap_or_default();
    if wish.chars().count() > LONGEST {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_input"));
    }
    let hidden = || ApiError::new(StatusCode::NOT_FOUND, "not_found");
    let id = Uuid::parse_str(id.strip_prefix("playlist-").unwrap_or(&id)).map_err(|_| hidden())?;
    let name: String = sqlx::query_scalar(
        "SELECT name FROM lists WHERE origin='saved' AND id=$1 AND account_id=$2 AND type='playlist'",
    )
    .bind(id)
    .bind(session.user)
    .fetch_optional(&pool)
    .await?
    .ok_or_else(hidden)?;
    let (settings, _) = account::may_ask(&pool, &session, Task::Covers).await?;
    let (genres, decade) = sound(&pool, id).await?;
    let body = json!({
        "prompt": prompt(&name, &genres, decade, wish),
        "n": 1,
        "size": "1024x1024",
        "quality": "medium",
        "output_format": "webp",
    });
    let answer = ask_whole(
        &pool,
        &settings,
        Task::Covers,
        "images/generations",
        body,
        MOST_TOKENS,
    )
    .await
    .map_err(refused)?;
    let picture = answer["data"][0]["b64_json"]
        .as_str()
        .and_then(|text| STANDARD.decode(text).ok())
        .ok_or_else(|| refused(Trouble::Failed))?;
    let kind = match image::guess_format(&picture) {
        Ok(kind @ (ImageFormat::WebP | ImageFormat::Jpeg | ImageFormat::Png)) => {
            kind.to_mime_type()
        }
        _ => return Err(refused(Trouble::Failed)),
    };
    Ok((
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, "no-store"),
        ],
        picture,
    )
        .into_response())
}

/// The genres that most of its first songs have, and the decade of more than half.
async fn sound(pool: &PgPool, list: Uuid) -> sqlx::Result<(Vec<String>, Option<i32>)> {
    let genres = sqlx::query_scalar(
        "SELECT mode() WITHIN GROUP (ORDER BY g.value)
         FROM (SELECT entity_id FROM list_items WHERE origin='saved' AND list_id=$1 ORDER BY position LIMIT 500) i
         JOIN entities s ON s.id=i.entity_id AND s.kind='track'
         JOIN entities a ON a.id=s.parent_id
         CROSS JOIN LATERAL (
             SELECT d.value FROM entity_fields d
             WHERE d.field_type='detail' AND d.key='genre' AND d.entity_id IN (s.id,a.id,a.parent_id)
             ORDER BY array_position(ARRAY[s.id,a.id,a.parent_id],d.entity_id),d.ordinal
             LIMIT 2) g
         WHERE length(g.value)<=60
         GROUP BY lower(g.value) ORDER BY count(*) DESC,lower(g.value) LIMIT 4",
    )
    .bind(list)
    .fetch_all(pool)
    .await?;
    let decade = sqlx::query_scalar(
        "SELECT decade FROM (
             SELECT (coalesce(s.year,a.year)/10*10)::int4 AS decade,count(*) AS songs,
                    sum(count(*)) OVER () AS every
             FROM (SELECT entity_id FROM list_items WHERE origin='saved' AND list_id=$1 ORDER BY position LIMIT 500) i
             JOIN entities s ON s.id=i.entity_id AND s.kind='track'
             JOIN entities a ON a.id=s.parent_id
             GROUP BY 1) d
         WHERE decade IS NOT NULL AND songs*2>every",
    )
    .bind(list)
    .fetch_optional(pool)
    .await?;
    Ok((genres, decade))
}

fn prompt(name: &str, genres: &[String], decade: Option<i32>, wish: &str) -> String {
    let mut text = format!("Square cover art for a music playlist with the name \"{name}\".");
    if !genres.is_empty() {
        text += &format!(" Its music: {}.", genres.join(", "));
    }
    if let Some(decade) = decade {
        text += &format!(" Most of it is from the {decade}s.");
    }
    if !wish.is_empty() {
        text += &format!(" The listener wishes for: {wish}.");
    }
    text + " One clear motif that fits the mood of the music and still reads well as a small \
        thumbnail. Rich colours and depth, to the edges, without a frame. \
        No text, letters or numbers. No logos, brands or trademarks. \
        No real or recognisable people. Do not imitate an existing album cover."
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wish_does_not_replace_the_rules() {
        let text = prompt("Rain", &["Ambient".into()], Some(1990), "a lighthouse");
        assert!(text.contains("\"Rain\"") && text.contains("Ambient") && text.contains("1990s"));
        let wish = text.find("a lighthouse").unwrap();
        assert!(wish < text.find("No real or recognisable people").unwrap());
        assert!(!prompt("Rain", &[], None, "").contains("wishes"));
    }
}
