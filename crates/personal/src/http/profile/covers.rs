//! A playlist's own cover. Who has the playlist sees it, who may change the
//! playlist changes it.
use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    Json,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use schemars::JsonSchema;
use serde::Deserialize;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{ApiError, Problem, Section, Session, bump_revision, hidden, sharing};
use crate::http::client::{PreviewQuery, prune_uploads, save_upload, upload_preview};

const MAX_UPLOAD: usize = 15 * 1024 * 1024;

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "PlaylistCoverPath")]
struct PlaylistPath {
    /// The playlist ID, `playlist-<uuid>` or the bare UUID.
    id: String,
}

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/playlists/{id}/cover",
            get_with(read, |op| {
                crate::http::client::protected(op)
                    .id("playlistCover")
                    .tag("Library")
                    .summary("Read a sized preview of a playlist's own cover")
                    .response::<200, Bytes>()
                    .response::<404, Json<Problem>>()
            })
            .post_with(upload, |op| {
                crate::http::client::protected(op)
                    .id("uploadPlaylistCover")
                    .tag("Library")
                    .summary("Upload a JPEG, PNG or WebP cover for a playlist")
                    .response::<204, ()>()
                    .response::<400, Json<Problem>>()
                    .response::<404, Json<Problem>>()
            })
            .delete_with(remove, |op| {
                crate::http::client::protected(op)
                    .id("removePlaylistCover")
                    .tag("Library")
                    .summary("Remove a playlist's own cover")
                    .response::<204, ()>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .layer(DefaultBodyLimit::max(MAX_UPLOAD))
}

/// The playlist and its stored cover, when the account has it.
async fn open(
    conn: &mut PgConnection,
    user: Uuid,
    key: &str,
) -> Result<(Uuid, Option<String>), ApiError> {
    let id = Uuid::parse_str(key.strip_prefix("playlist-").unwrap_or(key)).map_err(|_| hidden())?;
    sqlx::query_as(concat!(
        "SELECT l.id,l.cover FROM lists l WHERE l.origin='saved' AND l.id=$1 AND l.type='playlist' AND ",
        crate::rights::list_open!("$2")
    ))
    .bind(id)
    .bind(user)
    .fetch_optional(conn)
    .await?
    .ok_or_else(hidden)
}

async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Path(PlaylistPath { id }): Path<PlaylistPath>,
    Query(query): Query<PreviewQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let mut conn = pool.acquire().await?;
    let (_, cover) = open(&mut conn, session.user, &id).await?;
    drop(conn);
    let cover = cover.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "artwork_missing"))?;
    upload_preview(&cover, query, &headers).await
}

/// Save or remove the cover with a new playlists revision, so devices read it.
async fn save(pool: &PgPool, user: Uuid, id: Uuid, cover: Option<&str>) -> Result<(), ApiError> {
    let mut tx = pool.begin().await?;
    sharing::lock(&mut tx, user, Some(id)).await?;
    sharing::may_change(&mut tx, user, id).await?;
    let changed = sqlx::query(
        "UPDATE lists l SET cover=$2,updated_at=clock_timestamp()
         WHERE l.origin='saved' AND l.id=$1 AND l.cover IS DISTINCT FROM $2
           AND (l.account_id=$3 OR EXISTS (
               SELECT FROM list_members m
               WHERE m.list_id=l.id AND m.account_id=$3 AND m.may_change
           ))",
    )
    .bind(id)
    .bind(cover)
    .bind(user)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed > 0 {
        sharing::tell(&mut tx, user, id).await?;
        bump_revision(&mut tx, user, Section::Playlists).await?;
    }
    tx.commit().await?;
    if let Err(error) = prune_uploads(pool, id).await {
        tracing::warn!(target: "heya::http::profile::covers", %error, list = %id, "could not delete a replaced cover");
    }
    Ok(())
}

async fn upload(
    session: Session,
    State(pool): State<PgPool>,
    Path(PlaylistPath { id }): Path<PlaylistPath>,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let mut conn = pool.acquire().await?;
    let (id, _) = open(&mut conn, session.user, &id).await?;
    sharing::may_change(&mut conn, session.user, id).await?;
    drop(conn);
    let cover = save_upload(id, body)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid_input"))?;
    save(&pool, session.user, id, Some(&cover)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove(
    session: Session,
    State(pool): State<PgPool>,
    Path(PlaylistPath { id }): Path<PlaylistPath>,
) -> Result<StatusCode, ApiError> {
    let mut conn = pool.acquire().await?;
    let (id, _) = open(&mut conn, session.user, &id).await?;
    sharing::may_change(&mut conn, session.user, id).await?;
    drop(conn);
    save(&pool, session.user, id, None).await?;
    Ok(StatusCode::NO_CONTENT)
}
