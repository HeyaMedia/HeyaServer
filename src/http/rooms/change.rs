//! Changes of a room. Each one locks the room, so that two at once follow each
//! other, and is told to the members after it is saved.

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::{
    Refusal,
    live::{self, Ended, Signal},
    state::{Entry, Room},
    view::{self, Presence},
};
use crate::rights;

/// The newest messages of a room that are kept.
const MESSAGES: i64 = 500;

macro_rules! room_row {
    ($rest:literal) => {
        concat!(
            "SELECT id,host_id,name,entry_id,entry_position,playing,place_ms,place_at,
                 waits_until,revision,empty_since FROM rooms ",
            $rest
        )
    };
}

/// The room when the account is in it. For anybody else it does not exist.
pub(super) async fn mine(pool: &PgPool, user: Uuid, room: Uuid) -> sqlx::Result<Option<Room>> {
    sqlx::query_as(room_row!(
        "WHERE id=$1 AND EXISTS (SELECT FROM room_members m WHERE m.room_id=id
             AND m.account_id=$2 AND m.state IN ('here','away','apart'))"
    ))
    .bind(room)
    .bind(user)
    .fetch_optional(pool)
    .await
}

/// Hold the room of a member until the transaction ends, for what is saved
/// beside its state. A room that ends meanwhile is refused, not written to.
pub(super) async fn hold(
    tx: &mut Transaction<'_, Postgres>,
    user: Uuid,
    room: Uuid,
) -> Result<(), Refusal> {
    let held = sqlx::query(
        "SELECT FROM rooms r JOIN room_members m ON m.room_id=r.id
         WHERE r.id=$1 AND m.account_id=$2 AND m.state IN ('here','away','apart')
         FOR KEY SHARE OF r",
    )
    .bind(room)
    .bind(user)
    .fetch_optional(&mut **tx)
    .await?;
    held.map(|_| ()).ok_or_else(Refusal::ended)
}

/// A change in the making. Everything it reads goes over its own connection:
/// many changes that each ask for a second one would wait for each other.
pub(super) struct Change {
    pub tx: Transaction<'static, Postgres>,
    pub room: Room,
    pub entry: Option<Entry>,
    pub now: DateTime<Utc>,
    queue: bool,
    message: Option<i64>,
}

impl Change {
    /// Lock the room for a member of it.
    pub async fn open(pool: &PgPool, user: Uuid, room: Uuid) -> Result<Self, Refusal> {
        if !live::allowed(user, live::Pace::Change) {
            return Err(Refusal::too_fast());
        }
        let mut change = Self::lock(pool, room).await?.ok_or_else(Refusal::ended)?;
        let inside: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM room_members WHERE room_id=$1 AND account_id=$2
                 AND state IN ('here','away','apart'))",
        )
        .bind(room)
        .bind(user)
        .fetch_one(&mut *change.tx)
        .await?;
        if inside {
            Ok(change)
        } else {
            Err(Refusal::ended())
        }
    }

    /// Lock the room for the server itself.
    pub async fn lock(pool: &PgPool, room: Uuid) -> sqlx::Result<Option<Self>> {
        let mut tx = pool.begin().await?;
        let row: Option<Room> = sqlx::query_as(room_row!("WHERE id=$1 FOR UPDATE"))
            .bind(room)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(room) = row else { return Ok(None) };
        let entry = super::entry(&mut *tx, room.id, room.entry_id).await?;
        Ok(Some(Self {
            tx,
            room,
            entry,
            now: Utc::now(),
            queue: false,
            message: None,
        }))
    }

    /// Refuse a request that means another entry than the present one.
    pub fn at(&self, entry: Uuid) -> Result<Entry, Refusal> {
        self.entry
            .clone()
            .filter(|now| now.id == entry)
            .ok_or(Refusal::Changed)
    }

    /// Refuse a request that saw another state.
    pub fn seen(&self, revision: i64) -> Result<(), Refusal> {
        if self.room.revision == revision {
            Ok(())
        } else {
            Err(Refusal::Changed)
        }
    }

    /// The members' queue has to be read again.
    pub fn queue_changed(&mut self) {
        self.queue = true;
    }

    /// Whether everybody who is here and can play the entry has it loaded.
    pub async fn all_ready(&mut self, entry: &Entry) -> sqlx::Result<bool> {
        if entry.music {
            return Ok(true);
        }
        for member in view::members(&mut *self.tx, self.room.id).await? {
            if member.state != Presence::Here
                || !live::waits_for(self.room.id, member.account)
                || live::output(self.room.id, member.account, entry.id)
                    .is_some_and(|output| output.ready && !output.stalled)
            {
                continue;
            }
            let Some(rights) = rights::of(&mut *self.tx, member.account).await? else {
                continue;
            };
            let access = view::access(&mut *self.tx, &rights, std::slice::from_ref(entry)).await?;
            if access.first().is_some_and(view::Access::open) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Play the present entry from its place.
    pub async fn begin(&mut self) -> sqlx::Result<()> {
        let Some(entry) = self.entry.clone() else {
            return Ok(());
        };
        let ready = self.all_ready(&entry).await?;
        self.room.begin(&entry, ready, self.now);
        Ok(())
    }

    /// Write down who did what. The apps have the words.
    pub async fn note(&mut self, user: Uuid, action: &str) -> sqlx::Result<()> {
        let place = self.room.place(self.now);
        let entry = self.room.entry_id;
        self.message = Some(
            say(
                &mut self.tx,
                self.room.id,
                user,
                "action",
                action,
                entry,
                Some(place),
            )
            .await?,
        );
        Ok(())
    }

    /// Save the state with a new revision, and tell the members.
    pub async fn save(mut self) -> sqlx::Result<Room> {
        self.room.revision += 1;
        self.finish().await
    }

    /// Save what is no change of state or queue, such as who is there.
    pub async fn finish(mut self) -> sqlx::Result<Room> {
        let room = &self.room;
        sqlx::query(
            "UPDATE rooms SET host_id=$2,entry_id=$3,entry_position=$4,playing=$5,place_ms=$6,
                 place_at=$7,waits_until=$8,revision=$9,empty_since=$10 WHERE id=$1",
        )
        .bind(room.id)
        .bind(room.host_id)
        .bind(room.entry_id)
        .bind(room.entry_position)
        .bind(room.playing)
        .bind(room.place_ms)
        .bind(room.place_at)
        .bind(room.waits_until)
        .bind(room.revision)
        .bind(room.empty_since)
        .execute(&mut *self.tx)
        .await?;
        self.tx.commit().await?;
        let room = self.room;
        live::tell(Signal::Room(room.id));
        if self.queue {
            live::tell(Signal::Items {
                room: room.id,
                revision: room.revision,
            });
        }
        if let Some(id) = self.message {
            live::tell(Signal::Message { room: room.id, id });
        }
        live::wake(room.id);
        Ok(room)
    }

    /// End the room for all. Queue and messages go with it.
    pub async fn end(mut self, reason: Ended) -> sqlx::Result<()> {
        let accounts: Vec<Uuid> = sqlx::query_scalar(
            "SELECT account_id FROM room_members WHERE room_id=$1 AND state IN ('here','away','apart')",
        )
        .bind(self.room.id)
        .fetch_all(&mut *self.tx)
        .await?;
        let invited: Vec<Uuid> = sqlx::query_scalar(
            "SELECT account_id FROM room_members WHERE room_id=$1 AND state='invited'",
        )
        .bind(self.room.id)
        .fetch_all(&mut *self.tx)
        .await?;
        sqlx::query("DELETE FROM rooms WHERE id=$1")
            .bind(self.room.id)
            .execute(&mut *self.tx)
            .await?;
        self.tx.commit().await?;
        let room = self.room.id;
        live::forget(room, None);
        live::wake(room);
        live::tell(Signal::Ended {
            room,
            accounts: accounts.into(),
            reason,
        });
        live::tell(Signal::Uninvited {
            room,
            accounts: invited.into(),
        });
        Ok(())
    }

    /// After somebody came or went: keep a host, and count from when the room
    /// is empty.
    pub async fn settle(&mut self) -> sqlx::Result<()> {
        let members = view::members(&mut *self.tx, self.room.id).await?;
        let mut inside = members.iter().filter(|m| m.state != Presence::Invited);
        let anybody = members
            .iter()
            .any(|m| matches!(m.state, Presence::Here | Presence::Apart));
        if !members
            .iter()
            .any(|m| Some(m.account) == self.room.host_id && m.state != Presence::Invited)
            && let Some(first) = inside.next()
        {
            self.room.host_id = Some(first.account);
        }
        self.room.empty_since = match self.room.empty_since {
            _ if anybody => None,
            since => since.or(Some(self.now)),
        };
        // Nobody is left to hear it.
        if !anybody && self.room.playing {
            self.room.hold(self.now);
            self.room.revision += 1;
        }
        Ok(())
    }
}

/// Add a message, and drop those beyond the newest that are kept.
pub(super) async fn say(
    tx: &mut Transaction<'_, Postgres>,
    room: Uuid,
    user: Uuid,
    kind: &str,
    text: &str,
    entry: Option<Uuid>,
    place_ms: Option<i64>,
) -> sqlx::Result<i64> {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO room_messages(room_id,account_id,kind,text,entry_id,place_ms)
         VALUES($1,$2,$3,$4,$5,$6) RETURNING id",
    )
    .bind(room)
    .bind(user)
    .bind(kind)
    .bind(text)
    .bind(entry)
    .bind(place_ms)
    .fetch_one(&mut **tx)
    .await?;
    sqlx::query(
        "DELETE FROM room_messages WHERE room_id=$1 AND id<=(SELECT id FROM room_messages
             WHERE room_id=$1 ORDER BY id DESC OFFSET $2 LIMIT 1)",
    )
    .bind(room)
    .bind(MESSAGES)
    .execute(&mut **tx)
    .await?;
    Ok(id)
}
