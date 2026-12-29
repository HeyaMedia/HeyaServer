use super::admin::admin;
use ::server::http::playback::plan::Plan;
use axum::body::Bytes;

use super::*;
use ::server::http::playback::*;
use aide::axum::{
    ApiRouter,
    routing::{delete_with, get_with, post_with},
};
use axum::Json;
use client::protected;
mod delivery;
use delivery::*;
use openapi::{media_types, text_media_type};
use sqlx::PgPool;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .merge(audio::routes())
        .merge(intent::routes())
        .merge(languages::routes())
        .merge(tracks::discovery::routes())
        .merge(tracks::downloads::routes())
        .merge(tracks::item::routes())
        .merge(on_screen::routes())
        .merge(tracks::styled::routes())
        // Outside the OpenAPI document: only the native player reads it.
        .route(
            "/v1/playback/{id}/audio.m4a",
            axum::routing::get(copies::serve),
        )
        // A download, for a client that keeps songs on its disk.
        .route(
            "/v1/files/{id}/audio.m4a",
            axum::routing::get(copies::download),
        )
        .api_route(
            "/v1/files/{id}/plan",
            post_with(explain, |op| {
                protected(op)
                    .id("playbackPlan")
                    .tag("Playback")
                    .summary("Choose direct play, remux, audio conversion or video transcoding")
                    .response::<200, Json<Plan>>()
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
                    .response::<429, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/files/{id}/playback",
            post_with(start, |op| {
                protected(op)
                    .id("startPlayback")
                    .tag("Playback")
                    .summary("Create a seekable four-hour playback session")
                    .response::<201, Json<Started>>()
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
                    .response::<429, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/files/{id}/preview",
            get_with(preview, |op| {
                protected(op)
                    .id("previewFrame")
                    .tag("Playback")
                    .summary("Render a JPEG preview at the requested position")
                    .response_with::<200, Bytes, _>(|r| media_types(r, &["image/jpeg"]))
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
                    .response::<429, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/playback/{id}",
            get_with(check, |op| {
                protected(op)
                    .id("checkPlayback")
                    .tag("Playback")
                    .summary("Check that this login can still play a buffered stream")
                    .response::<204, ()>()
                    .response::<503, Json<Problem>>()
            })
            .delete_with(close, |op| {
                protected(op)
                    .id("closePlayback")
                    .tag("Playback")
                    .summary("End playback and invalidate its file URLs")
                    .response::<204, ()>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/playback/{id}/stream.mp4",
            get_with(progressive::serve, |op| {
                ticketed(op)
                    .id("playbackMp4")
                    .tag("Playback")
                    .summary("Stream fragmented MP4 from the session's file position")
                    .response_with::<200, Bytes, _>(|r| media_types(r, &["video/mp4"]))
                    .response::<409, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/playback/{id}/index.m3u8",
            get_with(playlist, |op| {
                ticketed(op)
                    .id("playbackPlaylist")
                    .tag("Playback")
                    .summary("Read the ticketed HLS playlist")
                    .response_with::<200, String, _>(|r| {
                        text_media_type(r, "application/vnd.apple.mpegurl")
                    })
            }),
        )
        .api_route(
            "/v1/playback/{id}/segments/{part}",
            get_with(segment, |op| {
                ticketed(op)
                    .id("playbackSegment")
                    .tag("Playback")
                    .summary("Read a ticketed MPEG-TS or MP4 segment")
                    .response_with::<200, Bytes, _>(|r| {
                        media_types(r, &["video/mp2t", "video/mp4"])
                    })
                    .response::<409, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/playback/{id}/subtitles.json",
            get_with(subtitle_cues, |op| {
                ticketed(op)
                    .id("playbackCues")
                    .tag("Playback")
                    .summary("Read plain subtitle cues in absolute file time")
                    .response::<200, Json<Vec<cues::Cue>>>()
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/playback/{id}/subtitles.vtt",
            get_with(subtitle, |op| {
                ticketed(op)
                    .id("playbackSubtitles")
                    .tag("Playback")
                    .summary("Read the selected text subtitle stream as WebVTT")
                    .response_with::<200, String, _>(|r| text_media_type(r, "text/vtt"))
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/admin/playback",
            get_with(list, |op| {
                admin(op, "adminPlayback")
                    .summary("Inspect playback choices, segment activity and acceleration")
                    .response::<200, Json<Vec<Playback>>>()
            }),
        )
        .api_route(
            "/v1/admin/playback/{id}",
            delete_with(stop, |op| {
                admin(op, "adminStopPlayback")
                    .summary("Revoke a playback session and stop in-flight segment work")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/playback/{id}/commands",
            post_with(command_player, |op| {
                admin(op, "adminCommandPlayback")
                    .summary("Pause, resume or message the player of a playback session")
                    .input::<Json<PlaybackCommand>>()
                    .response::<202, ()>()
            }),
        )
}
