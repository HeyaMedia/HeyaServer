mod covers;
mod scrobbling;
mod sessions;
mod tokens;
use super::*;
use ::server::http::profile::*;
use aide::axum::{
    ApiRouter,
    routing::{delete_with, get_with, post_with, put_with},
};
use axum::{Json, extract::DefaultBodyLimit};
use client::{Identity, Session, hidden, protected, signed_in};
use openapi::text_media_type;
use sqlx::PgPool;

pub fn routes(devices: ApiRouter<PgPool>) -> ApiRouter<PgPool> {
    ApiRouter::new()
        .merge(dj::routes())
        .merge(sharing::routes())
        .api_route(
            "/v1/sessions",
            get_with(sessions::list, |op| {
                signed_in(op)
                    .id("listOwnSessions")
                    .tag("Sessions")
                    .summary("List the current account's active sign-ins")
                    .response::<200, Json<Vec<sessions::DeviceSession>>>()
            }),
        )
        .api_route(
            "/v1/sessions/{id}",
            delete_with(sessions::revoke, |op| {
                signed_in(op)
                    .id("revokeOwnSession")
                    .tag("Sessions")
                    .summary("Revoke one session of the current account and its file tickets")
                    .response::<204, ()>()
                    .response::<400, Json<Problem>>()
            }),
        )
        .merge(devices)
        .api_route(
            "/v1/account/tokens",
            get_with(tokens::list, |op| {
                signed_in(op)
                    .id("listApiTokens")
                    .tag("Sessions")
                    .summary("List the current account's personal API tokens")
                    .response::<200, Json<Vec<tokens::ApiToken>>>()
            })
            .post_with(tokens::create, |op| {
                use super::admin::errors;
                let op = errors::<400>(signed_in(op), &["invalid_input"]);
                errors::<409>(op, &["token_limit"])
                    .id("createApiToken")
                    .tag("Sessions")
                    .summary("Create a personal API token and return its secret once")
                    .response::<201, Json<tokens::CreatedApiToken>>()
            }),
        )
        .api_route(
            "/v1/account/tokens/{id}",
            delete_with(tokens::revoke, |op| {
                signed_in(op)
                    .id("revokeApiToken")
                    .tag("Sessions")
                    .summary("Revoke one API token of the current account and its file tickets")
                    .response::<204, ()>()
                    .response::<400, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/account/scrobbling",
            get_with(scrobbling::read, |op| {
                signed_in(op)
                    .id("readScrobbling")
                    .tag("Profile")
                    .summary("Read where the current account's completed songs are sent")
                    .response::<200, Json<scrobbling::Scrobbling>>()
            }),
        )
        .api_route(
            "/v1/account/scrobbling/listenbrainz",
            put_with(scrobbling::connect, |op| {
                use super::admin::errors;
                let op = errors::<400>(signed_in(op), &["invalid_input", "token_refused"]);
                errors::<503>(op, &["service_unavailable"])
                    .id("connectListenBrainz")
                    .tag("Profile")
                    .summary("Store a ListenBrainz token and send songs completed from now on")
                    .response::<200, Json<scrobbling::Scrobbling>>()
            })
            .patch_with(scrobbling::settings, |op| {
                use super::admin::errors;
                errors::<409>(signed_in(op), &["not_connected"])
                    .id("configureListenBrainz")
                    .tag("Profile")
                    .summary("Turn the sending of loved songs on or off")
                    .response::<200, Json<scrobbling::Scrobbling>>()
            })
            .delete_with(scrobbling::disconnect, |op| {
                signed_in(op)
                    .id("disconnectListenBrainz")
                    .tag("Profile")
                    .summary("Forget the ListenBrainz token and stop sending songs")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/account/scrobbling/listenbrainz/import",
            get_with(scrobbling::import_status, |op| {
                signed_in(op)
                    .id("readListenBrainzImport")
                    .tag("Profile")
                    .summary("Read the progress of the ListenBrainz history import")
                    .response::<200, Json<scrobbling::HistoryImport>>()
            })
            .post_with(scrobbling::start_import, |op| {
                use super::admin::errors;
                errors::<409>(signed_in(op), &["not_connected"])
                    .id("startListenBrainzImport")
                    .tag("Profile")
                    .summary("Add past ListenBrainz listens of songs here to the play history")
                    .response::<202, Json<scrobbling::HistoryImport>>()
            }),
        )
        .api_route(
            "/v1/profile/history",
            get_with(history::read, |op| {
                protected(op)
                    .id("listeningHistory")
                    .tag("Profile")
                    .summary("List recent listening progress")
                    .response::<200, Json<history::History>>()
                    .response::<400, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/profile/changes",
            get_with(changes::read, |op| {
                op.security_requirement("session")
                    .id("profileChanges")
                    .tag("Profile")
                    .summary("Read the current profile sections")
                    .response::<200, Json<changes::Feed>>()
                    .response::<400, Json<TimedProblem>>()
                    .response::<401, Json<TimedProblem>>()
                    .response::<503, Json<TimedProblem>>()
            }),
        )
        .api_route(
            "/v1/profile/{section}/ops",
            post_with(
                |session, pool, section, input| {
                    ops::apply(session, pool, section, input, |db, user, cursor| {
                        Box::pin(heya_browse::http::client::browse::queue::queue_page(
                            db, user, cursor,
                        ))
                    })
                },
                |op| {
                    op.security_requirement("session")
                        .id("applyProfileOperation")
                        .tag("Profile")
                        .summary("Apply one guarded edit to a profile section")
                        .response::<200, Json<ops::Applied>>()
                        .response::<400, Json<TimedProblem>>()
                        .response::<401, Json<TimedProblem>>()
                        .response::<404, Json<TimedProblem>>()
                        .response::<409, Json<ops::ConflictBody>>()
                        .response::<410, Json<ops::Expired>>()
                        .response::<413, Json<TimedProblem>>()
                        .response::<500, Json<TimedProblem>>()
                        .response::<503, Json<TimedProblem>>()
                },
            ),
        )
        .api_route(
            "/v1/profile/{section}",
            get_with(read, |op| {
                protected(op)
                    .id("readProfileSection")
                    .tag("Profile")
                    .summary("Read a page of private profile entries")
                    .response::<200, Json<Page>>()
                    .response::<400, Json<Problem>>()
                    .response::<409, Json<Problem>>()
            })
            .patch_with(change, |op| {
                protected(op)
                    .id("changeProfileSection")
                    .tag("Profile")
                    .summary("Apply changes at the supplied section revision")
                    .response::<200, Json<Revision>>()
                    .response::<400, Json<Problem>>()
                    .response::<409, Json<Problem>>()
                    .response_with::<413, String, _>(|r| {
                        text_media_type(r, "text/plain").description("Request body too large")
                    })
            }),
        )
        .layer(DefaultBodyLimit::max(512 * 1024))
        .merge(covers::routes())
        .merge(scrobbling::routes())
}
