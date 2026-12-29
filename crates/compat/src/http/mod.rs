pub use ::server::http::*;

mod app_passwords;
pub mod jellyfin;
pub mod subsonic;
use aide::axum::{
    ApiRouter,
    routing::{get_with, post_with},
};
use axum::{Json, Router};
use client::signed_in;
use jellyfin::quick;
use sqlx::PgPool;
pub fn fallback(pool: PgPool, web: Option<Web>) -> Router {
    subsonic::or(pool.clone(), jellyfin::or_web(pool, web))
}

pub fn devices() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/devices/codes/{code}",
            get_with(quick::look, |op| {
                use ::server::http::admin::errors;
                errors::<429>(signed_in(op), &["too_many_attempts"])
                    .id("waitingDevice")
                    .tag("Sessions")
                    .summary("Show the device that waits with this code")
                    .description("A television shows six digits for five minutes. Show the user what asks before they allow it.")
                    .response::<200, Json<quick::WaitingDevice>>()
            })
            .post_with(quick::allow, |op| {
                use ::server::http::admin::errors;
                errors::<429>(signed_in(op), &["too_many_attempts"])
                    .id("allowDevice")
                    .tag("Sessions")
                    .summary("Sign the device with this code in to the current account")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/account/app-passwords",
            post_with(app_passwords::create, |op| {
                use ::server::http::admin::errors;
                let op = errors::<400>(signed_in(op), &["invalid_input"]);
                errors::<409>(op, &["name_taken", "not_ready", "password_limit"])
                    .id("createAppPassword")
                    .tag("Sessions")
                    .summary("Create a password for one music app and return it once")
                    .response::<201, Json<app_passwords::CreatedAppPassword>>()
            }),
        )
}

pub mod music;
pub mod apps {
    pub use super::music;
    pub use ::server::http::apps::*;
}
