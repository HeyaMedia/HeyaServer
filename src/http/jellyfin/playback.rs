//! What an app asks before it plays a title.

use axum::{Json, body::Bytes, extract::State};
use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;

use super::{
    answer::{Answer, id},
    item::json,
    lists::{Names, exists, named},
    media::{self, MediaSource},
    params::Params,
    session::Caller,
    subtitles,
};

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct PlaybackInfo {
    media_sources: Vec<MediaSource>,
    play_session_id: Option<String>,
    error_code: Option<&'static str>,
}

/// The files that the app can open. Heya gives them as they are, so what the
/// app says about its own abilities changes only the format of subtitles.
pub(super) async fn info(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
    query: Params,
    body: Bytes,
) -> Answer<Json<Value>> {
    let item = named(&names, "item")?;
    exists(&pool, &caller, item).await?;
    let said = Params::body(&body)?.or(query);
    caller.is(said.id("userid")?)?;
    let mut sources = media::sources(&pool, &caller, &[item])
        .await?
        .remove(&item)
        .unwrap_or_default();
    let wanted = said.get("mediasourceid");
    if let Some(file) = media::chosen(&pool, &caller, item, wanted).await? {
        sources.retain(|source| source.file == file);
    }
    let profile = Params::nested(&body, "deviceprofile");
    for source in &mut sources {
        subtitles::place(item, source, &profile);
    }
    let playable = !sources.is_empty();
    json(&PlaybackInfo {
        media_sources: sources,
        play_session_id: playable.then(|| id(uuid::Uuid::new_v4())),
        error_code: (!playable).then_some("NoCompatibleStream"),
    })
}
