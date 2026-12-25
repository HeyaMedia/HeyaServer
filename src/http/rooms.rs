//! Rooms: people of this server play the same titles at the same time. The
//! server holds the queue, the place and the clock, and each member plays with
//! their own account and rights. The app calls a room a party.

mod change;
mod chat;
mod clock;
mod entries;
mod live;
mod members;
mod state;
mod view;

use aide::{
    axum::{
        ApiRouter,
        routing::{delete_with, get_with, post_with, put_with},
    },
    transform::TransformOperation,
};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    ApiError, Problem,
    client::{Session, protected},
};
pub(super) use clock::Arrival;
pub(crate) use clock::keep_rooms;
pub(super) use live::{Signal, subscribe};
use state::{Entry, Room};
use view::RoomView;

const MEMBERS: usize = 16;
const QUEUE: usize = 500;
/// Entries in one request.
const REQUEST: usize = 100;

type Answer = Result<Json<RoomView>, Refusal>;

/// Why a request changed nothing.
enum Refusal {
    Api(ApiError),
    /// The state is not the one that the request means.
    Changed,
    /// The same, with the state that holds. [`told`] makes it.
    Shown(Box<RoomView>),
}

impl Refusal {
    fn code(status: StatusCode, code: &'static str) -> Self {
        Self::Api(ApiError::new(status, code))
    }
    fn invalid() -> Self {
        Self::code(StatusCode::BAD_REQUEST, "invalid_input")
    }
    fn not_found() -> Self {
        Self::code(StatusCode::NOT_FOUND, "not_found")
    }
    /// Also for a room that somebody is not in: it does not exist for them.
    fn ended() -> Self {
        Self::code(StatusCode::NOT_FOUND, "room_ended")
    }
    fn too_fast() -> Self {
        Self::code(StatusCode::TOO_MANY_REQUESTS, "too_fast")
    }
}

impl From<ApiError> for Refusal {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}
impl From<sqlx::Error> for Refusal {
    fn from(error: sqlx::Error) -> Self {
        // Two devices of an account at once: the first one is in a room.
        let twice = error
            .as_database_error()
            .is_some_and(|error| error.constraint() == Some("room_members_one_room"));
        if twice {
            return Self::code(StatusCode::CONFLICT, "in_another_room");
        }
        Self::Api(error.into())
    }
}
impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        match self {
            Self::Api(error) => error.into_response(),
            Self::Changed => changed(None),
            Self::Shown(room) => changed(Some(*room)),
        }
    }
}
fn changed(room: Option<RoomView>) -> Response {
    let body = RoomChanged {
        code: "room_changed",
        room,
    };
    (StatusCode::CONFLICT, Json(body)).into_response()
}
impl aide::OperationOutput for Refusal {
    type Inner = Problem;
}

/// A change that was refused, with the room as it is now.
#[derive(Serialize, JsonSchema)]
struct RoomChanged {
    /// `room_changed`, `room_full`, `queue_full`, `length_unknown` or `in_another_room`.
    code: &'static str,
    /// Only with `room_changed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    room: Option<RoomView>,
}

async fn answer(pool: &PgPool, session: &Session, room: &Room) -> Answer {
    Ok(Json(
        view::room(pool, &session.rights, session.id, room).await?,
    ))
}

/// Answer a change with the room that it made, or with the one that was in its
/// way. The change holds a connection, so the room is read after it ended.
async fn told(
    pool: &PgPool,
    session: &Session,
    id: Uuid,
    change: impl Future<Output = Result<Room, Refusal>>,
) -> Answer {
    match change.await {
        Ok(room) => answer(pool, session, &room).await,
        Err(Refusal::Changed) => {
            let room = change::mine(pool, session.user, id)
                .await?
                .ok_or_else(Refusal::ended)?;
            let Json(room) = answer(pool, session, &room).await?;
            Err(Refusal::Shown(Box::new(room)))
        }
        Err(refused) => Err(refused),
    }
}

async fn entry(
    conn: impl sqlx::PgExecutor<'_>,
    room: Uuid,
    entry: Option<Uuid>,
) -> sqlx::Result<Option<Entry>> {
    sqlx::query_as(
        "SELECT i.id,i.position,i.entity_id,i.edition_label,i.duration_ms,i.added_by,
             e.kind='track' AS music
         FROM room_items i JOIN entities e ON e.id=i.entity_id WHERE i.room_id=$1 AND i.id=$2",
    )
    .bind(room)
    .bind(entry)
    .fetch_optional(conn)
    .await
}

/// What a socket sends about rooms.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Event {
    Room {
        room: Box<RoomView>,
    },
    RoomMember {
        room_id: Uuid,
        member: view::Member,
    },
    RoomItems {
        room_id: Uuid,
        revision: i64,
    },
    RoomMessage {
        room_id: Uuid,
        message: chat::Message,
    },
    RoomMessageRemoved {
        room_id: Uuid,
        id: i64,
    },
    RoomInvitation {
        invitation: members::Invitation,
    },
    RoomInvitationGone {
        room_id: Uuid,
    },
    RoomEnded {
        room_id: Uuid,
        reason: live::Ended,
    },
}

/// The event that a signal is for this account, by the rights it has now.
pub(super) async fn event(
    pool: &PgPool,
    account: Uuid,
    session: Uuid,
    signal: Signal,
) -> Result<Option<Event>, ApiError> {
    let id = match signal {
        Signal::Ended {
            room,
            accounts,
            reason,
        } => {
            return Ok(accounts.contains(&account).then_some(Event::RoomEnded {
                room_id: room,
                reason,
            }));
        }
        Signal::Uninvited { room, accounts } => {
            return Ok(accounts
                .contains(&account)
                .then_some(Event::RoomInvitationGone { room_id: room }));
        }
        Signal::Invited { room, account: to } => {
            if to != account {
                return Ok(None);
            }
            return Ok(members::invitations(pool, account, Some(room))
                .await?
                .pop()
                .map(|invitation| Event::RoomInvitation { invitation }));
        }
        Signal::Room(room)
        | Signal::Member { room, .. }
        | Signal::Items { room, .. }
        | Signal::Message { room, .. }
        | Signal::MessageRemoved { room, .. } => room,
    };
    let Some(room) = change::mine(pool, account, id).await? else {
        return Ok(None);
    };
    let Some(rights) = crate::rights::of(pool, account).await? else {
        return Ok(None);
    };
    Ok(match signal {
        Signal::Room(_) => Some(Event::Room {
            room: Box::new(view::room(pool, &rights, session, &room).await?),
        }),
        Signal::Member { account: who, .. } => {
            view::member(pool, &room, who, account)
                .await?
                .map(|member| Event::RoomMember {
                    room_id: id,
                    member,
                })
        }
        Signal::Items { revision, .. } => Some(Event::RoomItems {
            room_id: id,
            revision,
        }),
        Signal::Message { id: message, .. } => chat::read(pool, &rights, id, 0, Some(message))
            .await?
            .pop()
            .map(|message| Event::RoomMessage {
                room_id: id,
                message,
            }),
        Signal::MessageRemoved { id: message, .. } => Some(Event::RoomMessageRemoved {
            room_id: id,
            id: message,
        }),
        _ => None,
    })
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ServerTime")]
struct Clock {
    /// Milliseconds since the epoch, with a fraction.
    now: f64,
}

/// For apps that measure their clock against the server's.
async fn time() -> Json<Clock> {
    Json(Clock {
        now: chrono::Utc::now().timestamp_micros() as f64 / 1000.0,
    })
}

fn op<'t>(
    op: TransformOperation<'t>,
    id: &'static str,
    summary: &'static str,
) -> TransformOperation<'t> {
    protected(op)
        .id(id)
        .tag("Rooms")
        .summary(summary)
        .response::<429, Json<Problem>>()
}

/// A route that changes a room and answers with it.
fn changing<'t>(
    base: TransformOperation<'t>,
    id: &'static str,
    summary: &'static str,
) -> TransformOperation<'t> {
    op(base, id, summary)
        .response::<200, Json<RoomView>>()
        .response::<400, Json<Problem>>()
        .response::<409, Json<RoomChanged>>()
}

pub(super) fn routes() -> ApiRouter<PgPool> {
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
