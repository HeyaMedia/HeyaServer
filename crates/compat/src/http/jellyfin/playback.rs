//! What an app asks before it plays a title.

use axum::{Json, body::Bytes, extract::State, http::StatusCode};
use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;

use super::{
    answer::{Answer, id},
    item::json,
    lists::{Names, exists, named},
    media::{self, MediaSource},
    music,
    params::Params,
    profile::Wish,
    session::Caller,
    subtitles,
};
use crate::http::playback::{self, AppWay};

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct PlaybackInfo {
    media_sources: Vec<MediaSource>,
    play_session_id: Option<String>,
    error_code: Option<&'static str>,
}

/// The files that the app can open, each as it is or as a stream that Heya makes
/// for it. Nothing is started: apps ask this without playing.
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
    let play = id(uuid::Uuid::new_v4());
    let song = music::kind_of(&pool, &caller, item).await? == Some("track");
    let device = playback::Abilities::of(&pool, caller.heya().id).await?;
    for source in &mut sources {
        if song {
            music::offer(item, source, &said, &profile);
            continue;
        }
        let wish = Wish::read(source, &said, &profile, &device);
        let player = wish.player(source, device);
        let session = caller.heya();
        match playback::plan_for_app(&pool, &session, source.file, &player).await {
            Ok(AppWay::Original) => {}
            Ok(AppWay::Stream { .. }) if !wish.hls => {
                source.supports_direct_play = false;
                source.supports_direct_stream = false;
                source.supports_transcoding = false;
            }
            Ok(AppWay::Stream { mp4 }) => {
                source.supports_direct_play = false;
                source.supports_direct_stream = false;
                source.supports_transcoding = true;
                source.transcoding_sub_protocol = "hls";
                source.transcoding_container = Some(if mp4 { "mp4" } else { "ts" });
                source.transcoding_url = Some(format!(
                    "/Videos/{}/master.m3u8?MediaSourceId={}&PlaySessionId={play}&{}",
                    id(item),
                    source.id,
                    wish.address()
                ));
            }
            Err(error)
                if error.status() == StatusCode::UNAUTHORIZED
                    || error.status().is_server_error() =>
            {
                return Err(error.into());
            }
            // No stream can be made of it. The app may still know the format.
            Err(_) => {
                source.supports_direct_play &= wish.direct || wish.unsure;
                source.supports_direct_stream &= wish.direct || wish.unsure;
                source.supports_transcoding = false;
            }
        }
        subtitles::place(item, source, &profile);
        if wish.audio.is_some() {
            source.default_audio_stream_index = wish.audio;
        }
    }
    sources.retain(|source| source.supports_direct_play || source.supports_transcoding);
    let playable = !sources.is_empty();
    json(&PlaybackInfo {
        media_sources: sources,
        play_session_id: playable.then_some(play),
        error_code: (!playable).then_some("NoCompatibleStream"),
    })
}
