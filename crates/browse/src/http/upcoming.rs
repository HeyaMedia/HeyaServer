use super::*;
use ::server::http::upcoming::*;
use aide::axum::{ApiRouter, routing::get_with};
use axum::Json;
use client::protected;
use sqlx::PgPool;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/upcoming/calendar",
            get_with(calendar::calendar, |op| {
                protected(op)
                    .id("episodeCalendar")
                    .tag("Library")
                    .summary("List the known episodes of a date window")
                    .response::<200, Json<calendar::Calendar>>()
            }),
        )
        .api_route(
            "/v1/series/{id}/missing",
            get_with(missing::series, |op| {
                protected(op)
                    .id("missingSeriesEpisodes")
                    .tag("Library")
                    .summary("List the aired episodes of a series that are not on the server")
                    .response::<200, Json<missing::Report>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/libraries/{id}/missing",
            get_with(missing::library, |op| {
                protected(op)
                    .id("missingLibraryEpisodes")
                    .tag("Library")
                    .summary("List the series of a library that miss aired episodes")
                    .response::<200, Json<missing::Listing>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/upcoming",
            get_with(upcoming, |op| {
                protected(op)
                    .id("upcomingEpisodes")
                    .tag("Library")
                    .summary("List the next episodes of the library's running series")
                    .response::<200, Json<Upcoming>>()
            }),
        )
}
