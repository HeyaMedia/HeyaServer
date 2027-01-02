//! What the page of a film or an episode shows before playback: the versions,
//! the tracks of one of them, and those that would play. Playback's own rules
//! pick them, so the page and the player cannot differ.
use super::*;
use crate::http::client::resume_floor;

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "ItemTracksQuery")]
struct Version {
    /// One of the item's files. Without it: the one that playback would take.
    file_id: Option<Uuid>,
}

/// What the account has chosen for this film, or for the show of this episode.
#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ItemTracksRemembered")]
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

/// A choice on the page. A missing field leaves what is kept, null drops it.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ItemTracksChoice")]
struct Choice {
    /// The version of this film or episode. The tracks are of this file.
    #[serde(default, deserialize_with = "sent")]
    file_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "sent")]
    audio_track: Option<Option<i32>>,
    /// -1 turns subtitles off.
    #[serde(default, deserialize_with = "sent")]
    subtitle_track: Option<Option<i32>>,
}

/// A field that was sent, as distinct from one that was left out.
fn sent<'de, D, T>(input: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(input).map(Some)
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
        })
        .put_with(choose, |op| {
            protected(op)
                .id("chooseItemTracks")
                .tag("Playback")
                .summary("Choose the version and tracks of a film or an episode")
                .description(
                    "Languages are kept for the film, or for the series of an episode; a \
                     version for this item. A commentary is not kept.",
                )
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

async fn choose(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(choice): Json<Choice>,
) -> Result<Json<ItemTracks>> {
    let file = choice.file_id.flatten();
    // Refuses an item out of reach and a file that is not of it.
    let shown = answer(&pool, &session, id, file).await?;
    let audio = choice.audio_track.flatten();
    let subtitle = choice.subtitle_track.flatten();
    // All of the choice is checked before any of it is written. A track of
    // another file is not there.
    let there = |tracks: &[tracks::Track], id| tracks.iter().any(|track| track.id == id);
    if audio.is_some_and(|id| !there(&shown.audio_tracks, id))
        || subtitle.is_some_and(|id| id != -1 && !there(&shown.subtitle_tracks, id))
    {
        return Err(hidden());
    }
    let wished = if audio.is_some() || subtitle.is_some() {
        let probe = probe(&pool, shown.file_id).await?;
        let choices = tracks::choose(
            &pool,
            session.user,
            shown.file_id,
            &probe,
            &mut Profile::default(),
            audio,
            subtitle,
        )
        .await?;
        let commentary = languages::wanted(&pool, session.user, shown.file_id)
            .await?
            .commentary();
        choices.wish(audio.is_some(), subtitle.is_some(), commentary)
    } else {
        Vec::new()
    };
    match choice.file_id {
        Some(Some(file)) => {
            sqlx::query(
                "INSERT INTO account_items(account_id,entity_id,position_unit,preferred_file_id)
                 VALUES($1,$2,'ms',$3) ON CONFLICT(account_id,entity_id)
                 DO UPDATE SET preferred_file_id=excluded.preferred_file_id,updated_at=now(),
                    position_unit=coalesce(account_items.position_unit,excluded.position_unit)",
            )
            .bind(session.user)
            .bind(id)
            .bind(file)
            .execute(&pool)
            .await?;
        }
        Some(None) => {
            sqlx::query(
                "UPDATE account_items SET preferred_file_id=NULL
                 WHERE position_unit IS NOT NULL AND account_id=$1 AND entity_id=$2",
            )
            .bind(session.user)
            .bind(id)
            .execute(&pool)
            .await?;
        }
        None => {}
    }
    if choice.audio_track == Some(None) {
        languages::forget(&pool, session.user, id, languages::AUDIO_KEYS).await?;
    }
    if choice.subtitle_track == Some(None) {
        languages::forget(&pool, session.user, id, languages::SUBTITLE_KEYS).await?;
    }
    languages::remember(&pool, session.user, id, wished).await?;
    Ok(Json(answer(&pool, &session, id, file).await?))
}

/// The stored streams of a file.
async fn probe(pool: &PgPool, file: Uuid) -> Result<serde_json::Value> {
    let mut conn = pool.acquire().await?;
    crate::library::inventory::facts::load(&mut conn, &[file])
        .await
        .map_err(ApiError::unavailable)?
        .remove(&file)
        .map(|facts| facts.probe)
        .ok_or_else(hidden)
}

async fn answer(
    pool: &PgPool,
    session: &Session,
    id: Uuid,
    file: Option<Uuid>,
) -> Result<ItemTracks> {
    // Not the whole item: its card costs more than all of this. Choosing the
    // versions refuses an item that this account cannot see.
    let (version, resume): (bool, i64) = sqlx::query_as(concat!(
        "SELECT p.preferred_file_id IS NOT NULL,
                coalesce(CASE WHEN p.position>=",
        resume_floor!("e.duration_ms"),
        " THEN p.position END,0) FROM entities e
         LEFT JOIN account_items p ON p.position_unit IS NOT NULL AND p.account_id=$1 AND p.entity_id=e.id
             AND p.position_unit='ms' AND NOT p.finished
         WHERE e.id=$2 AND e.kind IN ('movie','episode','music_video')"
    ))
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
    let probe = probe(pool, file_id).await?;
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
