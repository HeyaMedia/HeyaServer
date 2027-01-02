//! Subtitles from a film's or an episode's page, before playback. Lookup and
//! storage are those of the player.
use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    Json,
    extract::{DefaultBodyLimit, Path, Query, State},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::super::{Identity, Problem, Result, Session, bad, hidden, protected, source};
use super::{
    Track,
    discovery::{self, Discovery, DiscoveryRequest, Scope},
};

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/items/{id}/subtitles",
            get_with(list, |op| {
                protected(op)
                    .id("itemSubtitles")
                    .tag("Playback")
                    .summary("List the subtitles of a film or an episode")
                    .description("Inspects a file that was never played or inspected.")
                    .response::<200, Json<ItemSubtitles>>()
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
                    .response::<429, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            })
            .post_with(lookup, |op| {
                protected(op)
                    .id("discoverItemSubtitles")
                    .tag("Playback")
                    .summary("Check, search or acquire subtitles for a film or an episode")
                    .response::<200, Json<Discovery>>()
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
                    .response::<429, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .layer(DefaultBodyLimit::max(2048))
}

#[derive(Deserialize, JsonSchema)]
struct Version {
    /// One of the item's files. Without it: the saved version, else the first
    /// part in its highest resolution.
    file: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
struct ItemSubtitles {
    /// The file that these subtitles belong to.
    file_id: Uuid,
    /// Embedded tracks, then files beside the video (`external`), then downloads
    /// (`downloaded`).
    subtitles: Vec<Track>,
}

/// The requested file of an item that this account can see.
pub(in crate::http::playback) async fn file(
    pool: &PgPool,
    account: Uuid,
    item: Uuid,
    requested: Option<Uuid>,
) -> Result<Uuid> {
    let (file, status): (Uuid, String) = sqlx::query_as(concat!(
        "SELECT f.id,f.status FROM entities i
         JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
         JOIN library_access g ON g.library_id=l.id
         JOIN entity_files link ON link.entity_id=i.id
         JOIN library_files f ON f.id=link.file_id AND f.class='primary'
         LEFT JOIN account_items p ON p.position_unit IS NOT NULL AND p.account_id=g.account_id AND p.entity_id=i.id
         WHERE g.account_id=$1 AND i.id=$2 AND i.kind IN ('movie','episode','music_video') AND i.available
           AND ($3::uuid IS NULL OR f.id=$3)",
        crate::rights::age_open!("i", "$1"),
        "ORDER BY f.status<>'ok',p.preferred_file_id=f.id DESC NULLS LAST,link.part_number,
             (SELECT max(v.height) FROM file_streams v WHERE v.file_id=f.id AND v.kind='video')
                 DESC NULLS LAST,f.id
         LIMIT 1"
    ))
    .bind(account)
    .bind(item)
    .bind(requested)
    .fetch_optional(pool)
    .await?
    .ok_or_else(hidden)?;
    match status.as_str() {
        "ok" => Ok(file),
        "missing" => Err(bad("missing_source")),
        "encrypted" => Err(bad("encrypted")),
        _ => Err(bad("not_playable")),
    }
}

async fn list(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(version): Query<Version>,
) -> Result<Json<ItemSubtitles>> {
    let file_id = file(&pool, session.user, id, version.file).await?;
    let source = source(&pool, &session, file_id).await?;
    let streams = source.probe["streams"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let subtitles = super::subtitles(&pool, session.user, file_id, streams)
        .await?
        .tracks;
    Ok(Json(ItemSubtitles { file_id, subtitles }))
}

async fn lookup(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(version): Query<Version>,
    Json(request): Json<DiscoveryRequest>,
) -> Result<Json<Discovery>> {
    let scope = Scope::Item {
        session: session.id,
        item: id,
        file: file(&pool, session.user, id, version.file).await?,
    };
    discovery::respond(&pool, &session, scope, request).await
}
