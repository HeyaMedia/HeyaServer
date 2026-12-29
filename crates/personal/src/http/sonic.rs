use super::admin::admin;
use ::server::http::sonic::discovery;

use super::*;
use ::server::http::sonic::*;
use aide::axum::{
    ApiRouter,
    routing::{get_with, post_with},
};
use axum::Json;
use client::protected;
use sqlx::PgPool;
use uuid::Uuid;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .merge(stations::routes())
        .merge(blend::routes())
        .api_route(
            "/v1/admin/sonic",
            get_with(status, |op| {
                admin(op, "adminSonic")
                    .summary("Inspect analysis coverage, runtime and measured model providers")
                    .response::<200, Json<Vec<::server::sonic::SonicLibrary>>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/sonic",
            post_with(start, |op| {
                admin(op, "adminQueueSonic")
                    .summary("Queue missing audio analyses and configure scheduled analysis")
                    .response::<202, Json<SonicBatch>>()
            }),
        )
        .api_route(
            "/v1/items/{id}/sonic",
            get_with(details, |op| {
                protected(op)
                    .id("sonicProfile")
                    .tag("Music")
                    .summary("Get the current track's waveform, audio features and predictions")
                    .response::<200, Json<TrackAnalysis>>()
            }),
        )
        .api_route(
            "/v1/items/{id}/similar",
            get_with(similar, |op| {
                protected(op)
                    .id("similarMusic")
                    .tag("Music")
                    .summary("Find similar tracks, albums or artists in granted libraries")
                    .response::<200, Json<Vec<SimilarItem>>>()
            }),
        )
        .api_route(
            "/v1/music/mixes/{id}",
            get_with(lists::page, |op| {
                protected(op)
                    .id("musicMix")
                    .tag("Music")
                    .summary("Read one mix with the songs that its queue plays")
                    .response::<200, Json<lists::MixPage>>()
            }),
        )
        .api_route(
            "/v1/music/query",
            post_with(discovery::query, |op| {
                protected(op)
                    .id("musicQuery")
                    .tag("Music")
                    .summary("Find tracks by local styles, moods, tempo, key and voice")
                    .response::<200, Json<discovery::Matches>>()
            }),
        )
        .api_route(
            "/v1/items/{id}/music-credits",
            get_with(discovery::credits, |op| {
                protected(op)
                    .id("musicCredits")
                    .tag("Music")
                    .summary("Find credited local artists on an album or artist's releases")
                    .response::<200, Json<Vec<discovery::Credit>>>()
            }),
        )
        .api_route(
            "/v1/music/mixes",
            get_with(mix_options, |op| {
                protected(op)
                    .id("musicMixes")
                    .tag("Music")
                    .summary("List the personal music mixes, the fixed ones and those made for this account")
                    .response::<200, Json<Vec<mixes::MixOption>>>()
            }),
        )
        .api_route(
            "/v1/music/mixes/refresh",
            post_with(refresh_mixes, |op| {
                protected(op)
                    .id("refreshMusicMixes")
                    .tag("Music")
                    .summary("Make a new set of the mixes made for this account")
                    .description("Returns the mix list with the new set. One request runs at a time per account, and at most one a minute: `429` with `busy` or `too_soon`.")
                    .response::<200, Json<Vec<mixes::MixOption>>>()
                    .response::<429, Json<super::Problem>>()
            }),
        )
        .api_route(
            "/v1/music/queue",
            get_with(mix_queue, |op| {
                protected(op)
                    .id("musicQueue")
                    .tag("Music")
                    .summary("Generate an ordered queue from a mix or a radio seed")
                    .response::<200, Json<Vec<Uuid>>>()
                    .response::<400, Json<super::Problem>>()
                    .response::<404, Json<super::Problem>>()
                    .response::<429, Json<super::Problem>>()
            }),
        )
}
