use aide::OperationInput;
use axum::{extract::FromRequestParts, http::request::Parts};
mod accounts;
mod acoustid;
mod addresses;
mod ai;
mod apps;
mod cards;
mod casting;
mod certificate;
mod clean_up;
mod dashboard;
mod devices;
mod domain;
mod engine;
mod folders;
mod inventory;
pub mod metadata;
mod music_steps;
mod network;
mod requests;
mod router;
mod sample;
mod secure;
mod short_songs;
mod stream_limits;
mod subtitles;
mod translation;
#[cfg(unix)]
mod trash;
mod unmeasured_songs;
use super::*;
use ::server::http::admin::*;
use aide::axum::{
    ApiRouter,
    routing::{delete_with, get_with, patch_with, post_with, put_with},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use client::{Identity, hidden};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub fn routes() -> ApiRouter<PgPool> {
    let routes = ApiRouter::new()
        .api_route(
            "/v1/admin/hardware",
            get_with(hardware, |op| {
                admin(op, "adminHardware")
                    .summary("Inspect device candidates, measured pipelines and current load")
                    .response::<200, Json<crate::accelerator::Diagnostics>>()
            }),
        )
        .merge(dashboard::routes())
        .merge(database::routes())
        .merge(engine::routes())
        .merge(folders::routes())
        .merge(accounts::routes())
        .merge(apps::routes())
        .merge(cards::routes())
        .merge(history::routes())
        .merge(inventory::routes())
        .merge(libraries::routes())
        .merge(operations::routes())
        .merge(sample::routes())
        .merge(clean_up::routes())
        .merge(short_songs::routes())
        .merge(unmeasured_songs::routes())
        .merge(stream_limits::routes())
        .merge(subtitles::routes())
        .merge(acoustid::routes())
        .merge(support::routes())
        .merge(metadata::routes())
        .merge(music_steps::routes())
        .merge(network::routes())
        .merge(addresses::routes())
        .merge(casting::routes())
        .merge(devices::routes())
        .merge(certificate::routes())
        .merge(domain::routes())
        .merge(secure::routes())
        .merge(router::routes())
        .merge(system::routes())
        .merge(translation::routes())
        .merge(ai::routes())
        .merge(requests::routes());
    #[cfg(unix)]
    let routes = routes.merge(trash::routes());
    routes
}
