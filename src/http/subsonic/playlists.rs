//! The playlists of an account. Only the account itself sees them.

use sqlx::PgPool;
use uuid::Uuid;

use super::{
    answer::{Answer, Node, Refusal},
    params::Params,
    session::Caller,
    songs,
};
use crate::http::profile::{self, PlaylistEdit};

/// The most songs that a playlist of Heya holds.
const MOST: usize = 500;

#[derive(sqlx::FromRow)]
struct Playlist {
    id: Uuid,
    name: String,
    description: Option<String>,
    /// Rules pick its songs.
    smart: bool,
    created_at: crate::Timestamp,
    updated_at: crate::Timestamp,
}

impl Playlist {
    fn node(self, caller: &Caller, songs: &Songs) -> Node {
        Node::new()
            .set("id", self.id)
            .set("name", self.name)
            .maybe("comment", self.description)
            .set("owner", caller.name.as_str())
            .set("public", false)
            .set("readonly", self.smart)
            .set("songCount", songs.count)
            .set("duration", (songs.duration_ms + 500) / 1000)
            .set("created", self.created_at)
            .set("changed", self.updated_at)
            .maybe("coverArt", songs.first_album)
    }
}

async fn find(pool: &PgPool, caller: &Caller, only: Option<Uuid>) -> sqlx::Result<Vec<Playlist>> {
    sqlx::query_as(
        "SELECT id,coalesce(name,'') AS name,description,rules IS NOT NULL AS smart,updated_at,
            coalesce(uuid_extract_timestamp(id),updated_at) AS created_at
         FROM lists WHERE account_id=$1 AND type='playlist' AND ($2::uuid IS NULL OR id=$2)
         ORDER BY pin_position NULLS LAST,lower(name),id",
    )
    .bind(caller.rights.account)
    .bind(only)
    .fetch_all(pool)
    .await
}

/// The songs of a playlist that the account can open, in order.
async fn songs_of(pool: &PgPool, caller: &Caller, list: &Playlist) -> Answer<Vec<Uuid>> {
    if list.smart {
        return Ok(caller.heya().smart_songs(pool, list.id).await?);
    }
    let ids = sqlx::query_scalar(
        "SELECT i.entity_id FROM list_items i JOIN entities e ON e.id=i.entity_id
         WHERE i.list_id=$1 AND e.kind='track' AND e.available AND e.library_id=ANY($2)
         ORDER BY i.position",
    )
    .bind(list.id)
    .bind(&caller.rights.libraries)
    .fetch_all(pool)
    .await?;
    Ok(ids)
}

#[derive(sqlx::FromRow)]
struct Songs {
    count: i64,
    duration_ms: i64,
    first_album: Option<Uuid>,
}

async fn sum(pool: &PgPool, caller: &Caller, songs: &[Uuid]) -> sqlx::Result<Songs> {
    sqlx::query_as(
        "SELECT count(*) AS count,coalesce(sum(e.duration_ms),0)::bigint AS duration_ms,
            (array_agg(e.parent_id ORDER BY w.place))[1] AS first_album
         FROM unnest($1::uuid[]) WITH ORDINALITY w(id,place) JOIN entities e ON e.id=w.id
         WHERE e.kind='track' AND e.available AND e.library_id=ANY($2)",
    )
    .bind(songs)
    .bind(&caller.rights.libraries)
    .fetch_one(pool)
    .await
}

pub(super) async fn all(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Node> {
    if params
        .get("username")
        .is_some_and(|name| name != caller.name)
    {
        return Err(Refusal::Forbidden(
            "Only the account itself sees its playlists.",
        ));
    }
    let mut found = Vec::new();
    for list in find(pool, caller, None).await? {
        let songs = songs_of(pool, caller, &list).await?;
        let songs = sum(pool, caller, &songs).await?;
        found.push(list.node(caller, &songs));
    }
    Ok(Node::new().one("playlists", Node::new().many("playlist", found)))
}

async fn owned(pool: &PgPool, caller: &Caller, id: Uuid) -> Answer<Playlist> {
    let found = find(pool, caller, Some(id)).await?.pop();
    found.ok_or(Refusal::Missing)
}

async fn show(pool: &PgPool, caller: &Caller, id: Uuid) -> Answer<Node> {
    let list = owned(pool, caller, id).await?;
    let ids = songs_of(pool, caller, &list).await?;
    let total = sum(pool, caller, &ids).await?;
    let entries = songs::songs(pool, caller, &ids).await?;
    let node = list.node(caller, &total).many("entry", entries);
    Ok(Node::new().one("playlist", node))
}

pub(super) async fn one(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Node> {
    show(pool, caller, params.id("id")?).await
}

fn within(songs: &[Uuid]) -> Answer<()> {
    if songs.len() > MOST {
        return Err(Refusal::Invalid("A playlist holds at most 500 songs."));
    }
    Ok(())
}

async fn edit(pool: &PgPool, caller: &Caller, list: &Playlist, edit: PlaylistEdit) -> Answer<()> {
    if list.smart && (edit.clear || !edit.remove.is_empty() || !edit.add.is_empty()) {
        return Err(Refusal::Forbidden("Rules pick the songs of this playlist."));
    }
    profile::edit_playlist(pool, caller.rights.account, list.id, edit).await?;
    Ok(())
}

/// Make a playlist, or give one other songs. A song stands in it once.
pub(super) async fn create(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Node> {
    let songs = params.ids("songId")?;
    within(&songs)?;
    let name = params.get("name").map(str::to_owned);
    if params.get("playlistId").is_some() {
        let list = owned(pool, caller, params.id("playlistId")?).await?;
        let change = PlaylistEdit {
            name,
            // Without songs an app only wants another name.
            clear: !songs.is_empty(),
            add: songs,
            ..PlaylistEdit::default()
        };
        edit(pool, caller, &list, change).await?;
        return show(pool, caller, list.id).await;
    }
    let name = name.ok_or(Refusal::Lacking("name"))?;
    let id = Uuid::now_v7();
    profile::create_playlist(pool, caller.rights.account, id, name, &songs).await?;
    show(pool, caller, id).await
}

pub(super) async fn update(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Node> {
    let list = owned(pool, caller, params.id("playlistId")?).await?;
    if params.flag("public", false) {
        return Err(Refusal::Forbidden("Heya shares no playlists."));
    }
    let add = params.ids("songIdToAdd")?;
    within(&add)?;
    let places = params
        .all("songIndexToRemove")
        .map(|place| place.parse::<usize>().ok())
        .collect::<Option<Vec<usize>>>()
        .ok_or(Refusal::Invalid("A number is not valid."))?;
    let mut remove = Vec::new();
    if !places.is_empty() {
        // The app counts the songs that it got.
        let songs = songs_of(pool, caller, &list).await?;
        for place in places {
            remove.push(*songs.get(place).ok_or(Refusal::Missing)?);
        }
    }
    let change = PlaylistEdit {
        name: params.get("name").map(str::to_owned),
        // An empty comment clears it.
        description: params.all("comment").next().map(str::to_owned),
        clear: false,
        remove,
        add,
    };
    edit(pool, caller, &list, change).await?;
    Ok(Node::new())
}

pub(super) async fn delete(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Node> {
    let id = params.id("id")?;
    profile::delete_playlist(pool, caller.rights.account, id).await?;
    Ok(Node::new())
}
