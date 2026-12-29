//! Rooms: people of this server play the same titles at the same time. The
//! server holds the queue, the place and the clock, and each member plays with
//! their own account and rights. The app calls a room a party.

pub mod change;
pub mod chat;
pub mod clock;
pub mod entries;
mod live;
pub mod members;
mod state;
mod view;

use aide::transform::TransformOperation;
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
pub use clock::Arrival;
pub(crate) use clock::keep_rooms;
pub use live::{Signal, subscribe};
use state::{Entry, Room};
use view::RoomView;

const MEMBERS: usize = 16;
const QUEUE: usize = 500;
/// Entries in one request.
const REQUEST: usize = 100;

type Answer = Result<Json<RoomView>, Refusal>;

/// Why a request changed nothing.
pub enum Refusal {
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

pub async fn entry(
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
pub enum Event {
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
pub async fn event(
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
pub struct Clock {
    /// Milliseconds since the epoch, with a fraction.
    now: f64,
}

/// For apps that measure their clock against the server's.
pub async fn time() -> Json<Clock> {
    Json(Clock {
        now: chrono::Utc::now().timestamp_micros() as f64 / 1000.0,
    })
}

pub fn op<'t>(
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
pub fn changing<'t>(
    base: TransformOperation<'t>,
    id: &'static str,
    summary: &'static str,
) -> TransformOperation<'t> {
    op(base, id, summary)
        .response::<200, Json<RoomView>>()
        .response::<400, Json<Problem>>()
        .response::<409, Json<RoomChanged>>()
}
