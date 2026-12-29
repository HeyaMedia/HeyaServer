use super::*;
use ::server::http::players::*;
use aide::axum::{
    ApiRouter,
    routing::{get_with, post_with, put_with},
};
use axum::Json;
use client::protected;
use sqlx::PgPool;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route("/v1/players", get_with(list, |op| {
            protected(op).id("players").tag("Playback")
                .summary("List the account's players")
                .response::<200, Json<Players>>()
        }))
        .api_route("/v1/players/current", put_with(report, |op| {
            protected(op).id("reportPlayer").tag("Playback")
                .summary("Report what this session's player does")
                .description("Send a report when playback changes, and every 15 seconds while it runs or while no WebSocket is open. The server forgets a player after 45 seconds without one, or when the session's WebSocket closes. A silent player stays as long as its WebSocket is open. A player that starts pauses the others.")
                .response::<204, ()>()
                .response::<400, Json<Problem>>()
        }))
        .api_route("/v1/players/{id}/commands", post_with(command, |op| {
            protected(op).id("commandPlayer").tag("Playback")
                .summary("Control another player of the account")
                .description("The player receives the command as a `command` event on its WebSocket. For a player with the kind `cast`, the server does it. The answer does not wait for the device: its `state` in the list is `connecting`, and `unreachable` when it does not answer.")
                .response::<202, ()>()
                .response::<400, Json<Problem>>()
        }))
}
