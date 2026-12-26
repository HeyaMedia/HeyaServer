//! Who is in a room: starting one, joining, inviting, leaving.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{
    Answer, MEMBERS, Refusal, answer,
    change::{Change, mine},
    entries,
    live::{self, Ended, Pace, Signal},
    view::{self, RoomView},
};
use crate::{
    account,
    http::client::{Identity, Session, SignedIn},
    http::say::Say,
};

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "RoomPerson")]
pub(super) struct Person {
    id: Uuid,
    name: String,
    image_url: Option<String>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "RoomInvitation")]
pub(in crate::http) struct Invitation {
    room_id: Uuid,
    name: String,
    /// The name for other languages.
    name_say: Option<Say>,
    by: Option<Person>,
    /// Who is in the room.
    people: Vec<Person>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "CurrentRoom")]
pub(super) struct Current {
    room: Option<RoomView>,
    invitations: Vec<Invitation>,
}

fn person((id, name): (Uuid, String)) -> Person {
    Person {
        id,
        name,
        image_url: None,
    }
}

/// The open invitations of an account, or the one to this room.
pub(super) async fn invitations(
    pool: &PgPool,
    account: Uuid,
    room: Option<Uuid>,
) -> sqlx::Result<Vec<Invitation>> {
    let rows: Vec<(Uuid, String, Option<Uuid>, Option<String>)> = sqlx::query_as(
        "SELECT r.id,r.name,a.id,a.username FROM room_members m JOIN rooms r ON r.id=m.room_id
         LEFT JOIN accounts a ON a.id=m.invited_by
         WHERE m.account_id=$1 AND m.state='invited' AND ($2::uuid IS NULL OR r.id=$2)
         ORDER BY r.created_at DESC",
    )
    .bind(account)
    .bind(room)
    .fetch_all(pool)
    .await?;
    let mut found = Vec::with_capacity(rows.len());
    for (room_id, name, by, by_name) in rows {
        let people: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT a.id,a.username FROM room_members m JOIN accounts a ON a.id=m.account_id
             WHERE m.room_id=$1 AND m.state IN ('here','away','apart') ORDER BY m.joined_at",
        )
        .bind(room_id)
        .fetch_all(pool)
        .await?;
        found.push(Invitation {
            room_id,
            name_say: view::party(&name),
            name,
            by: by.zip(by_name).map(person),
            people: people.into_iter().map(person).collect(),
        });
    }
    Ok(found)
}

pub(super) async fn current(
    session: Session,
    State(pool): State<PgPool>,
) -> Result<Json<Current>, Refusal> {
    let room: Option<Uuid> = sqlx::query_scalar(
        "SELECT room_id FROM room_members WHERE account_id=$1 AND state IN ('here','away','apart')",
    )
    .bind(session.user)
    .fetch_optional(&pool)
    .await?;
    let room = match room {
        Some(id) => match mine(&pool, session.user, id).await? {
            Some(room) => Some(view::room(&pool, &session.rights, session.id, &room).await?),
            None => None,
        },
        None => None,
    };
    Ok(Json(Current {
        room,
        invitations: invitations(&pool, session.user, None).await?,
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "StartRoom")]
pub(super) struct Start {
    /// What plays now, and what follows.
    #[serde(default)]
    item_ids: Vec<Uuid>,
    #[serde(default)]
    place_ms: i64,
    #[serde(default)]
    playing: bool,
}

pub(super) async fn start(
    session: Session,
    State(pool): State<PgPool>,
    Json(input): Json<Start>,
) -> Answer {
    if input.place_ms < 0 {
        return Err(Refusal::invalid());
    }
    if !live::allowed(session.user, Pace::Change) {
        return Err(Refusal::too_fast());
    }
    let items = entries::chosen(&pool, &session.rights, &input.item_ids).await?;
    leave_all(&pool, session.user).await?;
    let mut tx = pool.begin().await?;
    let room: Uuid = sqlx::query_scalar(
        "INSERT INTO rooms(host_id,name) VALUES($1,left($2,95)||'''s party') RETURNING id",
    )
    .bind(session.user)
    .bind(&session.username)
    .fetch_one(&mut *tx)
    .await?;
    enter(&mut tx, room, session.user).await?;
    tx.commit().await?;
    let mut change = Change::lock(&pool, room)
        .await?
        .ok_or_else(Refusal::ended)?;
    entries::append(&mut change, session.user, items, None).await?;
    let before = before_all(&change);
    if let Some(first) = view::entry_after(&mut *change.tx, &before).await? {
        change.room.go_to(&first);
        change.room.place_ms = input.place_ms.min(first.duration_ms);
        change.entry = Some(first);
        if input.playing {
            change.begin().await?;
        }
    }
    change.settle().await?;
    let room = change.save().await?;
    answer(&pool, &session, &room).await
}

/// The room as it stands before its first entry.
fn before_all(change: &Change) -> super::state::Room {
    super::state::Room {
        entry_position: -1,
        ..change.room.clone()
    }
}

async fn enter(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    room: Uuid,
    account: Uuid,
) -> sqlx::Result<()> {
    let state = if live::present(account) {
        "here"
    } else {
        "away"
    };
    sqlx::query(
        "INSERT INTO room_members(room_id,account_id,state,joined_at,last_seen_at)
         VALUES($1,$2,$3,clock_timestamp(),now())
         ON CONFLICT(room_id,account_id) DO UPDATE SET state=excluded.state,
             joined_at=excluded.joined_at,last_seen_at=excluded.last_seen_at",
    )
    .bind(room)
    .bind(account)
    .bind(state)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Refuse who was removed, and more than fit.
async fn admits(conn: &mut PgConnection, room: Uuid, account: Uuid) -> Result<(), Refusal> {
    let removed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM room_members WHERE room_id=$1 AND account_id=$2
             AND state='removed')",
    )
    .bind(room)
    .bind(account)
    .fetch_one(&mut *conn)
    .await?;
    if removed {
        return Err(Refusal::ended());
    }
    let inside = view::members(conn, room)
        .await?
        .iter()
        .filter(|member| member.state != view::Presence::Invited)
        .count();
    if inside >= MEMBERS {
        return Err(Refusal::code(StatusCode::CONFLICT, "room_full"));
    }
    Ok(())
}

/// Join a room that lets the account in. It leaves the room it is in.
async fn join_room(pool: &PgPool, session: &Session, room: Uuid) -> Answer {
    let already = mine(pool, session.user, room).await?;
    if let Some(room) = already {
        return answer(pool, session, &room).await;
    }
    // Asked before they leave the other room, and again under the lock.
    admits(&mut *pool.acquire().await?, room, session.user).await?;
    leave_all(pool, session.user).await?;
    let mut change = Change::lock(pool, room).await?.ok_or_else(Refusal::ended)?;
    admits(&mut change.tx, room, session.user).await?;
    enter(&mut change.tx, room, session.user).await?;
    change.note(session.user, "joined").await?;
    change.settle().await?;
    let room = change.finish().await?;
    answer(pool, session, &room).await
}

pub(super) async fn join(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Answer {
    if !live::allowed(session.user, Pace::Change) {
        return Err(Refusal::too_fast());
    }
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM room_members WHERE room_id=$1 AND account_id=$2
             AND state IN ('invited','here','away','apart','left'))",
    )
    .bind(id)
    .bind(session.user)
    .fetch_one(&pool)
    .await?;
    if !known {
        return Err(Refusal::ended());
    }
    join_room(&pool, &session, id).await
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "RoomLink")]
pub(super) struct Link {
    /// The secret of the link.
    link: String,
}

/// What is stored of a link. The prefix makes it differ from every other hash.
fn link_hash(link: &str) -> Vec<u8> {
    account::digest(&format!("heya.room:{link}"))
}

pub(super) async fn join_by_link(
    session: Session,
    State(pool): State<PgPool>,
    Json(input): Json<Link>,
) -> Answer {
    // Only wrong links count.
    if !live::allowed(session.user, Pace::Link) {
        return Err(Refusal::too_fast());
    }
    let room: Option<Uuid> = sqlx::query_scalar("SELECT id FROM rooms WHERE link_hash=$1")
        .bind(link_hash(&input.link))
        .fetch_optional(&pool)
        .await?;
    let room = room.ok_or_else(Refusal::ended)?;
    live::pardon(session.user, Pace::Link);
    join_room(&pool, &session, room).await
}

pub(super) async fn decline(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode, Refusal> {
    let gone = sqlx::query(
        "DELETE FROM room_members WHERE room_id=$1 AND account_id=$2 AND state='invited'",
    )
    .bind(id)
    .bind(session.user)
    .execute(&pool)
    .await?;
    if gone.rows_affected() == 0 {
        return Err(Refusal::ended());
    }
    live::tell(Signal::Uninvited {
        room: id,
        accounts: [session.user].into(),
    });
    live::tell(Signal::Room(id));
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn leave(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode, Refusal> {
    mine(&pool, session.user, id)
        .await?
        .ok_or_else(Refusal::ended)?;
    leave_all(&pool, session.user).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Take the account out of the room it is in, if any.
pub(super) async fn leave_all(pool: &PgPool, account: Uuid) -> sqlx::Result<()> {
    let room: Option<Uuid> = sqlx::query_scalar(
        "SELECT room_id FROM room_members WHERE account_id=$1 AND state IN ('here','away','apart')",
    )
    .bind(account)
    .fetch_optional(pool)
    .await?;
    let Some(room) = room else { return Ok(()) };
    out(pool, room, account, "left", None).await?;
    Ok(())
}

/// Take a member out. `by` removed them.
async fn out(
    pool: &PgPool,
    room: Uuid,
    account: Uuid,
    state: &str,
    by: Option<Uuid>,
) -> sqlx::Result<Option<super::state::Room>> {
    let Some(mut change) = Change::lock(pool, room).await? else {
        return Ok(None);
    };
    sqlx::query(
        "UPDATE room_members SET state=$3,last_seen_at=now() WHERE room_id=$1 AND account_id=$2",
    )
    .bind(room)
    .bind(account)
    .bind(state)
    .execute(&mut *change.tx)
    .await?;
    live::forget(room, Some(account));
    change.note(account, state).await?;
    change.settle().await?;
    let room = change.finish().await?;
    live::tell(Signal::Ended {
        room: room.id,
        accounts: [account].into(),
        reason: if by.is_some() {
            Ended::Removed
        } else {
            Ended::Ended
        },
    });
    Ok(Some(room))
}

/// Whether the member may manage the room.
async fn managed(pool: &PgPool, session: &Session, id: Uuid) -> Result<bool, Refusal> {
    let room = mine(pool, session.user, id)
        .await?
        .ok_or_else(Refusal::ended)?;
    let members = view::members(pool, id).await?;
    Ok(view::manager(&room, &members, chrono::Utc::now()) == Some(session.user))
}

/// Refuse who may not manage the room.
async fn only_managed(pool: &PgPool, session: &Session, id: Uuid) -> Result<(), Refusal> {
    if managed(pool, session, id).await? {
        Ok(())
    } else {
        Err(Refusal::code(StatusCode::FORBIDDEN, "not_the_host"))
    }
}

pub(super) async fn end(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode, Refusal> {
    only_managed(&pool, &session, id).await?;
    Change::open(&pool, session.user, id)
        .await?
        .end(Ended::Ended)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct MemberPath {
    id: Uuid,
    account: Uuid,
}

pub(super) async fn remove(
    session: Session,
    State(pool): State<PgPool>,
    Path(MemberPath { id, account }): Path<MemberPath>,
) -> Answer {
    only_managed(&pool, &session, id).await?;
    if account == session.user {
        return Err(Refusal::invalid());
    }
    let state: Option<String> =
        sqlx::query_scalar("SELECT state FROM room_members WHERE room_id=$1 AND account_id=$2")
            .bind(id)
            .bind(account)
            .fetch_optional(&pool)
            .await?;
    match state.as_deref() {
        Some("here" | "away" | "apart") => {
            out(&pool, id, account, "removed", Some(session.user)).await?;
        }
        Some("invited") => {
            sqlx::query("DELETE FROM room_members WHERE room_id=$1 AND account_id=$2")
                .bind(id)
                .bind(account)
                .execute(&pool)
                .await?;
            live::tell(Signal::Uninvited {
                room: id,
                accounts: [account].into(),
            });
            live::tell(Signal::Room(id));
        }
        _ => return Err(Refusal::not_found()),
    }
    let room = mine(&pool, session.user, id)
        .await?
        .ok_or_else(Refusal::ended)?;
    answer(&pool, &session, &room).await
}

pub(super) async fn new_link(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Link>, Refusal> {
    only_managed(&pool, &session, id).await?;
    if !live::allowed(session.user, Pace::Change) {
        return Err(Refusal::too_fast());
    }
    let link = account::token();
    sqlx::query("UPDATE rooms SET link_hash=$2 WHERE id=$1")
        .bind(id)
        .bind(link_hash(&link))
        .execute(&pool)
        .await?;
    Ok(Json(Link { link }))
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "RoomPeopleSearch")]
pub(super) struct Search {
    /// Part of a name.
    #[serde(default)]
    q: String,
    #[serde(default)]
    offset: u32,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "RoomPeople")]
pub(super) struct People {
    /// At most 50.
    people: Vec<Person>,
    next_offset: Option<u32>,
}

/// The accounts that `$2` can invite: neither in the room nor invited yet, and
/// open to invitations. Whom the manager removed, only the manager (`$3`)
/// invites again.
macro_rules! invitable {
    () => {
        " FROM accounts a WHERE NOT a.disabled AND a.room_invitations AND a.id<>$2
          AND NOT EXISTS (SELECT FROM room_members m WHERE m.room_id=$1 AND m.account_id=a.id
              AND (m.state IN ('invited','here','away','apart')
                   OR m.state='removed' AND NOT $3)) "
    };
}

pub(super) async fn people(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(search): Query<Search>,
) -> Result<Json<People>, Refusal> {
    const PAGE: usize = 50;
    let manages = managed(&pool, &session, id).await?;
    let mut rows: Vec<(Uuid, String)> = sqlx::query_as(concat!(
        "SELECT a.id,a.username",
        invitable!(),
        "AND position(lower($4) IN lower(a.username))>0
         ORDER BY lower(a.username),a.id LIMIT 51 OFFSET $5"
    ))
    .bind(id)
    .bind(session.user)
    .bind(manages)
    .bind(search.q.trim())
    .bind(i64::from(search.offset))
    .fetch_all(&pool)
    .await?;
    let more = rows.len() > PAGE;
    rows.truncate(PAGE);
    Ok(Json(People {
        people: rows.into_iter().map(person).collect(),
        next_offset: more.then_some(search.offset + PAGE as u32),
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "InviteToRoom")]
pub(super) struct Invite {
    account_ids: Vec<Uuid>,
}

pub(super) async fn invite(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Invite>,
) -> Answer {
    if input.account_ids.is_empty() || input.account_ids.len() > MEMBERS {
        return Err(Refusal::invalid());
    }
    let mut change = Change::open(&pool, session.user, id).await?;
    let members = view::members(&mut *change.tx, id).await?;
    let manages = view::manager(&change.room, &members, change.now) == Some(session.user);
    let invited: Vec<Uuid> = sqlx::query_scalar(concat!(
        "INSERT INTO room_members(room_id,account_id,state,invited_by)
         SELECT $1,a.id,'invited',$2",
        invitable!(),
        "AND a.id=ANY($4)
         ON CONFLICT(room_id,account_id) DO UPDATE SET state='invited',invited_by=excluded.invited_by
         RETURNING account_id"
    ))
    .bind(id)
    .bind(session.user)
    .bind(manages)
    .bind(&input.account_ids)
    .fetch_all(&mut *change.tx)
    .await?;
    if members.len() + invited.len() > MEMBERS {
        return Err(Refusal::code(StatusCode::CONFLICT, "room_full"));
    }
    let room = change.finish().await?;
    for account in invited {
        live::tell(Signal::Invited { room: id, account });
    }
    answer(&pool, &session, &room).await
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "RoomSettings")]
pub(super) struct Settings {
    /// Whether others may invite the account. A link works either way.
    invitations: bool,
}

pub(super) async fn settings(
    session: Session,
    State(pool): State<PgPool>,
) -> Result<Json<Settings>, Refusal> {
    let invitations = sqlx::query_scalar("SELECT room_invitations FROM accounts WHERE id=$1")
        .bind(session.user)
        .fetch_one(&pool)
        .await?;
    Ok(Json(Settings { invitations }))
}

pub(super) async fn change_settings(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Json(input): Json<Settings>,
) -> Result<Json<Settings>, Refusal> {
    sqlx::query("UPDATE accounts SET room_invitations=$2 WHERE id=$1")
        .bind(session.user)
        .bind(input.invitations)
        .execute(&pool)
        .await?;
    Ok(Json(input))
}
