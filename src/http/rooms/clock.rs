//! The server's own part: it goes to the next title, ends a wait, and ends a
//! room that nobody is in.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use anyhow::Result;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    change::Change,
    live::{self, Ended},
    state::EMPTY,
    view,
};
use crate::rights;

/// An app that loses its connection has this long before the member is away.
const GRACE: Duration = Duration::from_secs(10);
/// The rooms are looked at this often, whatever is due.
const LOOK: Duration = Duration::from_secs(5);

/// Follow the rooms until the server stops.
pub(crate) async fn keep_rooms(pool: PgPool, stop: CancellationToken) -> Result<()> {
    // Nobody is connected after a restart. The ten minutes count from now, so
    // that all can come back.
    sqlx::query(
        "WITH gone AS (
             UPDATE room_members SET state='away',last_seen_at=now()
             WHERE state IN ('here','apart') AND account_id NOT IN (SELECT unnest($1::uuid[]))
         )
         UPDATE rooms SET empty_since=now()",
    )
    .bind(live::all_present())
    .execute(&pool)
    .await?;
    for account in live::all_present() {
        came(&pool, account).await?;
    }
    let mut due: HashMap<Uuid, DateTime<Utc>> = HashMap::new();
    for room in rooms(&pool).await? {
        look(&pool, room, &mut due).await;
    }
    let mut looked = Instant::now();
    loop {
        let next = due.values().min().copied();
        let wait = next.map_or(LOOK, |at| {
            (at - Utc::now()).to_std().unwrap_or_default().min(LOOK)
        });
        let changed = tokio::select! {
            () = stop.cancelled() => return Ok(()),
            changed = live::woken() => changed,
            () = tokio::time::sleep(wait) => Default::default(),
        };
        for room in changed {
            look(&pool, room, &mut due).await;
        }
        let now = Utc::now();
        let late: Vec<Uuid> = due
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(room, _)| *room)
            .collect();
        for room in late {
            look(&pool, room, &mut due).await;
        }
        if looked.elapsed() < LOOK {
            continue;
        }
        looked = Instant::now();
        if let Err(error) = sweep(&pool, &mut due).await {
            tracing::warn!(%error, "could not look after the rooms");
        }
    }
}

/// What has no signal of its own: a title that was deleted while it played, and
/// an account that may no longer sign in.
async fn sweep(pool: &PgPool, due: &mut HashMap<Uuid, DateTime<Utc>>) -> sqlx::Result<()> {
    let lost: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM rooms WHERE playing AND entry_id IS NULL")
            .fetch_all(pool)
            .await?;
    for room in lost {
        look(pool, room, due).await;
    }
    let gone: Vec<Uuid> = sqlx::query_scalar(
        "SELECT m.account_id FROM room_members m
         WHERE m.state IN ('here','away','apart') AND NOT EXISTS (
             SELECT FROM accounts a JOIN account_sessions s ON s.account_id=a.id
             WHERE a.id=m.account_id AND NOT a.disabled AND s.revoked_at IS NULL
               AND s.expires_at>now())",
    )
    .fetch_all(pool)
    .await?;
    for account in gone {
        super::members::leave_all(pool, account).await?;
    }
    Ok(())
}

async fn rooms(pool: &PgPool) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar("SELECT id FROM rooms")
        .fetch_all(pool)
        .await
}

/// Do what is due in the room, and note when the next thing is.
async fn look(pool: &PgPool, room: Uuid, due: &mut HashMap<Uuid, DateTime<Utc>>) {
    match advance(pool, room).await {
        Ok(Some(at)) => {
            due.insert(room, at);
        }
        Ok(None) => {
            due.remove(&room);
        }
        Err(error) => {
            tracing::warn!(%room, %error, "could not follow a room");
            due.insert(room, Utc::now() + LOOK);
        }
    }
}

async fn advance(pool: &PgPool, room: Uuid) -> sqlx::Result<Option<DateTime<Utc>>> {
    let Some(mut change) = Change::lock(pool, room).await? else {
        return Ok(None);
    };
    let now = change.now;
    let Some(at) = change.room.due(change.entry.as_ref(), now) else {
        return Ok(None);
    };
    if at > now {
        return Ok(Some(at));
    }
    if change
        .room
        .empty_since
        .is_some_and(|since| since + EMPTY <= now)
    {
        change.end(Ended::Empty).await?;
        return Ok(None);
    }
    if let Some(entry) = change.entry.clone().filter(|_| {
        change
            .room
            .waits_until
            .is_some_and(|until| until <= change.now)
    }) {
        // It waited long enough. Who is behind catches up.
        change.room.begin(&entry, true, now);
    } else {
        let ended = change
            .entry
            .as_ref()
            .and_then(|entry| change.room.ends_at(entry));
        next(&mut change, ended).await?;
    }
    let saved = change.save().await?;
    let entry = super::entry(pool, saved.id, saved.entry_id).await?;
    Ok(saved.due(entry.as_ref(), now))
}

/// Go to the next entry that somebody here can play, or stop at the end.
async fn next(change: &mut Change, ended: Option<DateTime<Utc>>) -> sqlx::Result<()> {
    /// Entries that are asked for at once.
    const PART: i64 = 100;
    let music = change.entry.as_ref().is_some_and(|entry| entry.music);
    let room = change.room.id;
    let mut here = Vec::new();
    for member in view::members(&mut *change.tx, room).await? {
        if member.state == view::Presence::Here
            && let Some(rights) = rights::of(&mut *change.tx, member.account).await?
        {
            here.push(rights);
        }
    }
    loop {
        let after = change.room.entry_position;
        let entries = view::entries_after(&mut *change.tx, room, after, PART).await?;
        let Some(last) = entries.last() else { break };
        // Nobody to hear it: it waits at the start of the next.
        if here.is_empty() {
            change.room.go_to(&entries[0]);
            change.room.playing = false;
            change.room.place_at = change.now;
            change.entry = entries.into_iter().next();
            return Ok(());
        }
        let mut playable = vec![false; entries.len()];
        for rights in &here {
            let access = view::access(&mut *change.tx, rights, &entries).await?;
            for (playable, access) in playable.iter_mut().zip(&access) {
                *playable |= access.open();
            }
        }
        let Some(found) = playable.iter().position(|open| *open) else {
            change.room.go_to(last);
            change.entry = Some(last.clone());
            continue;
        };
        let entry = &entries[found];
        change.room.go_to(entry);
        change.entry = Some(entry.clone());
        match ended.filter(|_| music && entry.music) {
            Some(ended) => change.room.follow(entry, ended),
            None => change.begin().await?,
        }
        return Ok(());
    }
    // The end of the queue: stay at the last entry, stopped.
    change.room.hold(change.now);
    if let Some(entry) = &change.entry {
        change.room.place_ms = entry.duration_ms;
    }
    Ok(())
}

/// An open event stream of the account. Its end counts however it comes, also
/// by a crash.
pub(in crate::http) struct Arrival {
    pool: PgPool,
    account: Uuid,
}

impl Arrival {
    pub(in crate::http) fn new(pool: &PgPool, account: Uuid) -> Self {
        if live::arrive(account) {
            let pool = pool.clone();
            tokio::spawn(async move {
                if let Err(error) = came(&pool, account).await {
                    tracing::warn!(%account, %error, "could not note a member of a room");
                }
            });
        }
        Self {
            pool: pool.clone(),
            account,
        }
    }
}

impl Drop for Arrival {
    fn drop(&mut self) {
        let last = live::depart(self.account);
        // While the server stops there is no runtime any more. The next start
        // sets everybody to away.
        if let Ok(runtime) = tokio::runtime::Handle::try_current()
            && last
        {
            runtime.spawn(departed(self.pool.clone(), self.account));
        }
    }
}

/// The last stream of the account closed.
async fn departed(pool: PgPool, account: Uuid) {
    let left = async {
        // Who is signed out everywhere or disabled leaves at once.
        if !signed_in(&pool, account).await? {
            return super::members::leave_all(&pool, account).await;
        }
        tokio::time::sleep(GRACE).await;
        if live::present(account) {
            return Ok(());
        }
        present(&pool, account, "away").await
    };
    if let Err(error) = left.await {
        tracing::warn!(%account, %error, "could not note a member of a room");
    }
}

async fn signed_in(pool: &PgPool, account: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM accounts a JOIN account_sessions s ON s.account_id=a.id
             WHERE a.id=$1 AND NOT a.disabled AND s.revoked_at IS NULL AND s.expires_at>now())",
    )
    .bind(account)
    .fetch_one(pool)
    .await
}

async fn came(pool: &PgPool, account: Uuid) -> sqlx::Result<()> {
    present(pool, account, "here").await
}

/// Note that a member is here or away. One who paused for themselves stays so.
async fn present(pool: &PgPool, account: Uuid, state: &str) -> sqlx::Result<()> {
    let room: Option<Uuid> = sqlx::query_scalar(
        "SELECT room_id FROM room_members WHERE account_id=$1 AND state IN ('here','away','apart')",
    )
    .bind(account)
    .fetch_optional(pool)
    .await?;
    let Some(room) = room else { return Ok(()) };
    let Some(mut change) = Change::lock(pool, room).await? else {
        return Ok(());
    };
    sqlx::query(
        "UPDATE room_members SET state=$3,last_seen_at=now() WHERE room_id=$1 AND account_id=$2
             AND state IN ('here','away','apart') AND NOT (state='apart' AND $3='here')",
    )
    .bind(room)
    .bind(account)
    .bind(state)
    .execute(&mut *change.tx)
    .await?;
    change.settle().await?;
    change.finish().await?;
    Ok(())
}
