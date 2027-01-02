//! What one member sees of a room. Rights are asked for each member and each
//! time: a title that the account may not open leaves no trace but its place in
//! the queue.

use std::{borrow::Cow, collections::HashMap, sync::Arc};

use chrono::{DateTime, Utc};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Serialize, Serializer};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    live,
    state::{Entry, Room},
};
use crate::{
    http::{
        ApiError,
        client::{Item, listed_songs},
        say::Say,
    },
    rights::Rights,
};

/// Files whose lengths differ by more are not the same cut.
const SAME_CUT_MS: u64 = 3_000;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Locked {
    /// The account may not open the title. Nothing else is told of it.
    Rights,
    /// The account's libraries have another edition than the room plays.
    Edition,
    /// The account's own limit of streams is reached.
    Streams,
    /// The file cannot be read now.
    Unavailable,
}

/// One title that can stand in a queue more than once.
#[derive(Clone)]
pub(super) struct Shared(Arc<Item>);

impl Serialize for Shared {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl JsonSchema for Shared {
    fn schema_name() -> Cow<'static, str> {
        Item::schema_name()
    }
    fn schema_id() -> Cow<'static, str> {
        Item::schema_id()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        Item::json_schema(generator)
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct RoomEntry {
    /// The ID of the entry, not of the title.
    pub id: Uuid,
    /// Null when the account may not open the title, or when it is gone from its library now.
    pub item: Option<Shared>,
    pub locked: Option<Locked>,
    /// The edition that the room plays. Only with `locked` set to `edition`.
    pub edition: Option<String>,
    /// The file to play. Null when each file of the title is the right edition.
    pub file_id: Option<Uuid>,
    pub added_by: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Waiting {
    /// The members who are not ready.
    r#for: Vec<Uuid>,
    /// Milliseconds since the epoch.
    until: i64,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Next {
    entry: Uuid,
    item: Option<Shared>,
    locked: Option<Locked>,
    file_id: Option<Uuid>,
    /// When it starts, in milliseconds since the epoch. Null while paused, or when the room waits first.
    at: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct RoomState {
    /// The ID of the queue entry, not of the title.
    entry: Option<Uuid>,
    item: Option<Shared>,
    locked: Option<Locked>,
    edition: Option<String>,
    file_id: Option<Uuid>,
    /// Stays true while the room waits. The place stands still then.
    playing: bool,
    place_ms: i64,
    /// When that place holds, in milliseconds since the epoch. It can lie ahead.
    at: i64,
    waiting: Option<Waiting>,
    next: Option<Next>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, JsonSchema, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub(super) enum Presence {
    Invited,
    Here,
    Away,
    /// Paused for themselves.
    Apart,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "RoomMember")]
pub struct Member {
    /// The account.
    id: Uuid,
    name: String,
    image_url: Option<String>,
    you: bool,
    state: Presence,
    /// Has the current entry loaded.
    ready: bool,
    behind_ms: i64,
    /// The room waited for them twice within five minutes, and does not again for now.
    /// They catch up by themselves.
    catching_up: bool,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "Room")]
pub struct RoomView {
    id: Uuid,
    name: String,
    /// The name for other languages.
    name_say: Option<Say>,
    /// Who started it. Null when the account was deleted.
    host_id: Option<Uuid>,
    /// Who may remove people, renew the link and end the room now.
    manager_id: Option<Uuid>,
    /// Grows with every change of state or queue.
    revision: i64,
    members: Vec<Member>,
    state: RoomState,
    item_count: i64,
}

/// What an account gets of an entry.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Access {
    /// The title, or its copy in a library of the account, and the file when
    /// not each one will do.
    Open {
        entity: Uuid,
        file: Option<Uuid>,
    },
    Edition {
        entity: Uuid,
    },
    Unavailable {
        entity: Uuid,
    },
    Rights,
}

impl Access {
    pub fn open(&self) -> bool {
        matches!(self, Self::Open { .. })
    }

    fn entity(&self) -> Option<Uuid> {
        match self {
            Self::Open { entity, .. } | Self::Edition { entity } | Self::Unavailable { entity } => {
                Some(*entity)
            }
            Self::Rights => None,
        }
    }

    fn locked(&self) -> Option<Locked> {
        match self {
            Self::Open { .. } => None,
            Self::Edition { .. } => Some(Locked::Edition),
            Self::Unavailable { .. } => Some(Locked::Unavailable),
            Self::Rights => Some(Locked::Rights),
        }
    }
}

/// A file of a title that the account may open. The file is absent for a title
/// without one that can be read.
#[derive(Clone, Debug, sqlx::FromRow)]
struct FileRow {
    wanted: Uuid,
    entity: Uuid,
    file: Option<Uuid>,
    label: Option<String>,
    part: Option<i32>,
    duration_ms: Option<i64>,
    size_bytes: Option<i64>,
    /// The one that the account plays by choice.
    preferred: bool,
}

/// One way to play a title from start to end.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Cut {
    pub entity: Uuid,
    pub file: Uuid,
    pub label: Option<String>,
    pub duration_ms: Option<i64>,
    size: i64,
    preferred: bool,
}

/// The cuts of one title. Each file of a title in one part is one; of a title
/// in several parts, the parts of an edition together are.
fn cuts(rows: &[FileRow]) -> Vec<Cut> {
    let whole = |row: &FileRow| {
        Some(Cut {
            entity: row.entity,
            file: row.file?,
            label: row.label.clone(),
            duration_ms: row.duration_ms,
            size: row.size_bytes.unwrap_or_default(),
            preferred: row.preferred,
        })
    };
    let mut found: Vec<Cut> = Vec::new();
    let mut entities: Vec<Uuid> = rows.iter().map(|row| row.entity).collect();
    entities.sort_unstable();
    entities.dedup();
    for entity in entities {
        let own: Vec<_> = rows.iter().filter(|row| row.entity == entity).collect();
        if own.iter().all(|row| row.part.unwrap_or(1) == 1) {
            found.extend(own.into_iter().filter_map(whole));
            continue;
        }
        type Edition = (Option<String>, Vec<(i32, Cut)>);
        let mut editions: Vec<Edition> = Vec::new();
        for row in own {
            let Some(cut) = whole(row) else { continue };
            let part = row.part.unwrap_or(1);
            let edition = match editions.iter_mut().find(|(label, _)| *label == cut.label) {
                Some((_, parts)) => parts,
                None => {
                    editions.push((cut.label.clone(), Vec::new()));
                    &mut editions.last_mut().expect("just added").1
                }
            };
            match edition.iter_mut().find(|(number, _)| *number == part) {
                Some((_, held)) if held.size < cut.size => *held = cut,
                Some(_) => {}
                None => edition.push((part, cut)),
            }
        }
        for (_, mut parts) in editions {
            parts.sort_by_key(|(number, _)| *number);
            let duration_ms = parts.iter().map(|(_, cut)| cut.duration_ms).sum();
            let preferred = parts.iter().any(|(_, cut)| cut.preferred);
            let (_, first) = parts.swap_remove(0);
            found.push(Cut {
                duration_ms,
                preferred,
                ..first
            });
        }
    }
    found.sort_by_key(|cut| {
        (
            !cut.preferred,
            cut.label.is_some(),
            std::cmp::Reverse(cut.size),
            cut.file,
        )
    });
    found
}

fn same_cut(entry: &Entry, cut: &Cut) -> bool {
    entry.edition_label == cut.label
        && cut
            .duration_ms
            .is_none_or(|length| length.abs_diff(entry.duration_ms) <= SAME_CUT_MS)
}

fn judge(entry: &Entry, rows: &[FileRow]) -> Access {
    let Some(first) = rows
        .iter()
        .find(|row| row.entity == entry.entity_id)
        .or(rows.first())
    else {
        return Access::Rights;
    };
    let cuts = cuts(rows);
    if cuts.is_empty() {
        return Access::Unavailable {
            entity: first.entity,
        };
    }
    // The title itself before a copy of it.
    let fitting = cuts
        .iter()
        .filter(|cut| same_cut(entry, cut))
        .min_by_key(|cut| cut.entity != entry.entity_id);
    match fitting {
        Some(cut) => {
            let any = cuts
                .iter()
                .filter(|other| other.entity == cut.entity)
                .all(|other| same_cut(entry, other));
            Access::Open {
                entity: cut.entity,
                file: (!any).then_some(cut.file),
            }
        }
        None => Access::Edition {
            entity: first.entity,
        },
    }
}

/// The files of these titles, and of their copies, that the account may open.
async fn files(
    conn: impl sqlx::PgExecutor<'_>,
    rights: &Rights,
    titles: &[Uuid],
) -> sqlx::Result<Vec<FileRow>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "WITH same AS (
             SELECT w.id AS wanted,w.id AS entity FROM unnest($1::uuid[]) w(id)
             UNION
             SELECT c.entity_id,o.entity_id FROM entity_copies c
             JOIN entity_copies o ON o.group_id=c.group_id WHERE c.entity_id=ANY($1)
         )
         SELECT s.wanted,e.id AS entity,f.id AS file,nullif(ef.edition_label,'') AS label,
             ef.part_number AS part,f.duration_ms,f.size_bytes,
             coalesce(p.preferred_file_id=f.id,false) AS preferred
         FROM same s JOIN entities e ON e.id=s.entity
         LEFT JOIN (entity_files ef JOIN library_files f ON f.id=ef.file_id
             AND f.status<>'missing' AND f.class='primary') ON ef.entity_id=e.id AND e.available
         LEFT JOIN account_items p ON p.position_unit IS NOT NULL AND p.entity_id=e.id AND p.account_id=$3
         WHERE e.library_id=ANY($2) AND e.kind IN ('movie','episode','music_video','track'){}
         ORDER BY s.wanted,e.id,ef.part_number,f.id",
        rights.age.condition("e")
    )))
    .bind(titles)
    .bind(&rights.libraries)
    .bind(rights.account)
    .fetch_all(conn)
    .await
}

/// What the account gets of each entry, in their order.
pub(super) async fn access(
    conn: impl sqlx::PgExecutor<'_>,
    rights: &Rights,
    entries: &[Entry],
) -> sqlx::Result<Vec<Access>> {
    let mut titles: Vec<Uuid> = entries.iter().map(|entry| entry.entity_id).collect();
    titles.sort_unstable();
    titles.dedup();
    let rows = grouped(files(conn, rights, &titles).await?);
    Ok(entries
        .iter()
        .map(|entry| judge(entry, rows.get(&entry.entity_id).map_or(&[], Vec::as_slice)))
        .collect())
}

fn grouped(rows: Vec<FileRow>) -> HashMap<Uuid, Vec<FileRow>> {
    let mut by = HashMap::<_, Vec<_>>::new();
    for row in rows {
        by.entry(row.wanted).or_default().push(row);
    }
    by
}

/// The cut of each title that the account would play itself. Nothing for one
/// that it cannot play.
pub(super) async fn own_cuts(
    pool: &PgPool,
    rights: &Rights,
    titles: &[Uuid],
) -> sqlx::Result<HashMap<Uuid, Cut>> {
    Ok(grouped(files(pool, rights, titles).await?)
        .into_iter()
        .filter_map(|(title, rows)| Some((title, cuts(&rows).into_iter().next()?)))
        .collect())
}

/// The entries as the account sees them.
pub(super) async fn entries(
    pool: &PgPool,
    rights: &Rights,
    entries: &[Entry],
) -> Result<Vec<RoomEntry>, ApiError> {
    let access = access(pool, rights, entries).await?;
    let ids: Vec<Uuid> = access.iter().filter_map(Access::entity).collect();
    let items: HashMap<Uuid, Shared> = if ids.is_empty() {
        HashMap::new()
    } else {
        listed_songs(pool, rights.account, ids)
            .await?
            .items
            .into_iter()
            .map(|item| (item.id, Shared(Arc::new(item))))
            .collect()
    };
    Ok(entries
        .iter()
        .zip(access)
        .map(|(entry, access)| RoomEntry {
            id: entry.id,
            item: access.entity().and_then(|id| items.get(&id).cloned()),
            locked: access.locked(),
            edition: matches!(access, Access::Edition { .. })
                .then(|| entry.edition_label.clone())
                .flatten(),
            file_id: match access {
                Access::Open { file, .. } => file,
                _ => None,
            },
            added_by: entry.added_by,
        })
        .collect())
}

#[derive(sqlx::FromRow)]
pub(super) struct MemberRow {
    pub account: Uuid,
    pub name: String,
    pub state: Presence,
    pub last_seen_at: Option<DateTime<Utc>>,
}

/// The members and those invited, who joined first being first.
pub(super) async fn members(
    conn: impl sqlx::PgExecutor<'_>,
    room: Uuid,
) -> sqlx::Result<Vec<MemberRow>> {
    sqlx::query_as(
        "SELECT m.account_id AS account,a.username AS name,m.state,m.last_seen_at
         FROM room_members m JOIN accounts a ON a.id=m.account_id
         WHERE m.room_id=$1 AND m.state IN ('invited','here','away','apart') AND NOT a.disabled
         ORDER BY m.joined_at NULLS LAST,a.username",
    )
    .bind(room)
    .fetch_all(conn)
    .await
}

/// Who may manage the room: the host, or the one who joined first while the
/// host is away for more than two minutes.
pub(super) fn manager(room: &Room, members: &[MemberRow], now: DateTime<Utc>) -> Option<Uuid> {
    let host = members
        .iter()
        .find(|member| Some(member.account) == room.host_id);
    if let Some(host) = host {
        let lately = host
            .last_seen_at
            .is_some_and(|at| now - at < chrono::TimeDelta::minutes(2));
        if matches!(host.state, Presence::Here | Presence::Apart)
            || host.state == Presence::Away && lately
        {
            return room.host_id;
        }
    }
    members
        .iter()
        .find(|member| matches!(member.state, Presence::Here | Presence::Apart))
        .map(|member| member.account)
        .or(room.host_id)
}

pub(super) async fn entry_after(
    conn: impl sqlx::PgExecutor<'_>,
    room: &Room,
) -> sqlx::Result<Option<Entry>> {
    Ok(entries_after(conn, room.id, room.entry_position, 1)
        .await?
        .pop())
}

pub(super) async fn entries_after(
    conn: impl sqlx::PgExecutor<'_>,
    room: Uuid,
    position: i32,
    most: i64,
) -> sqlx::Result<Vec<Entry>> {
    sqlx::query_as(
        "SELECT i.id,i.position,i.entity_id,i.edition_label,i.duration_ms,i.added_by,
             e.kind='track' AS music
         FROM room_items i JOIN entities e ON e.id=i.entity_id
         WHERE i.room_id=$1 AND i.position>$2 ORDER BY i.position LIMIT $3",
    )
    .bind(room)
    .bind(position)
    .bind(most)
    .fetch_all(conn)
    .await
}

/// What the name of a room says: the server names each after who started it.
pub(super) fn party(name: &str) -> Option<Say> {
    let host = name.strip_suffix("'s party")?;
    Some(Say::one("party_of", "name", host))
}

fn member_view(room: &Room, row: &MemberRow, viewer: Uuid) -> Member {
    let output = room
        .entry_id
        .and_then(|entry| live::output(room.id, row.account, entry));
    Member {
        id: row.account,
        name: row.name.clone(),
        image_url: None,
        you: row.account == viewer,
        state: row.state,
        ready: output.as_ref().is_some_and(|o| o.ready && !o.stalled),
        behind_ms: output.map_or(0, |o| o.behind_ms),
        catching_up: !live::waits_for(room.id, row.account),
    }
}

pub(super) async fn member(
    pool: &PgPool,
    room: &Room,
    account: Uuid,
    viewer: Uuid,
) -> sqlx::Result<Option<Member>> {
    Ok(members(pool, room.id)
        .await?
        .iter()
        .find(|row| row.account == account)
        .map(|row| member_view(room, row, viewer)))
}

/// The whole room for one member. `session` is the sign-in that asks, whose
/// own streams do not count against its limit.
pub(super) async fn room(
    pool: &PgPool,
    rights: &Rights,
    session: Uuid,
    room: &Room,
) -> Result<RoomView, ApiError> {
    let now = Utc::now();
    let people = members(pool, room.id).await?;
    let current = super::entry(pool, room.id, room.entry_id).await?;
    let next = entry_after(pool, room).await?;
    let both: Vec<Entry> = current.iter().chain(&next).cloned().collect();
    let mut views = entries(pool, rights, &both).await?.into_iter();
    let mut shown = current.as_ref().and_then(|_| views.next());
    if let Some(entry) = shown.as_mut().filter(|entry| entry.locked.is_none())
        && let Some(file) = streamed(pool, rights, current.as_ref()).await?
    {
        let mut tx = pool.begin().await?;
        if !crate::rights::stream_free(&mut tx, rights, session, file).await? {
            entry.locked = Some(Locked::Streams);
        }
    }
    let ends = current
        .as_ref()
        .filter(|entry| entry.music)
        .and_then(|entry| room.ends_at(entry));
    let next = next.and_then(|entry| {
        let view = views.next()?;
        Some(Next {
            entry: entry.id,
            item: view.item,
            locked: view.locked,
            file_id: view.file_id,
            at: ends.filter(|_| entry.music).map(|at| at.timestamp_millis()),
        })
    });
    let members: Vec<Member> = people
        .iter()
        .map(|row| member_view(room, row, rights.account))
        .collect();
    let item_count = sqlx::query_scalar("SELECT count(*) FROM room_items WHERE room_id=$1")
        .bind(room.id)
        .fetch_one(pool)
        .await?;
    let hidden = shown
        .as_ref()
        .is_some_and(|entry| entry.locked == Some(Locked::Rights));
    Ok(RoomView {
        id: room.id,
        name: room.name.clone(),
        name_say: party(&room.name),
        host_id: room.host_id,
        manager_id: manager(room, &people, now),
        revision: room.revision,
        item_count,
        state: RoomState {
            entry: room.entry_id,
            playing: room.playing,
            // The place would tell something of a title that is not theirs.
            place_ms: if hidden { 0 } else { room.place_ms },
            at: room.place_at.timestamp_millis(),
            waiting: room.waits_until.map(|until| Waiting {
                r#for: members
                    .iter()
                    .filter(|m| m.state == Presence::Here && !m.ready && !m.catching_up)
                    .map(|m| m.id)
                    .collect(),
                until: until.timestamp_millis(),
            }),
            locked: shown.as_ref().and_then(|entry| entry.locked),
            edition: shown.as_ref().and_then(|entry| entry.edition.clone()),
            file_id: shown.as_ref().and_then(|entry| entry.file_id),
            item: shown.and_then(|entry| entry.item),
            next: next.map(|mut next| {
                if hidden {
                    next.at = None;
                }
                next
            }),
        },
        members,
    })
}

/// A file of the entry that the account would stream, to ask for its limit.
async fn streamed(
    pool: &PgPool,
    rights: &Rights,
    entry: Option<&Entry>,
) -> sqlx::Result<Option<Uuid>> {
    let Some(entry) = entry.filter(|_| rights.max_streams.is_some()) else {
        return Ok(None);
    };
    Ok(own_cuts(pool, rights, &[entry.entity_id])
        .await?
        .remove(&entry.entity_id)
        .map(|cut| cut.file))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TITLE: Uuid = Uuid::from_u128(1);
    const COPY: Uuid = Uuid::from_u128(2);

    fn file(entity: Uuid, id: u128, label: Option<&str>, part: i32, seconds: i64) -> FileRow {
        FileRow {
            wanted: TITLE,
            entity,
            file: Some(Uuid::from_u128(id)),
            label: label.map(Into::into),
            part: Some(part),
            duration_ms: Some(seconds * 1000),
            size_bytes: Some(id as i64),
            preferred: false,
        }
    }

    fn entry(label: Option<&str>, seconds: i64) -> Entry {
        Entry {
            id: Uuid::nil(),
            position: 0,
            entity_id: TITLE,
            edition_label: label.map(Into::into),
            duration_ms: seconds * 1000,
            added_by: None,
            music: false,
        }
    }

    fn open(entity: Uuid, file: Option<u128>) -> Access {
        Access::Open {
            entity,
            file: file.map(Uuid::from_u128),
        }
    }

    #[test]
    fn a_member_gets_the_same_cut_or_none() {
        let theatrical = file(TITLE, 10, None, 1, 6000);
        let better = file(TITLE, 11, None, 1, 6002);
        let extended = file(TITLE, 12, Some("Extended"), 1, 7000);
        let one = entry(None, 6000);
        assert_eq!(judge(&one, &[]), Access::Rights);
        assert_eq!(
            judge(&one, &[theatrical.clone(), better.clone()]),
            open(TITLE, None),
            "any file will do"
        );
        assert_eq!(
            judge(&one, &[theatrical, better, extended.clone()]),
            open(TITLE, Some(11))
        );
        assert_eq!(
            judge(&one, &[extended]),
            Access::Edition { entity: TITLE },
            "another name"
        );
        assert_eq!(
            judge(&one, &[file(TITLE, 13, None, 1, 6004)]),
            Access::Edition { entity: TITLE },
            "another length"
        );
    }

    #[test]
    fn a_copy_stands_in_and_a_missing_file_is_told() {
        let one = entry(None, 6000);
        assert_eq!(
            judge(&one, &[file(COPY, 20, None, 1, 6001)]),
            open(COPY, None)
        );
        let mut gone = file(TITLE, 10, None, 1, 6000);
        gone.file = None;
        assert_eq!(
            judge(&one, std::slice::from_ref(&gone)),
            Access::Unavailable { entity: TITLE }
        );
        assert_eq!(
            judge(&one, &[gone, file(COPY, 20, None, 1, 6001)]),
            open(COPY, None)
        );
    }

    #[test]
    fn the_parts_of_an_edition_are_one_cut() {
        let rows = [
            file(TITLE, 10, None, 1, 3000),
            file(TITLE, 11, None, 2, 3000),
            file(TITLE, 12, Some("Extended"), 1, 3500),
            file(TITLE, 13, Some("Extended"), 2, 3500),
        ];
        let lengths: Vec<_> = cuts(&rows)
            .into_iter()
            .map(|cut| (cut.label, cut.duration_ms))
            .collect();
        assert_eq!(
            lengths,
            [
                (None, Some(6_000_000)),
                (Some("Extended".into()), Some(7_000_000))
            ]
        );
        assert_eq!(
            judge(&entry(Some("Extended"), 7000), &rows),
            open(TITLE, Some(12))
        );
    }

    #[test]
    fn the_host_is_stood_in_for_after_two_minutes() {
        let now = Utc::now();
        let row = |id: u128, state, minutes| MemberRow {
            account: Uuid::from_u128(id),
            name: id.to_string(),
            state,
            last_seen_at: Some(now - chrono::TimeDelta::minutes(minutes)),
        };
        let room = |host| Room {
            id: Uuid::nil(),
            host_id: Some(Uuid::from_u128(host)),
            name: String::new(),
            entry_id: None,
            entry_position: 0,
            playing: false,
            place_ms: 0,
            place_at: now,
            waits_until: None,
            revision: 1,
            empty_since: None,
        };
        let who = |rows: &[MemberRow]| manager(&room(1), rows, now).map(|id| id.as_u128());
        let friend = || row(2, Presence::Here, 0);
        assert_eq!(who(&[friend(), row(1, Presence::Here, 60)]), Some(1));
        assert_eq!(who(&[friend(), row(1, Presence::Away, 1)]), Some(1));
        assert_eq!(who(&[friend(), row(1, Presence::Away, 3)]), Some(2));
        assert_eq!(who(&[friend()]), Some(2));
    }
}
