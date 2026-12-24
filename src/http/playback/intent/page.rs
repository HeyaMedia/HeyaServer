//! What the page of a film or an episode shows before playback: the versions,
//! the tracks of one of them, and those that would play. Playback's own rules
//! pick them, so the page and the player cannot differ.
use super::*;

#[derive(Deserialize, JsonSchema)]
struct Version {
    /// One of the item's files. Without it: the one that playback would take.
    file_id: Option<Uuid>,
}

/// What the account has chosen for this film, or for the show of this episode.
#[derive(Serialize, JsonSchema)]
struct Remembered {
    audio: bool,
    subtitles: bool,
    /// A version of this very film or episode.
    version: bool,
}

#[derive(Serialize, JsonSchema)]
struct ItemTracks {
    /// The file that the tracks belong to. `selected` marks what would play.
    file_id: Uuid,
    versions: Vec<VideoVersion>,
    audio_tracks: Vec<tracks::Track>,
    subtitle_tracks: Vec<tracks::Track>,
    remembered: Remembered,
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/items/{id}/tracks",
        get_with(read, |op| {
            protected(op)
                .id("itemTracks")
                .tag("Playback")
                .summary("List the versions and tracks of a film or an episode")
                .description("Read from what is stored: no file is opened.")
                .response::<200, Json<ItemTracks>>()
                .response::<404, Json<Problem>>()
                .response::<409, Json<Problem>>()
                .response::<422, Json<Problem>>()
        }),
    )
}

async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(version): Query<Version>,
) -> Result<Json<ItemTracks>> {
    Ok(Json(answer(&pool, &session, id, version.file_id).await?))
}

async fn answer(
    pool: &PgPool,
    session: &Session,
    id: Uuid,
    file: Option<Uuid>,
) -> Result<ItemTracks> {
    // Not the whole item: its card costs more than all of this. Choosing the
    // versions refuses an item that this account cannot see.
    let (version, resume): (bool, i64) = sqlx::query_as(
        "SELECT p.preferred_file_id IS NOT NULL,
                coalesce(p.position,0) FROM entities e
         LEFT JOIN entity_progress p ON p.account_id=$1 AND p.entity_id=e.id
             AND p.position_unit='ms' AND NOT p.finished
         WHERE e.id=$2 AND e.kind IN ('movie','episode')",
    )
    .bind(session.user)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(hidden)?;
    let mut profile = Profile::default();
    let work = versions::choose(
        pool,
        session.user,
        id,
        file,
        &profile,
        &session.rights.limits,
    )
    .await?;
    let (index, _) = work.locate(resume, file)?;
    let file_id = work.parts[index].file_id;
    let mut conn = pool.acquire().await?;
    let probe = crate::library::inventory::facts::load(&mut conn, &[file_id])
        .await
        .map_err(ApiError::unavailable)?
        .remove(&file_id)
        .map(|facts| facts.probe)
        .ok_or_else(hidden)?;
    drop(conn);
    // A file that was never inspected has no tracks to show yet.
    let (audio_tracks, subtitle_tracks) = if probe["streams"].is_array() {
        let choices = tracks::choose(
            pool,
            session.user,
            file_id,
            &probe,
            &mut profile,
            None,
            None,
        )
        .await?;
        (choices.audio_tracks, choices.subtitle_tracks)
    } else {
        (Vec::new(), Vec::new())
    };
    let (audio, subtitles) = languages::remembered(pool, session.user, id).await?;
    Ok(ItemTracks {
        file_id,
        versions: work.versions,
        audio_tracks,
        subtitle_tracks,
        remembered: Remembered {
            audio,
            subtitles,
            version,
        },
    })
}
