//! Messages in a room, and what an app says of itself.

use std::time::Instant;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, TimeDelta, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    Refusal,
    change::{Change, hold, mine, say},
    live::{self, Output, Pace, Signal},
    view,
};
use crate::{
    http::client::{Identity, Session},
    rights::Rights,
};

const LONGEST: usize = 500;
const REACTIONS: [&str; 6] = ["heart", "laugh", "wow", "sad", "clap", "fire"];

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "RoomMessage")]
pub(in crate::http) struct Message {
    /// Rises with each message.
    id: i64,
    account_id: Uuid,
    /// `text`, `reaction` or `action`.
    kind: String,
    /// Text, the name of the reaction, or the code of what somebody did.
    text: String,
    /// The queue entry that played. Null with a title that the account may not open.
    entry: Option<Uuid>,
    place_ms: Option<i64>,
    /// Milliseconds since the epoch.
    sent_at: i64,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "RoomMessages")]
pub(super) struct Messages {
    messages: Vec<Message>,
}

/// The messages since this one that the member may read: those since they
/// joined.
pub(super) async fn read(
    pool: &PgPool,
    rights: &Rights,
    room: Uuid,
    after: i64,
    only: Option<i64>,
) -> sqlx::Result<Vec<Message>> {
    let mut messages: Vec<Message> = sqlx::query_as(
        "SELECT g.id,g.account_id,g.kind,g.text,g.entry_id AS entry,g.place_ms,
             (extract(epoch FROM g.sent_at)*1000)::bigint AS sent_at
         FROM room_messages g JOIN room_members m ON m.room_id=g.room_id AND m.account_id=$2
             AND m.state IN ('here','away','apart')
         WHERE g.room_id=$1 AND g.id>$3 AND ($4::bigint IS NULL OR g.id=$4)
           AND g.sent_at>=m.joined_at
         ORDER BY g.id",
    )
    .bind(room)
    .bind(rights.account)
    .bind(after)
    .bind(only)
    .fetch_all(pool)
    .await?;
    let mut named: Vec<Uuid> = messages.iter().filter_map(|m| m.entry).collect();
    named.sort_unstable();
    named.dedup();
    if named.is_empty() {
        return Ok(messages);
    }
    let entries: Vec<super::state::Entry> = sqlx::query_as(
        "SELECT i.id,i.position,i.entity_id,i.edition_label,i.duration_ms,i.added_by,
             e.kind='track' AS music
         FROM room_items i JOIN entities e ON e.id=i.entity_id WHERE i.room_id=$1 AND i.id=ANY($2)",
    )
    .bind(room)
    .bind(&named)
    .fetch_all(pool)
    .await?;
    let access = view::access(pool, rights, &entries).await?;
    let told: Vec<Uuid> = entries
        .iter()
        .zip(&access)
        .filter(|(_, access)| **access != view::Access::Rights)
        .map(|(entry, _)| entry.id)
        .collect();
    for message in &mut messages {
        if message.entry.is_none_or(|entry| !told.contains(&entry)) {
            (message.entry, message.place_ms) = (None, None);
        }
    }
    Ok(messages)
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "RoomMessagesAfter")]
pub(super) struct Since {
    /// The last message that the app has.
    #[serde(default)]
    after: i64,
}

pub(super) async fn list(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(since): Query<Since>,
) -> Result<Json<Messages>, Refusal> {
    mine(&pool, session.user, id)
        .await?
        .ok_or_else(Refusal::ended)?;
    let messages = read(&pool, &session.rights, id, since.after, None).await?;
    Ok(Json(Messages { messages }))
}

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[schemars(rename = "RoomMessageKind")]
#[serde(rename_all = "snake_case")]
enum Kind {
    Text,
    Reaction,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "SendToRoom")]
pub(super) struct Send {
    kind: Kind,
    /// Up to 500 characters, or one of `heart`, `laugh`, `wow`, `sad`, `clap` and `fire`.
    text: String,
    entry: Option<Uuid>,
    place_ms: Option<i64>,
}

/// Text without control characters and marks that turn the writing direction.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c == '\n' || c == '\t' { ' ' } else { c })
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{200e}' | '\u{200f}' | '\u{61c}' | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}' | '\u{2028}' | '\u{2029}')
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

pub(super) async fn send(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Send>,
) -> Result<Json<Message>, Refusal> {
    mine(&pool, session.user, id)
        .await?
        .ok_or_else(Refusal::ended)?;
    let text = clean(&input.text);
    let (kind, pace) = match input.kind {
        Kind::Text => ("text", Pace::Text),
        Kind::Reaction => ("reaction", Pace::Reaction),
    };
    let known = match input.kind {
        Kind::Text => !text.is_empty() && text.chars().count() <= LONGEST,
        Kind::Reaction => REACTIONS.contains(&text.as_str()),
    };
    if !known || input.place_ms.is_some_and(|place| place < 0) {
        return Err(Refusal::invalid());
    }
    if !live::allowed(session.user, pace) {
        return Err(Refusal::too_fast());
    }
    let mut tx = pool.begin().await?;
    hold(&mut tx, session.user, id).await?;
    // Only an entry of this room, so that nothing else can be asked about.
    let entry: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM room_items WHERE room_id=$1 AND id=$2")
            .bind(id)
            .bind(input.entry)
            .fetch_optional(&mut *tx)
            .await?;
    let place = input.place_ms.filter(|_| entry.is_some());
    let message = say(&mut tx, id, session.user, kind, &text, entry, place).await?;
    tx.commit().await?;
    live::tell(Signal::Message {
        room: id,
        id: message,
    });
    read(&pool, &session.rights, id, 0, Some(message))
        .await?
        .pop()
        .map(Json)
        .ok_or_else(Refusal::ended)
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct MessagePath {
    id: Uuid,
    message: i64,
}

/// Delete a message: one's own, or any for who started the room.
pub(super) async fn delete(
    session: Session,
    State(pool): State<PgPool>,
    Path(MessagePath { id, message }): Path<MessagePath>,
) -> Result<StatusCode, Refusal> {
    let room = mine(&pool, session.user, id)
        .await?
        .ok_or_else(Refusal::ended)?;
    let members = view::members(&pool, id).await?;
    let manages = view::manager(&room, &members, Utc::now()) == Some(session.user);
    let gone = sqlx::query(
        "DELETE FROM room_messages WHERE room_id=$1 AND id=$2 AND kind<>'action'
             AND ($3 OR account_id=$4)",
    )
    .bind(id)
    .bind(message)
    .bind(manages)
    .bind(session.user)
    .execute(&pool)
    .await?;
    if gone.rows_affected() == 0 {
        return Err(Refusal::not_found());
    }
    live::tell(Signal::MessageRemoved {
        room: id,
        id: message,
    });
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "RoomOutput")]
pub(super) struct Report {
    /// Names the app or the device it plays on. The same each time.
    device_id: String,
    entry: Uuid,
    /// Has the entry loaded and can start at once.
    ready: bool,
    /// Had to stop, as it waits for data.
    #[serde(default)]
    stalled: bool,
    /// The place that is heard or seen at `at`.
    place_ms: i64,
    /// Milliseconds since the epoch, by the server's clock.
    at: i64,
    /// The delay of the output, which the person can set.
    #[serde(default)]
    delay_ms: i32,
    /// The member paused for themselves. False comes back to the common time.
    apart: Option<bool>,
}

pub(super) async fn output(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Report>,
) -> Result<StatusCode, Refusal> {
    let room = mine(&pool, session.user, id)
        .await?
        .ok_or_else(Refusal::ended)?;
    let at = DateTime::from_timestamp_millis(input.at).ok_or_else(Refusal::invalid)?;
    if input.device_id.is_empty()
        || input.device_id.len() > 200
        || !(0..=5000).contains(&input.delay_ms)
        || input.place_ms < 0
        || (Utc::now() - at).abs() > TimeDelta::minutes(5)
    {
        return Err(Refusal::invalid());
    }
    let mut moved = false;
    if let Some(apart) = input.apart {
        moved = sqlx::query(
            "UPDATE room_members SET state=CASE WHEN $3 THEN 'apart' ELSE 'here' END
             WHERE room_id=$1 AND account_id=$2 AND state=CASE WHEN $3 THEN 'here' ELSE 'apart' END",
        )
        .bind(id)
        .bind(session.user)
        .bind(apart)
        .execute(&pool)
        .await?
        .rows_affected()
            > 0;
    }
    // Only of an entry that the member may play: the place of any other is not
    // theirs to know, and nobody waits for them there.
    let mut news = false;
    if playable(&pool, &session.rights, id, input.entry).await? {
        let behind_ms = if room.entry_id == Some(input.entry) && room.playing {
            room.place(at) - input.place_ms
        } else {
            0
        };
        let said = Output {
            entry: input.entry,
            ready: input.ready,
            stalled: input.stalled,
            behind_ms,
            at: Instant::now(),
        };
        let device = input.device_id.clone();
        let mut tx = pool.begin().await?;
        hold(&mut tx, session.user, id).await?;
        sqlx::query(
            "INSERT INTO room_outputs(room_id,account_id,device_id,delay_ms) VALUES($1,$2,$3,$4)
             ON CONFLICT(room_id,account_id,device_id) DO UPDATE SET delay_ms=excluded.delay_ms
             WHERE room_outputs.delay_ms<>excluded.delay_ms",
        )
        .bind(id)
        .bind(session.user)
        .bind(device)
        .bind(input.delay_ms)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let before = live::report(id, session.user, input.device_id, said.clone());
        news = before.is_none_or(|before| {
            (before.entry, before.ready, before.stalled) != (said.entry, said.ready, said.stalled)
                || before.behind_ms.abs_diff(said.behind_ms) > 250
        });
    }
    if room.entry_id == Some(input.entry) && room.playing && (news || moved) {
        follow(&pool, id, session.user, input.entry, input.stalled && news).await?;
    }
    if news || moved {
        live::tell(Signal::Member {
            room: id,
            account: session.user,
        });
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn playable(pool: &PgPool, rights: &Rights, room: Uuid, entry: Uuid) -> sqlx::Result<bool> {
    let Some(entry) = super::entry(pool, room, Some(entry)).await? else {
        return Ok(false);
    };
    let access = view::access(pool, rights, std::slice::from_ref(&entry)).await?;
    Ok(access.iter().all(view::Access::open))
}

/// Start a room that waited for this app, or let it wait for one that stalled.
async fn follow(
    pool: &PgPool,
    room: Uuid,
    user: Uuid,
    entry: Uuid,
    stalled: bool,
) -> Result<(), Refusal> {
    let Some(mut change) = Change::lock(pool, room).await? else {
        return Ok(());
    };
    let Some(entry) = change
        .entry
        .clone()
        .filter(|now| now.id == entry && !now.music && change.room.playing)
    else {
        return Ok(());
    };
    let now = change.now;
    if change.room.waits_until.is_some() {
        if !change.all_ready(&entry).await? {
            return Ok(());
        }
        change.room.begin(&entry, true, now);
    } else if stalled && here(&mut change, user).await? && live::wait_again(room, user) {
        change.room.stall(now);
        change.note(user, "waiting").await?;
    } else {
        return Ok(());
    }
    change.save().await?;
    Ok(())
}

/// Who paused for themselves holds nobody up.
async fn here(change: &mut Change, user: Uuid) -> sqlx::Result<bool> {
    let members = view::members(&mut *change.tx, change.room.id).await?;
    Ok(members
        .iter()
        .any(|m| m.account == user && m.state == view::Presence::Here))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_plain() {
        assert_eq!(clean("  a\u{202e}b\u{7}\nc \u{2066}d "), "ab c d");
        assert_eq!(clean("\u{200f}\r\n"), "");
        assert_eq!(clean("<b>hej</b> 👩‍👩‍👧"), "<b>hej</b> 👩‍👩‍👧");
    }
}
