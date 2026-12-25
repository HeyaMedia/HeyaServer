//! The queue of a room and what plays from it.

use std::collections::HashMap;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    Answer, QUEUE, REQUEST, Refusal,
    change::{Change, mine},
    state::Entry,
    told,
    view::{self, Cut, Presence, RoomEntry, RoomView},
};
use crate::{
    http::client::{Identity, Session},
    rights::{self, Rights},
};

/// The titles that an account adds, with the cut that it would play itself.
pub(super) async fn chosen(
    pool: &PgPool,
    rights: &Rights,
    titles: &[Uuid],
) -> Result<Vec<(Uuid, Cut)>, Refusal> {
    if titles.len() > REQUEST {
        return Err(Refusal::invalid());
    }
    if titles.is_empty() {
        return Ok(Vec::new());
    }
    let cuts: HashMap<Uuid, Cut> = view::own_cuts(pool, rights, titles).await?;
    titles
        .iter()
        .map(|title| {
            let cut = cuts.get(title).cloned().ok_or_else(Refusal::not_found)?;
            // The server keeps the time, so it has to know when the title ends.
            if cut.duration_ms.is_none_or(|length| length <= 0) {
                return Err(Refusal::code(StatusCode::CONFLICT, "length_unknown"));
            }
            Ok((*title, cut))
        })
        .collect()
}

/// Add titles after an entry, or at the end.
pub(super) async fn append(
    change: &mut Change,
    user: Uuid,
    titles: Vec<(Uuid, Cut)>,
    after: Option<i32>,
) -> Result<(), Refusal> {
    if titles.is_empty() {
        return Ok(());
    }
    let room = change.room.id;
    let (held, last): (i64, i32) = sqlx::query_as(
        "SELECT count(*),coalesce(max(position),-1) FROM room_items WHERE room_id=$1",
    )
    .bind(room)
    .fetch_one(&mut *change.tx)
    .await?;
    if held as usize + titles.len() > QUEUE {
        return Err(Refusal::code(StatusCode::CONFLICT, "queue_full"));
    }
    let after = after.unwrap_or(last);
    make_room(change, after, titles.len() as i32).await?;
    let (mut ids, mut labels, mut lengths) = (Vec::new(), Vec::new(), Vec::new());
    for (title, cut) in titles {
        ids.push(title);
        labels.push(cut.label);
        lengths.push(cut.duration_ms);
    }
    sqlx::query(
        "INSERT INTO room_items(room_id,position,entity_id,edition_label,duration_ms,added_by)
         SELECT $1,$2+n,id,label,length,$3
         FROM unnest($4::uuid[],$5::text[],$6::bigint[]) WITH ORDINALITY t(id,label,length,n)",
    )
    .bind(room)
    .bind(after)
    .bind(user)
    .bind(ids)
    .bind(labels)
    .bind(lengths)
    .execute(&mut *change.tx)
    .await?;
    change.queue_changed();
    Ok(())
}

/// Move what stands after a position back by some places.
async fn make_room(change: &mut Change, after: i32, places: i32) -> sqlx::Result<()> {
    sqlx::query("UPDATE room_items SET position=position+$3 WHERE room_id=$1 AND position>$2")
        .bind(change.room.id)
        .bind(after)
        .bind(places)
        .execute(&mut *change.tx)
        .await?;
    if change.room.entry_position > after {
        change.room.entry_position += places;
    }
    Ok(())
}

async fn position(change: &mut Change, entry: Uuid) -> Result<i32, Refusal> {
    sqlx::query_scalar("SELECT position FROM room_items WHERE room_id=$1 AND id=$2")
        .bind(change.room.id)
        .bind(entry)
        .fetch_optional(&mut *change.tx)
        .await?
        .ok_or(Refusal::Changed)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "RoomPlay")]
pub(super) struct At {
    /// The entry that the request means.
    entry: Uuid,
}

pub(super) async fn play(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<At>,
) -> Answer {
    told(&pool, &session, id, async {
        let mut change = Change::open(&pool, session.user, id).await?;
        change.at(input.entry)?;
        let room = if change.room.playing {
            change.room.clone()
        } else {
            change.begin().await?;
            change.note(session.user, "played").await?;
            change.save().await?
        };
        Ok(room)
    })
    .await
}

pub(super) async fn pause(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<At>,
) -> Answer {
    told(&pool, &session, id, async {
        let mut change = Change::open(&pool, session.user, id).await?;
        change.at(input.entry)?;
        let room = if change.room.playing {
            let now = change.now;
            change.room.hold(now);
            change.note(session.user, "paused").await?;
            change.save().await?
        } else {
            change.room.clone()
        };
        Ok(room)
    })
    .await
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "RoomSeek")]
pub(super) struct Seek {
    revision: i64,
    entry: Uuid,
    place_ms: i64,
}

pub(super) async fn seek(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Seek>,
) -> Answer {
    told(&pool, &session, id, async {
        let mut change = Change::open(&pool, session.user, id).await?;
        let entry = change.at(input.entry)?;
        change.seen(input.revision)?;
        if input.place_ms < 0 {
            return Err(Refusal::invalid());
        }
        let (now, playing) = (change.now, change.room.playing);
        change.room.hold(now);
        // No refusal beyond the end: it would tell the length of a title that the
        // member may not open.
        change.room.place_ms = input.place_ms.min(entry.duration_ms);
        if playing {
            // The apps have the film open: they are given the start ahead, and one
            // that has to load says that it stalled.
            change.room.begin(&entry, true, now);
        }
        change.note(session.user, "sought").await?;
        Ok(change.save().await?)
    })
    .await
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "RoomSelect")]
pub(super) struct Select {
    revision: i64,
    entry: Uuid,
}

pub(super) async fn select(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Select>,
) -> Answer {
    told(&pool, &session, id, async {
        let mut change = Change::open(&pool, session.user, id).await?;
        change.seen(input.revision)?;
        let entry = super::entry(&mut *change.tx, id, Some(input.entry))
            .await?
            .ok_or(Refusal::Changed)?;
        change.room.go_to(&entry);
        change.entry = Some(entry);
        change.begin().await?;
        change.note(session.user, "skipped").await?;
        Ok(change.save().await?)
    })
    .await
}

/// End the wait for those who are not ready.
pub(super) async fn go_on(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<At>,
) -> Answer {
    told(&pool, &session, id, async {
        let mut change = Change::open(&pool, session.user, id).await?;
        let entry = change.at(input.entry)?;
        let room = if change.room.waits_until.is_some() {
            let now = change.now;
            change.room.begin(&entry, true, now);
            change.note(session.user, "went_on").await?;
            change.save().await?
        } else {
            change.room.clone()
        };
        Ok(room)
    })
    .await
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "RoomEntriesPage")]
pub(super) struct Part {
    #[serde(default)]
    offset: u32,
    /// At most 100, which is also the default.
    limit: Option<u32>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "RoomEntries")]
pub(super) struct Entries {
    revision: i64,
    total: i64,
    items: Vec<RoomEntry>,
}

pub(super) async fn list(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(part): Query<Part>,
) -> Result<Json<Entries>, Refusal> {
    let room = mine(&pool, session.user, id)
        .await?
        .ok_or_else(Refusal::ended)?;
    let rows: Vec<Entry> = sqlx::query_as(
        "SELECT i.id,i.position,i.entity_id,i.edition_label,i.duration_ms,i.added_by,
             e.kind='track' AS music
         FROM room_items i JOIN entities e ON e.id=i.entity_id
         WHERE i.room_id=$1 ORDER BY i.position LIMIT $2 OFFSET $3",
    )
    .bind(id)
    .bind(i64::from(
        part.limit
            .unwrap_or(REQUEST as u32)
            .clamp(1, REQUEST as u32),
    ))
    .bind(i64::from(part.offset))
    .fetch_all(&pool)
    .await?;
    let total = sqlx::query_scalar("SELECT count(*) FROM room_items WHERE room_id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    Ok(Json(Entries {
        revision: room.revision,
        total,
        items: view::entries(&pool, &session.rights, &rows).await?,
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "AddToRoom")]
pub(super) struct Add {
    /// Films, episodes and songs. At most 100.
    item_ids: Vec<Uuid>,
    /// The entry that they follow. Without it they go to the end.
    after: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "AddedToRoom")]
pub(super) struct Added {
    room: RoomView,
    /// How many members cannot play some of it.
    closed_for: usize,
}

pub(super) async fn add(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Add>,
) -> Result<Json<Added>, Refusal> {
    let titles = chosen(&pool, &session.rights, &input.item_ids).await?;
    if titles.is_empty() {
        return Err(Refusal::invalid());
    }
    let added: Vec<Entry> = titles
        .iter()
        .map(|(title, cut)| Entry {
            id: Uuid::nil(),
            position: 0,
            entity_id: *title,
            edition_label: cut.label.clone(),
            duration_ms: cut.duration_ms.unwrap_or_default(),
            added_by: None,
            music: false,
        })
        .collect();
    let Json(room) = told(&pool, &session, id, async {
        let mut change = Change::open(&pool, session.user, id).await?;
        let after = match input.after {
            Some(entry) => Some(position(&mut change, entry).await?),
            None => None,
        };
        append(&mut change, session.user, titles, after).await?;
        // The first titles of a room that had none stand ready.
        if change.entry.is_none()
            && let Some(first) = {
                change.room.entry_position = -1;
                view::entry_after(&mut *change.tx, &change.room).await?
            }
        {
            change.room.go_to(&first);
            change.entry = Some(first);
        }
        change.note(session.user, "added").await?;
        Ok(change.save().await?)
    })
    .await?;
    let mut closed_for = 0;
    for member in view::members(&pool, id).await? {
        if member.state == Presence::Invited || member.account == session.user {
            continue;
        }
        let Some(rights) = rights::of(&pool, member.account).await? else {
            continue;
        };
        let access = view::access(&pool, &rights, &added).await?;
        closed_for += usize::from(!access.iter().all(view::Access::open));
    }
    Ok(Json(Added { room, closed_for }))
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct EntryPath {
    id: Uuid,
    entry: Uuid,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "MoveInRoom")]
pub(super) struct Move {
    revision: i64,
    /// The entry that it follows. Null is the start.
    after: Option<Uuid>,
}

pub(super) async fn reorder(
    session: Session,
    State(pool): State<PgPool>,
    Path(EntryPath { id, entry }): Path<EntryPath>,
    Json(input): Json<Move>,
) -> Answer {
    told(&pool, &session, id, async {
        let mut change = Change::open(&pool, session.user, id).await?;
        change.seen(input.revision)?;
        if input.after == Some(entry) {
            return Err(Refusal::invalid());
        }
        position(&mut change, entry).await?;
        let after = match input.after {
            Some(after) => position(&mut change, after).await?,
            None => -1,
        };
        make_room(&mut change, after, 1).await?;
        sqlx::query("UPDATE room_items SET position=$3 WHERE room_id=$1 AND id=$2")
            .bind(id)
            .bind(entry)
            .bind(after + 1)
            .execute(&mut *change.tx)
            .await?;
        if change.room.entry_id == Some(entry) {
            change.room.entry_position = after + 1;
        }
        change.queue_changed();
        Ok(change.save().await?)
    })
    .await
}

pub(super) async fn remove(
    session: Session,
    State(pool): State<PgPool>,
    Path(EntryPath { id, entry }): Path<EntryPath>,
) -> Answer {
    told(&pool, &session, id, async {
        let mut change = Change::open(&pool, session.user, id).await?;
        let current = change.room.entry_id == Some(entry);
        let gone = sqlx::query("DELETE FROM room_items WHERE room_id=$1 AND id=$2")
            .bind(id)
            .bind(entry)
            .execute(&mut *change.tx)
            .await?;
        if gone.rows_affected() == 0 {
            return Err(Refusal::not_found());
        }
        change.queue_changed();
        if current {
            // What follows takes its place, playing or not as before.
            let (playing, now) = (change.room.playing, change.now);
            change.room.hold(now);
            (change.room.entry_id, change.entry) = (None, None);
            change.room.place_ms = 0;
            if let Some(next) = view::entry_after(&mut *change.tx, &change.room).await? {
                change.room.go_to(&next);
                change.entry = Some(next);
                if playing {
                    change.begin().await?;
                }
            }
        }
        change.note(session.user, "took_out").await?;
        Ok(change.save().await?)
    })
    .await
}
