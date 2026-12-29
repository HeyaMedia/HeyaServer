use super::*;
pub(super) use ::server::http::client::music_artist::*;
pub async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<ArtistCatalog>, ApiError> {
    let (artists, tracks) = owned(&pool, session.user, id).await?;
    let albums = albums(&pool, session.user, &artists).await?;
    let links = links(&pool, &artists).await?;
    let played = tracks
        .iter()
        .filter(|t| t.plays > 0)
        .take(PLAYED)
        .map(|t| PlayedTrack {
            track_id: t.id,
            album_id: t.album_id,
            plays: t.plays,
        })
        .collect();
    Ok(Json(ArtistCatalog {
        top_tracks: chart(&links, &tracks),
        played,
        discography: discography(&links, &albums),
    }))
}
