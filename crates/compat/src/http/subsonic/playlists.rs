//! The playlists of an account: its own, and those of others that it was added to.

use sqlx::PgPool;
use uuid::Uuid;

use super::{
    answer::{Answer, Node, Refusal},
    params::Params,
    session::Caller,
    songs,
};
use crate::http::{
    apps::playlists::{MOST, Playlist, Songs, find, songs_of, sum},
    profile::{self, PlaylistEdit},
};

trait PlaylistNode {
    fn node(self, songs: &Songs) -> Node;
}
impl PlaylistNode for Playlist {
    fn node(self, songs: &Songs) -> Node {
        Node::new()
            .set("id", self.id)
            .set("name", self.name)
            .maybe("comment", self.description)
            .set("owner", self.owner_name)
            .set("public", false)
            .set("readonly", self.smart || !self.may_change)
            .set("songCount", songs.count)
            .set("duration", (songs.duration_ms + 500) / 1000)
            .set("created", self.created_at)
            .set("changed", self.updated_at)
            .maybe("coverArt", songs.first_album)
    }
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
    for list in find(pool, &caller.heya(), None).await? {
        let songs = songs_of(pool, &caller.heya(), &list).await?;
        let songs = sum(pool, &caller.heya(), &songs).await?;
        found.push(list.node(&songs));
    }
    Ok(Node::new().one("playlists", Node::new().many("playlist", found)))
}

async fn owned(pool: &PgPool, caller: &Caller, id: Uuid) -> Answer<Playlist> {
    let found = find(pool, &caller.heya(), Some(id)).await?.pop();
    found.ok_or(Refusal::Missing)
}

async fn show(pool: &PgPool, caller: &Caller, id: Uuid) -> Answer<Node> {
    let list = owned(pool, caller, id).await?;
    let ids = songs_of(pool, &caller.heya(), &list).await?;
    let total = sum(pool, &caller.heya(), &ids).await?;
    let entries = songs::songs(pool, caller, &ids).await?;
    let node = list.node(&total).many("entry", entries);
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
    if !list.may_change {
        return Err(Refusal::Forbidden("Its owner lets you listen only."));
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
        return Err(Refusal::Forbidden(
            "A playlist is shared in Heya, with single accounts.",
        ));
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
        let songs = songs_of(pool, &caller.heya(), &list).await?;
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
