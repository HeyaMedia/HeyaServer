//! The playlists of an account, its own and those that it was added to. A song
//! stands in one once, so the ID of an entry is that of its song.

use axum::{Json, body::Bytes, extract::State, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    address,
    answer::{Answer, Refusal, id, time},
    item::{self, Item, json, picture_tag, ticks},
    lists::{Names, exists, named, parts, window},
    music,
    params::Params,
    session::Caller,
};
use crate::http::{
    apps::{
        music::songs_of,
        playlists::{self, MOST, Playlist},
    },
    client,
    profile::{self, PlaylistEdit},
};

pub(super) async fn find(pool: &PgPool, caller: &Caller, own: Uuid) -> Answer<Option<Playlist>> {
    Ok(playlists::find(pool, &caller.heya(), Some(own))
        .await?
        .pop())
}

async fn owned(pool: &PgPool, caller: &Caller, names: &Names) -> Answer<Playlist> {
    let own = named(names, "item")?;
    find(pool, caller, own).await?.ok_or(Refusal::Missing)
}

/// The album whose cover a playlist shows.
pub(super) async fn cover(pool: &PgPool, caller: &Caller, own: Uuid) -> Answer<Option<Uuid>> {
    let Some(list) = find(pool, caller, own).await? else {
        return Ok(None);
    };
    let session = caller.heya();
    let songs = playlists::songs_of(pool, &session, &list).await?;
    Ok(playlists::sum(pool, &session, &songs).await?.first_album)
}

pub(super) async fn item(pool: &PgPool, caller: &Caller, list: Playlist) -> Answer<Item> {
    let session = caller.heya();
    let songs = playlists::songs_of(pool, &session, &list).await?;
    let sum = playlists::sum(pool, &session, &songs).await?;
    let mut item = item::plain("Playlist", id(list.id), list.name)?;
    item.sort_name = Some(item.name.to_lowercase());
    item.is_folder = true;
    item.media_type = "Audio";
    item.overview = list.description;
    item.date_created = Some(time(list.created_at));
    item.child_count = Some(sum.count);
    item.run_time_ticks = Some(ticks(sum.duration_ms));
    if let Some(album) = sum.first_album {
        let codes = address::Pictures::of(caller.session)?;
        let found = client::artwork_of(pool, caller.rights.account, &[album]).await?;
        // The tag opens the picture of the playlist, not that of the album.
        let tag = found
            .get(&album)
            .and_then(|roles| picture_tag(&codes, list.id, roles, "cover"));
        item.image_tags.extend(tag.map(|tag| ("Primary", tag)));
    }
    Ok(item)
}

/// The playlists of the account in Heya's order.
pub(super) async fn all(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Json<Value>> {
    let (start, limit) = window(params)?;
    let mut lists = playlists::find(pool, &caller.heya(), None).await?;
    if let Some(text) = params.get("searchterm").map(str::to_lowercase) {
        lists.retain(|list| list.name.to_lowercase().contains(&text));
    }
    // Heya has no thumbs for playlists, so none is a favourite.
    if params.is("isfavorite") {
        lists.clear();
    }
    if params
        .list("sortby")
        .next()
        .is_some_and(|by| by.eq_ignore_ascii_case("datecreated"))
    {
        lists.sort_by_key(|list| list.created_at);
    }
    if params
        .get("sortorder")
        .is_some_and(|order| order.to_ascii_lowercase().starts_with("desc"))
    {
        lists.reverse();
    }
    let total = lists.len() as i64;
    let mut items = Vec::new();
    for list in lists.into_iter().skip(start as usize).take(limit as usize) {
        items.push(item(pool, caller, list).await?);
    }
    json(&item::Page {
        items,
        total_record_count: total,
        start_index: start,
    })
}

/// The songs of a playlist in its order.
pub(super) async fn inside(
    pool: &PgPool,
    caller: &Caller,
    list: &Playlist,
    params: &Params,
) -> Answer<Json<Value>> {
    let (start, limit) = window(params)?;
    let songs = playlists::songs_of(pool, &caller.heya(), list).await?;
    let total = songs.len() as i64;
    let songs: Vec<Uuid> = songs
        .into_iter()
        .skip(start as usize)
        .take(limit as usize)
        .collect();
    let mut items = item::read(pool, caller, &songs, parts(params)).await?;
    for item in &mut items {
        item.playlist_item_id = Some(item.id.clone());
    }
    json(&item::Page {
        items,
        total_record_count: total,
        start_index: start,
    })
}

pub(super) async fn songs(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
    params: Params,
) -> Answer<Json<Value>> {
    let list = owned(&pool, &caller, &names).await?;
    inside(&pool, &caller, &list, &params).await
}

/// A playlist and its songs. With whom it is shared stands only in Heya.
pub(super) async fn one(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    let list = owned(&pool, &caller, &names).await?;
    let songs = playlists::songs_of(&pool, &caller.heya(), &list).await?;
    let songs: Vec<String> = songs.into_iter().map(id).collect();
    Ok(Json(
        json!({"OpenAccess": false, "Shares": [], "ItemIds": songs}),
    ))
}

fn owner(caller: &Caller, list: &Playlist) -> Value {
    json!({"UserId": id(caller.rights.account), "CanEdit": !list.smart && list.may_change})
}

pub(super) async fn users(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    let list = owned(&pool, &caller, &names).await?;
    Ok(Json(json!([owner(&caller, &list)])))
}

pub(super) async fn user(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    let list = owned(&pool, &caller, &names).await?;
    caller.is(Some(named(&names, "user")?))?;
    Ok(Json(owner(&caller, &list)))
}

/// The songs behind these IDs. An app can add an album or an artist at once.
async fn expand(pool: &PgPool, caller: &Caller, ids: Vec<Uuid>) -> Answer<Vec<Uuid>> {
    let mut songs = Vec::new();
    for own in ids {
        let albums = match music::kind_of(pool, caller, own).await? {
            Some("track") => {
                songs.push(own);
                continue;
            }
            Some("album") => vec![own],
            Some(_) => crate::http::apps::music::albums_of(pool, &caller.rights, own).await?,
            None => return Err(Refusal::Missing),
        };
        for album in albums {
            songs.extend(songs_of(pool, album).await?);
        }
        if songs.len() > MOST {
            break;
        }
    }
    let mut known = std::collections::HashSet::new();
    songs.retain(|song| known.insert(*song));
    // Heya's playlists hold no more.
    if songs.len() > MOST {
        return Err(Refusal::Invalid("ids"));
    }
    Ok(songs)
}

/// The IDs in a body, or in an address as older apps send them.
fn ids(body: &[u8], query: &Params) -> Answer<Option<Vec<Uuid>>> {
    if let Value::Array(ids) = Params::nested(body, "ids") {
        return ids
            .iter()
            .map(|one| Uuid::parse_str(one.as_str()?).ok())
            .collect::<Option<Vec<Uuid>>>()
            .map(Some)
            .ok_or(Refusal::Invalid("ids"));
    }
    let ids: Vec<Uuid> = query.ids("ids").collect::<Answer<_>>()?;
    Ok(Some(ids).filter(|ids| !ids.is_empty()))
}

/// No playlist of Heya is open to all, and an app must not believe so.
fn private(said: &Params) -> Answer<()> {
    if said.is("ispublic") {
        return Err(Refusal::Unsupported);
    }
    Ok(())
}

pub(super) async fn create(
    caller: Caller,
    State(pool): State<PgPool>,
    query: Params,
    body: Bytes,
) -> Answer<Json<Value>> {
    let songs = ids(&body, &query)?.unwrap_or_default();
    let said = Params::body(&body)?.or(query);
    caller.is(said.id("userid")?)?;
    let name = said.get("name").ok_or(Refusal::Invalid("name"))?.to_owned();
    let songs = expand(&pool, &caller, songs).await?;
    let own = Uuid::now_v7();
    profile::create_playlist(&pool, caller.rights.account, own, name, &songs).await?;
    Ok(Json(json!({"Id": id(own)})))
}

async fn edit(pool: &PgPool, caller: &Caller, list: &Playlist, edit: PlaylistEdit) -> Answer<()> {
    let songs = edit.clear || !edit.remove.is_empty() || !edit.add.is_empty();
    // Rules pick the songs of a smart one.
    if !list.may_change || list.smart && songs {
        return Err(Refusal::Forbidden);
    }
    // The songs that the account cannot open now would be lost.
    if edit.clear {
        let open = playlists::songs_of(pool, &caller.heya(), list).await?;
        let all: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM list_items WHERE origin='saved' AND list_id=$1",
        )
        .bind(list.id)
        .fetch_one(pool)
        .await?;
        if all != open.len() as i64 {
            return Err(Refusal::Unsupported);
        }
    }
    Ok(profile::edit_playlist(pool, caller.rights.account, list.id, edit).await?)
}

/// Another name, or all songs anew in the order of the app.
pub(super) async fn change(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
    query: Params,
    body: Bytes,
) -> Answer<StatusCode> {
    let list = owned(&pool, &caller, &names).await?;
    let songs = match ids(&body, &query)? {
        Some(ids) => Some(expand(&pool, &caller, ids).await?),
        None => None,
    };
    let said = Params::body(&body)?.or(query);
    private(&said)?;
    let change = PlaylistEdit {
        name: said.get("name").map(str::to_owned),
        clear: songs.is_some(),
        add: songs.unwrap_or_default(),
        ..Default::default()
    };
    edit(&pool, &caller, &list, change).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn add(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
    query: Params,
    body: Bytes,
) -> Answer<StatusCode> {
    let list = owned(&pool, &caller, &names).await?;
    let add = ids(&body, &query)?.unwrap_or_default();
    let change = PlaylistEdit {
        add: expand(&pool, &caller, add).await?,
        ..Default::default()
    };
    edit(&pool, &caller, &list, change).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn remove(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
    query: Params,
) -> Answer<StatusCode> {
    let list = owned(&pool, &caller, &names).await?;
    let change = PlaylistEdit {
        remove: query.ids("entryids").collect::<Answer<_>>()?,
        ..Default::default()
    };
    edit(&pool, &caller, &list, change).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// A song at another place.
pub(super) async fn shift(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<StatusCode> {
    let list = owned(&pool, &caller, &names).await?;
    let song = named(&names, "entry")?;
    let place: usize = names
        .get("place")
        .and_then(|place| place.parse().ok())
        .ok_or(Refusal::Invalid("newIndex"))?;
    let mut songs = playlists::songs_of(&pool, &caller.heya(), &list).await?;
    let from = songs
        .iter()
        .position(|own| *own == song)
        .ok_or(Refusal::Missing)?;
    songs.remove(from);
    songs.insert(place.min(songs.len()), song);
    let change = PlaylistEdit {
        clear: true,
        add: songs,
        ..Default::default()
    };
    edit(&pool, &caller, &list, change).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// An app can delete a playlist and nothing else.
pub(super) async fn delete(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<StatusCode> {
    let own = named(&names, "item")?;
    if find(&pool, &caller, own).await?.is_some() {
        profile::delete_playlist(&pool, caller.rights.account, own).await?;
        return Ok(StatusCode::NO_CONTENT);
    }
    exists(&pool, &caller, own).await?;
    Err(Refusal::Forbidden)
}
