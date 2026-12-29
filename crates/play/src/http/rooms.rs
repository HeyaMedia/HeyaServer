use super::*;
use ::server::http::rooms::*;
use aide::axum::{
    ApiRouter,
    routing::{delete_with, get_with, post_with, put_with},
};
use axum::Json;
use sqlx::PgPool;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/time",
            get_with(time, |op| {
                op.id("serverTime")
                    .tag("Service")
                    .summary("Read the server's clock")
                    .response::<200, Json<Clock>>()
            }),
        )
        .api_route(
            "/v1/account/rooms",
            get_with(members::settings, |o| {
                op(o, "roomSettings", "Read whether others may invite the account")
                    .response::<200, Json<members::Settings>>()
            })
            .put_with(members::change_settings, |o| {
                op(o, "setRoomSettings", "Set whether others may invite the account")
                    .response::<200, Json<members::Settings>>()
                    .response::<403, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/rooms/current",
            get_with(members::current, |o| {
                op(o, "currentRoom", "Read the room that the account is in, and its invitations")
                    .response::<200, Json<members::Current>>()
            }),
        )
        .api_route(
            "/v1/rooms",
            post_with(members::start, |o| {
                changing(o, "startRoom", "Start a room").description(
                    "The account leaves the room it is in. Queue and messages exist as long as the room: they are deleted with it, ten minutes after the last member left. Administrators do not see the messages of a room that they are not in.",
                )
            }),
        )
        .api_route(
            "/v1/rooms/join",
            post_with(members::join_by_link, |o| {
                changing(o, "joinRoomByLink", "Join a room by its link")
            }),
        )
        .api_route(
            "/v1/rooms/{id}",
            delete_with(members::end, |o| {
                op(o, "endRoom", "End a room for all")
                    .description("Only for `manager_id`.")
                    .response::<204, ()>()
                    .response::<403, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/rooms/{id}/join",
            post_with(members::join, |o| {
                changing(o, "joinRoom", "Accept an invitation, or come back")
            }),
        )
        .api_route(
            "/v1/rooms/{id}/decline",
            post_with(members::decline, |o| {
                op(o, "declineRoom", "Decline an invitation").response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/rooms/{id}/leave",
            post_with(members::leave, |o| {
                op(o, "leaveRoom", "Leave a room").response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/rooms/{id}/play",
            post_with(entries::play, |o| {
                changing(o, "playRoom", "Play the present entry for all").description(
                    "Succeeds when it plays already. A request that means another entry answers 409 `room_changed`.",
                )
            }),
        )
        .api_route(
            "/v1/rooms/{id}/pause",
            post_with(entries::pause, |o| {
                changing(o, "pauseRoom", "Pause for all")
            }),
        )
        .api_route(
            "/v1/rooms/{id}/seek",
            post_with(entries::seek, |o| {
                changing(o, "seekRoom", "Go to another place for all")
            }),
        )
        .api_route(
            "/v1/rooms/{id}/select",
            post_with(entries::select, |o| {
                changing(o, "selectInRoom", "Play another entry for all")
            }),
        )
        .api_route(
            "/v1/rooms/{id}/continue",
            post_with(entries::go_on, |o| {
                changing(o, "continueRoom", "Go on without those who are not ready")
            }),
        )
        .api_route(
            "/v1/rooms/{id}/items",
            get_with(entries::list, |o| {
                op(o, "roomItems", "Read a part of the queue")
                    .response::<200, Json<entries::Entries>>()
            })
            .post_with(entries::add, |o| {
                op(o, "addToRoom", "Add titles to the queue")
                    .response::<200, Json<entries::Added>>()
                    .response::<400, Json<Problem>>()
                    .response::<409, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/rooms/{id}/items/{entry}",
            put_with(entries::reorder, |o| {
                changing(o, "moveInRoom", "Move an entry of the queue")
            })
            .delete_with(entries::remove, |o| {
                changing(o, "removeFromRoom", "Take an entry out of the queue")
            }),
        )
        .api_route(
            "/v1/rooms/{id}/people",
            get_with(members::people, |o| {
                op(o, "roomPeople", "List the accounts that can be invited")
                    .response::<200, Json<members::People>>()
            }),
        )
        .api_route(
            "/v1/rooms/{id}/members",
            post_with(members::invite, |o| {
                changing(o, "inviteToRoom", "Invite accounts")
            }),
        )
        .api_route(
            "/v1/rooms/{id}/members/{account}",
            delete_with(members::remove, |o| {
                changing(o, "removeFromRoomMembers", "Remove a member or an invitation")
                    .description("Only for `manager_id`. Somebody removed comes back only by a new invitation.")
                    .response::<403, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/rooms/{id}/link",
            post_with(members::new_link, |o| {
                op(o, "newRoomLink", "Make a new link")
                    .description("Only for `manager_id`. The old link ends. The link is shown once, needs a sign-in of this server, and ends with the room.")
                    .response::<200, Json<members::Link>>()
                    .response::<403, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/rooms/{id}/messages",
            get_with(chat::list, |o| {
                op(o, "roomMessages", "Read the messages since the last one")
                    .response::<200, Json<chat::Messages>>()
            })
            .post_with(chat::send, |o| {
                op(o, "sendToRoom", "Send a message or a reaction")
                    .response::<200, Json<chat::Message>>()
                    .response::<400, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/rooms/{id}/messages/{message}",
            delete_with(chat::delete, |o| {
                op(o, "deleteRoomMessage", "Delete a message").response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/rooms/{id}/output",
            put_with(chat::output, |o| {
                op(o, "reportToRoom", "Report whether the app is ready and where it is")
                    .description("On a change, and every ten seconds while something plays.")
                    .response::<204, ()>()
                    .response::<400, Json<Problem>>()
            }),
        )
}
