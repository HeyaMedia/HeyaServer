use super::openapi::{media_types, request_header, response_header};
use axum::body::Bytes;

use super::*;
use ::server::http::people::*;
use aide::axum::{ApiRouter, routing::get_with};
use axum::Json;
use client::protected;
use sqlx::PgPool;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/people/{id}",
            get_with(person, |op| {
                protected(op)
                    .id("person")
                    .tag("Library")
                    .summary("Read an actor’s or crew member’s biography and best known titles")
                    .response::<200, Json<Person>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/people/{id}/artwork/portrait",
            get_with(picture, |op| {
                request_header(op, "If-None-Match", "Entity tag from an earlier preview.")
                    .with(protected)
                    .id("personPortrait")
                    .tag("Library")
                    .summary("Read a sized portrait of a credited person")
                    .response_with::<200, Bytes, _>(|r| {
                        response_header(r, "ETag", "Entity tag for the returned preview.")
                            .with(|r| media_types(r, &["image/webp"]))
                            .description("Sized WebP image")
                    })
                    .response_with::<304, (), _>(|r| {
                        response_header(r, "ETag", "Entity tag for the matching preview.")
                            .description("The preview matches If-None-Match")
                    })
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/people/{id}/photos/{key}",
            get_with(photo, |op| {
                request_header(op, "If-None-Match", "Entity tag from an earlier preview.")
                    .with(protected)
                    .id("personPhoto")
                    .tag("Library")
                    .summary("Read one of the sized photos of a credited person")
                    .response_with::<200, Bytes, _>(|r| {
                        response_header(r, "ETag", "Entity tag for the returned preview.")
                            .with(|r| media_types(r, &["image/webp"]))
                            .description("Sized WebP image")
                    })
                    .response_with::<304, (), _>(|r| {
                        response_header(r, "ETag", "Entity tag for the matching preview.")
                            .description("The preview matches If-None-Match")
                    })
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/people/{id}/known-for/{kind}/{tmdb_id}/poster",
            get_with(poster, |op| {
                request_header(op, "If-None-Match", "Entity tag from an earlier preview.")
                    .with(protected)
                    .id("knownForPoster")
                    .tag("Library")
                    .summary("Read the poster of a title that a person is known for")
                    .response_with::<200, Bytes, _>(|r| {
                        response_header(r, "ETag", "Entity tag for the returned preview.")
                            .with(|r| media_types(r, &["image/webp"]))
                            .description("Sized WebP image")
                    })
                    .response_with::<304, (), _>(|r| {
                        response_header(r, "ETag", "Entity tag for the matching preview.")
                            .description("The preview matches If-None-Match")
                    })
                    .response::<404, Json<Problem>>()
            }),
        )
}
