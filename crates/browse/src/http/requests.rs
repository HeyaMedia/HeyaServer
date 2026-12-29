use super::*;
use ::server::http::requests::*;
use aide::axum::{
    ApiRouter,
    routing::{delete_with, get_with},
};
use axum::Json;
use client::protected;
use sqlx::PgPool;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/requests",
            get_with(list, |op| {
                protected(op)
                    .id("requests")
                    .tag("Library")
                    .summary("List what this account requested, newest first")
                    .description("Only administrators can list the requests of all accounts.")
                    .response::<200, Json<Requests>>()
                    .response::<403, Json<Problem>>()
            })
            .post_with(ask, |op| {
                protected(op)
                    .id("request")
                    .tag("Library")
                    .summary("Request a film, a series or an album")
                    .description("The same title again gives the same request, with the seasons of both. Problem codes include `request_not_allowed`, `requests_not_connected`, `requests_unavailable`, `request_unknown` for a title that nobody can find by this ID yet, and `request_refused` with the reason in `value`.")
                    .response::<200, Json<Asked>>()
                    .response::<400, Json<Problem>>()
                    .response::<403, Json<Problem>>()
                    .response::<404, Json<Problem>>()
                    .response::<409, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/requests/{id}",
            delete_with(withdraw, |op| {
                protected(op)
                    .id("withdrawRequest")
                    .tag("Library")
                    .summary("Take a request back")
                    .description("An account can do this until its request is approved, and an administrator with every request. No file is deleted.")
                    .response::<204, ()>()
                    .response::<404, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/requests/search",
            get_with(search, |op| {
                protected(op)
                    .id("searchRequestable")
                    .tag("Library")
                    .summary("Find titles that can be requested and that this account does not have")
                    .description("The words go through HeyArr to heya.media. It takes an account that may request.")
                    .response::<200, Json<Requestable>>()
                    .response::<400, Json<Problem>>()
                    .response::<403, Json<Problem>>()
                    .response::<409, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/requests/pictures/{code}/{source}",
            get_with(picture, |op| {
                protected(op)
                    .id("requestPicture")
                    .tag("Library")
                    .summary("Read the poster or cover of a title that can be requested")
                    .description("The other answers about requests give this address.")
                    .response::<200, ()>()
                    .response::<404, Json<Problem>>()
            }),
        )
}
