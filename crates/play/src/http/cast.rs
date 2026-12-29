use super::*;
use ::server::http::cast::*;
use aide::axum::{ApiRouter, routing::put_with};
use axum::Json;
use client::protected;
use sqlx::PgPool;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/players/nearby",
            put_with(nearby, |op| {
                protected(op)
                    .id("reportNearbyDevices")
                    .tag("Playback")
                    .summary("Report the Chromecasts that this app sees on its network")
                    .description("The list replaces the last one of this sign-in. Send it when it changes and every five minutes, also when it is empty: an app at home then gets the devices that an administrator added by hand. Devices that the account may not use are left out. A device is a player of the account while one of its apps sees it, and while the server plays there. `not_a_private_address` means that a device is not at home.")
                    .response::<204, ()>()
                    .response::<400, Json<Problem>>()
                    .response::<403, Json<Problem>>()
            }),
        )
        // Outside the OpenAPI document: only a device that plays reads it.
        .route(
            "/v1/players/pictures/{key}",
            axum::routing::get(picture),
        )
        .route(
            "/v1/players/streams/{name}",
            axum::routing::get(stream::send),
        )
}
