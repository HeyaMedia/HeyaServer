//! Playlists that several accounts have. The owner adds accounts of the server,
//! to listen or also to change. Each sees only the songs that its own libraries
//! and age limit let through.
use std::collections::{BTreeMap, HashSet};

use aide::axum::{
    ApiRouter,
    routing::{get_with, put_with},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{ApiError, Problem, Section, Session, bump_revision, hidden, read_committed};
use crate::http::client::protected;

const MOST: i64 = 50;

/// Lock an account for a change of its profile, and give its revision. With a
/// playlist, everybody who has that is locked as well: its owner, so that one
/// change at a time happens, and the others, whose revision grows with it. All
/// in the order of their IDs, so that two changes never wait for each other.
pub(super) async fn lock(
    conn: &mut PgConnection,
    user: Uuid,
    list: Option<Uuid>,
) -> sqlx::Result<i64> {
    if let Some(list) = list {
        sqlx::query(concat!(
            "SELECT FROM accounts WHERE id=$1 OR id IN (
                 SELECT l.account_id FROM lists l WHERE l.id=$2 AND ",
            crate::rights::list_open!("$1"),
            "    UNION ALL SELECT m.account_id FROM list_members m JOIN lists l ON l.id=m.list_id
                 WHERE l.id=$2 AND ",
            crate::rights::list_open!("$1"),
            ") ORDER BY id FOR NO KEY UPDATE"
        ))
        .bind(user)
        .bind(list)
        .execute(&mut *conn)
        .await?;
    }
    super::lock_revision(conn, user, Section::Playlists).await
}

/// Raise the revision of the others who have a playlist, so that their devices
/// read it again. Follows [`lock`].
pub(super) async fn tell(conn: &mut PgConnection, user: Uuid, list: Uuid) -> sqlx::Result<()> {
    sqlx::query(concat!(
        "UPDATE accounts SET profile_revision=profile_revision+1 WHERE id<>$1 AND id IN (
             SELECT l.account_id FROM lists l WHERE l.id=$2 AND ",
        crate::rights::list_open!("$1"),
        "    UNION ALL SELECT m.account_id FROM list_members m JOIN lists l ON l.id=m.list_id
             WHERE l.id=$2 AND ",
        crate::rights::list_open!("$1"),
        ")"
    ))
    .bind(user)
    .bind(list)
    .execute(conn)
    .await?;
    Ok(())
}

/// The same after a sync with another service, which holds the lock of the
/// owner alone. Who changes the own profile at this moment is passed over: to
/// wait could end in two changes that wait for each other.
pub(crate) async fn synced(conn: &mut PgConnection, list: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE accounts SET profile_revision=profile_revision+1 WHERE id IN (
             SELECT a.id FROM accounts a JOIN list_members m ON m.account_id=a.id
             WHERE m.list_id=$1 ORDER BY a.id FOR NO KEY UPDATE OF a SKIP LOCKED)",
    )
    .bind(list)
    .execute(conn)
    .await?;
    Ok(())
}

/// Refuse who was added to listen only. A playlist that the account does not
/// have at all is left to the caller, which hides it.
pub(super) async fn may_change(
    conn: &mut PgConnection,
    user: Uuid,
    list: Uuid,
) -> Result<(), ApiError> {
    let listens: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM list_members WHERE list_id=$1 AND account_id=$2 AND NOT may_change)",
    )
    .bind(list)
    .bind(user)
    .fetch_one(conn)
    .await?;
    if listens {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "playlist_listen_only"));
    }
    Ok(())
}

/// Take a playlist of somebody else off the own ones. False for an own one.
pub(super) async fn leave(conn: &mut PgConnection, user: Uuid, list: Uuid) -> sqlx::Result<bool> {
    let left = sqlx::query("DELETE FROM list_members WHERE list_id=$1 AND account_id=$2")
        .bind(list)
        .bind(user)
        .execute(conn)
        .await?;
    Ok(left.rows_affected() > 0)
}

/// Remember who added the songs that are new. A song without a name is one of
/// the owner.
pub(super) async fn note_additions(
    conn: &mut PgConnection,
    user: Uuid,
    list: Uuid,
    old: &HashSet<Uuid>,
    now: &[Uuid],
) -> sqlx::Result<()> {
    let new: Vec<Uuid> = now.iter().copied().filter(|id| !old.contains(id)).collect();
    let kept: HashSet<Uuid> = now.iter().copied().collect();
    let gone: Vec<Uuid> = old.difference(&kept).chain(&new).copied().collect();
    if gone.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "DELETE FROM list_additions WHERE list_id=$1
           AND entity_id IN (SELECT unnest($2::uuid[]))",
    )
    .bind(list)
    .bind(&gone)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO list_additions (list_id,entity_id,account_id)
         SELECT l.id,w.id,$3 FROM lists l CROSS JOIN (SELECT DISTINCT unnest($2::uuid[]) AS id) w
         WHERE l.id=$1 AND l.account_id<>$3",
    )
    .bind(list)
    .bind(&new)
    .bind(user)
    .execute(conn)
    .await?;
    Ok(())
}

/// What an account sees of the others who have a playlist.
#[derive(sqlx::FromRow)]
pub(super) struct Shared {
    owner: Uuid,
    owner_name: String,
    mine: bool,
    may_change: bool,
    people: i64,
    added: sqlx::types::Json<BTreeMap<Uuid, String>>,
}

impl Shared {
    /// `hidden` songs are not open to this account. It learns only how many.
    pub(super) fn view(self, songs: &[Uuid], hidden: usize) -> Value {
        let mut added = self.added.0;
        added.retain(|song, _| songs.contains(song));
        json!({
            "owner": {"id": self.owner, "name": self.owner_name},
            "mine": self.mine,
            "may_change": self.may_change,
            "people": self.people,
            "hidden": hidden,
            "added": added,
        })
    }
}

/// None for a playlist that only its owner has.
pub(super) async fn shared(
    conn: &mut PgConnection,
    user: Uuid,
    list: Uuid,
) -> sqlx::Result<Option<Shared>> {
    sqlx::query_as(
        "SELECT o.id AS owner,o.username AS owner_name,o.id=$2 AS mine,
            (o.id=$2 OR coalesce(own.may_change,false)) AS may_change,
            (SELECT count(*) FROM list_members WHERE list_id=l.id) AS people,
            coalesce((SELECT jsonb_object_agg(d.entity_id,a.username) FROM list_additions d
                      JOIN accounts a ON a.id=d.account_id WHERE d.list_id=l.id),'{}') AS added
         FROM lists l JOIN accounts o ON o.id=l.account_id
         LEFT JOIN list_members own ON own.list_id=l.id AND own.account_id=$2
         WHERE l.id=$1 AND EXISTS (SELECT FROM list_members WHERE list_id=l.id)",
    )
    .bind(list)
    .bind(user)
    .fetch_optional(conn)
    .await
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "SharedPlaylistPath")]
struct ListPath {
    /// The playlist ID, `playlist-<uuid>` or the bare UUID.
    id: String,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "PlaylistPersonPath")]
struct PersonPath {
    /// The playlist ID, `playlist-<uuid>` or the bare UUID.
    id: String,
    account: Uuid,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "PlaylistPerson")]
struct Person {
    id: Uuid,
    name: String,
    /// False for who only listens.
    may_change: bool,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "PlaylistPeople")]
struct People {
    owner: Person,
    /// The account that asks is the owner, who alone adds and removes people.
    mine: bool,
    /// The others who have the playlist, at most 50.
    people: Vec<Person>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "SetPlaylistPerson")]
struct SetPerson {
    may_change: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "FindPlaylistPeople")]
struct Search {
    /// A part of the name.
    #[serde(default)]
    q: String,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "FoundPlaylistPeople")]
struct Found {
    /// At most 50, by name. More letters find the rest.
    people: Vec<FoundPerson>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "FoundPlaylistPerson")]
struct FoundPerson {
    id: Uuid,
    name: String,
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/playlists/{id}/people",
            get_with(list, |op| {
                protected(op)
                    .id("playlistPeople")
                    .tag("Library")
                    .summary("List who has a playlist")
                    .response::<200, Json<People>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/playlists/{id}/people/found",
            get_with(find, |op| {
                protected(op)
                    .id("findPlaylistPeople")
                    .tag("Library")
                    .summary("Find accounts that the owner can add to a playlist")
                    .response::<200, Json<Found>>()
                    .response::<403, Json<Problem>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/playlists/{id}/people/{account}",
            put_with(set, |op| {
                protected(op)
                    .id("setPlaylistPerson")
                    .tag("Library")
                    .summary("Add an account to a playlist, or set what it may do")
                    .response::<200, Json<People>>()
                    .response::<403, Json<Problem>>()
                    .response::<404, Json<Problem>>()
                    .response::<409, Json<Problem>>()
            })
            .delete_with(remove, |op| {
                protected(op)
                    .id("removePlaylistPerson")
                    .tag("Library")
                    .summary("Take an account off a playlist, or leave it")
                    .response::<204, ()>()
                    .response::<403, Json<Problem>>()
                    .response::<404, Json<Problem>>()
            }),
        )
}

fn list_id(key: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(key.strip_prefix("playlist-").unwrap_or(key)).map_err(|_| hidden())
}

async fn read(conn: &mut PgConnection, user: Uuid, list: Uuid) -> Result<People, ApiError> {
    let owner: Person = sqlx::query_as(concat!(
        "SELECT o.id,o.username AS name,true AS may_change
         FROM lists l JOIN accounts o ON o.id=l.account_id
         WHERE l.id=$1 AND l.type='playlist' AND ",
        crate::rights::list_open!("$2")
    ))
    .bind(list)
    .bind(user)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(hidden)?;
    let people = sqlx::query_as(
        "SELECT a.id,a.username AS name,m.may_change FROM list_members m
         JOIN accounts a ON a.id=m.account_id WHERE m.list_id=$1 ORDER BY lower(a.username),a.id",
    )
    .bind(list)
    .fetch_all(conn)
    .await?;
    Ok(People {
        mine: owner.id == user,
        owner,
        people,
    })
}

fn owned(people: &People) -> Result<(), ApiError> {
    if !people.mine {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "playlist_not_yours"));
    }
    Ok(())
}

async fn list(
    session: Session,
    State(pool): State<PgPool>,
    Path(ListPath { id }): Path<ListPath>,
) -> Result<Json<People>, ApiError> {
    let mut conn = pool.acquire().await?;
    Ok(Json(read(&mut conn, session.user, list_id(&id)?).await?))
}

async fn find(
    session: Session,
    State(pool): State<PgPool>,
    Path(ListPath { id }): Path<ListPath>,
    Query(search): Query<Search>,
) -> Result<Json<Found>, ApiError> {
    let list = list_id(&id)?;
    let mut conn = pool.acquire().await?;
    owned(&read(&mut conn, session.user, list).await?)?;
    let people = sqlx::query_as(
        "SELECT a.id,a.username AS name FROM accounts a
         WHERE NOT a.disabled AND a.room_invitations AND a.id<>$1
           AND NOT EXISTS (SELECT FROM list_members m WHERE m.list_id=$2 AND m.account_id=a.id)
           AND position(lower($3) IN lower(a.username))>0
         ORDER BY lower(a.username),a.id LIMIT $4",
    )
    .bind(session.user)
    .bind(list)
    .bind(search.q.trim())
    .bind(MOST)
    .fetch_all(&mut *conn)
    .await?;
    Ok(Json(Found { people }))
}

async fn set(
    session: Session,
    State(pool): State<PgPool>,
    Path(PersonPath { id, account }): Path<PersonPath>,
    Json(input): Json<SetPerson>,
) -> Result<Json<People>, ApiError> {
    let list = list_id(&id)?;
    let user = session.user;
    let mut tx = read_committed(&pool).await?;
    lock(&mut tx, user, Some(list)).await?;
    let before = read(&mut tx, user, list).await?;
    owned(&before)?;
    let there = before.people.iter().find(|person| person.id == account);
    if there.is_some_and(|person| person.may_change == input.may_change) {
        return Ok(Json(before));
    }
    if there.is_none() && before.people.len() as i64 >= MOST {
        return Err(ApiError::new(StatusCode::CONFLICT, "playlist_full"));
    }
    // Who takes no invitations is not added. Who has it already can be changed.
    let saved = sqlx::query(
        "INSERT INTO list_members (list_id,account_id,may_change)
         SELECT $1,a.id,$3 FROM accounts a WHERE a.id=$2 AND a.id<>$4 AND NOT a.disabled
           AND (a.room_invitations OR $5)
         ON CONFLICT (list_id,account_id) DO UPDATE SET may_change=excluded.may_change",
    )
    .bind(list)
    .bind(account)
    .bind(input.may_change)
    .bind(user)
    .bind(there.is_some())
    .execute(&mut *tx)
    .await?;
    if saved.rows_affected() == 0 {
        return Err(hidden());
    }
    tell(&mut tx, user, list).await?;
    bump_revision(&mut tx, user, Section::Playlists).await?;
    let after = read(&mut tx, user, list).await?;
    tx.commit().await?;
    Ok(Json(after))
}

async fn remove(
    session: Session,
    State(pool): State<PgPool>,
    Path(PersonPath { id, account }): Path<PersonPath>,
) -> Result<StatusCode, ApiError> {
    let list = list_id(&id)?;
    let user = session.user;
    let mut tx = read_committed(&pool).await?;
    lock(&mut tx, user, Some(list)).await?;
    let before = read(&mut tx, user, list).await?;
    if account != user {
        owned(&before)?;
    }
    tell(&mut tx, user, list).await?;
    if !leave(&mut tx, account, list).await? {
        return Err(hidden());
    }
    bump_revision(&mut tx, user, Section::Playlists).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
