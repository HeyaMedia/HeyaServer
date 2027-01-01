use serde::Deserialize;
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::http::{client::SongPage, sonic::GuestDj};

use super::{
    ApiError,
    entry::{MusicContinuation, Queue, QueuePurpose, QueueShuffle},
    hidden, invalid,
    lists::{self, Item},
    media::{Media, Reference, Role},
};

pub(super) fn reject_podcasts<'a>(
    refs: impl Iterator<Item = &'a Reference>,
    media: &Media,
) -> Result<(), ApiError> {
    if refs
        .into_iter()
        .any(|reference| media.is_podcast_episode(reference))
    {
        return Err(ApiError::new(
            axum::http::StatusCode::BAD_REQUEST,
            "unsupported_queue_item",
        ));
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Header {
    id: Uuid,
    current_item_id: Option<Uuid>,
    shuffle: bool,
    seed_key: Option<String>,
    queue_purpose: Option<String>,
    queue_shuffle_seed: Option<i64>,
    queue_music_seed_id: Option<Uuid>,
    queue_music_remaining: Option<i32>,
    queue_music_approximate: bool,
    queue_page_view: Option<String>,
    queue_page_library_id: Option<Uuid>,
    queue_page_entity_id: Option<Uuid>,
    queue_page_list_id: Option<Uuid>,
    queue_page_sort: Option<String>,
    queue_page_order: Option<String>,
    queue_page_limit: Option<i32>,
    queue_page_offset: Option<i32>,
    queue_dj: Option<String>,
}

#[derive(Deserialize)]
struct Cursor {
    view: String,
    library_id: Option<Uuid>,
    id: Option<Uuid>,
    list: Option<String>,
    sort: Option<String>,
    order: Option<String>,
    limit: i32,
    offset: i32,
}

pub(super) async fn load(
    conn: &mut PgConnection,
    user: Uuid,
) -> Result<Option<(Uuid, Queue)>, ApiError> {
    let Some(header) = sqlx::query_as::<_, Header>(
        "SELECT id,current_item_id,shuffle,seed_key,queue_purpose,queue_shuffle_seed,queue_music_seed_id,
                queue_music_remaining,queue_music_approximate,queue_page_view,queue_page_library_id,
                queue_page_entity_id,queue_page_list_id,queue_page_sort,queue_page_order,
                queue_page_limit,queue_page_offset,queue_dj
         FROM lists WHERE origin='saved' AND account_id=$1 AND type='queue'",
    ).bind(user).fetch_optional(&mut *conn).await? else { return Ok(None); };
    let items = lists::items(conn, header.id).await?;
    let mut queue = Queue::default();
    let mut original = Vec::new();
    for item in items {
        let chapter = item.chapter();
        if chapter.id().is_some()
            && super::media::chapter_for(conn, item.entity_id, chapter.id()).await? != chapter
        {
            continue;
        }
        let asset = item.asset();
        if item.queue_removed {
            queue.removed.push(asset);
        } else {
            if header.current_item_id == Some(item.id) {
                queue.index = queue.items.len();
            }
            queue.items.push(Reference::canonical(asset));
            if let Some(file) = item.track_file_id {
                queue.files.insert(asset, file);
            }
            if item.queue_dj_added {
                queue.dj_songs.push(asset);
            }
            if let Some(position) = item.original_position {
                original.push((position, asset, item.queue_shuffle_added));
            }
        }
    }
    queue.dj = header
        .queue_dj
        .and_then(|dj| serde_json::from_value(json!(dj)).ok());
    queue.purpose = header.queue_purpose.map(|_| QueuePurpose::AlbumPlayback);
    queue.music = header
        .queue_music_remaining
        .filter(|_| {
            header.seed_key.as_deref() != Some("music_track")
                || header.queue_music_seed_id.is_some()
        })
        .map(|remaining| MusicContinuation {
            seed: header.queue_music_seed_id,
            remaining: remaining as usize,
            approximate: header.queue_music_approximate,
        });
    if header.shuffle {
        original.sort_unstable_by_key(|row| row.0);
        let (added, original): (Vec<_>, Vec<_>) = original.into_iter().partition(|row| row.2);
        queue.shuffle = Some(QueueShuffle {
            seed: header.queue_shuffle_seed.map(|seed| seed as u32),
            original: original.into_iter().map(|row| row.1).collect(),
            added: added.into_iter().map(|row| row.1).collect(),
        });
    }
    let list = if let Some(id) = header.queue_page_list_id {
        match sqlx::query_scalar::<_, String>(concat!(
            "SELECT l.type FROM lists l WHERE l.origin='saved' AND l.id=$2 AND ",
            crate::rights::list_open!("$1")
        ))
        .bind(user)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .as_deref()
        {
            Some("loved") => Some("loved".to_owned()),
            Some("playlist") => Some(format!("playlist-{id}")),
            _ => None,
        }
    } else {
        None
    };
    let scope_lost = match header.seed_key.as_deref() {
        Some("page_library") => header.queue_page_library_id.is_none(),
        Some("page_entity") => header.queue_page_entity_id.is_none(),
        Some("page_library_entity") => {
            header.queue_page_library_id.is_none() || header.queue_page_entity_id.is_none()
        }
        Some("page_library_playlist") => header.queue_page_library_id.is_none(),
        _ => false,
    };
    if let Some(view) = header.queue_page_view
        && !scope_lost
        && (view != "playlist" || list.is_some())
    {
        queue.song_page = serde_json::from_value::<SongPage>(json!({
            "view": view, "group": "songs", "library_id": header.queue_page_library_id,
            "id": header.queue_page_entity_id, "list": list, "sort": header.queue_page_sort,
            "order": header.queue_page_order, "limit": header.queue_page_limit,
            "offset": header.queue_page_offset,
        }))
        .ok()
        .filter(SongPage::valid);
    }
    Ok(Some((header.id, queue)))
}

pub(super) async fn save(
    conn: &mut PgConnection,
    user: Uuid,
    queue: Queue,
) -> Result<bool, ApiError> {
    let old = load(conn, user).await?;
    if old
        .as_ref()
        .is_some_and(|(_, old)| json!(old) == json!(&queue) && old.files == queue.files)
    {
        return Ok(false);
    }
    let mut refs: Vec<_> = queue.items.clone();
    refs.extend(queue.removed.iter().copied().map(Reference::canonical));
    let media = Media::load(conn, user, refs.iter(), true, true).await?;
    reject_podcasts(refs.iter(), &media)?;
    let id = match old.as_ref() {
        Some((id, _)) => *id,
        None => lists::ensure(conn, user, "queue").await?,
    };
    let old_items = lists::items(conn, id).await?;
    let mut rows = Vec::with_capacity(refs.len());
    for (position, reference) in refs.iter().enumerate() {
        let asset = reference.single();
        let resolved = media
            .resolve(reference, Role::Playable)
            .map(|id| (id, asset.filter(|asset| *asset != id)))
            .or_else(|| {
                old_items.iter().find_map(|item| {
                    (Some(item.asset()) == asset).then_some((item.entity_id, item.chapter().id()))
                })
            })
            .ok_or_else(hidden)?;
        let mut item = Item::new(resolved.0, position as i32);
        // Queue playback and audio bookmarks both retain an optional chapter alias.
        item.set_chapter(super::media::chapter_for(conn, resolved.0, resolved.1).await?);
        item.queue_removed = position >= queue.items.len();
        if !item.queue_removed {
            item.track_file_id = asset.and_then(|id| queue.files.get(&id).copied());
            // Moves and selection keep the attribution of a waiting song.
            item.note = old_items
                .iter()
                .find(|before| !before.queue_removed && Some(before.asset()) == asset)
                .and_then(|before| before.note.clone());
        }
        item.queue_dj_added =
            !item.queue_removed && asset.is_some_and(|id| queue.dj_songs.contains(&id));
        if let (false, Some(shuffle), Some(asset)) = (item.queue_removed, &queue.shuffle, asset) {
            if let Some(i) = shuffle.original.iter().position(|&id| id == asset) {
                item.original_position = Some(i as i32);
            } else if let Some(i) = shuffle.added.iter().position(|&id| id == asset) {
                item.original_position = Some((shuffle.original.len() + i) as i32);
                item.queue_shuffle_added = true;
            }
            if rows
                .iter()
                .any(|row: &Item| row.original_position == item.original_position)
            {
                item.original_position = None;
            }
        }
        rows.push(item);
    }
    let cursor = queue
        .song_page
        .as_ref()
        .map(|page| serde_json::from_value::<Cursor>(json!(page)).map_err(|_| invalid()))
        .transpose()?;
    let page_list = if let Some(name) = cursor.as_ref().and_then(|page| page.list.as_deref()) {
        let id = if name == "loved" {
            lists::singleton(conn, user, "loved").await?
        } else if let Some(id) = lists::named_id(name, "playlist") {
            sqlx::query_scalar(concat!(
                "SELECT l.id FROM lists l WHERE l.origin='saved' AND l.id=$2 AND l.type='playlist' AND ",
                crate::rights::list_open!("$1")
            ))
            .bind(user)
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
        } else {
            None
        };
        Some(id.ok_or_else(hidden)?)
    } else {
        None
    };
    if let Some(cursor) = &cursor {
        // A stored cursor must never give access to a scope the caller cannot browse.
        let visible: bool = sqlx::query_scalar(
            "SELECT ($2::uuid IS NULL OR EXISTS (SELECT FROM library_access g JOIN libraries l ON l.id=g.library_id
                       WHERE g.account_id=$1 AND l.id=$2 AND l.removed_at IS NULL))
                 AND ($3::uuid IS NULL OR EXISTS (SELECT FROM entities e JOIN library_access g USING(library_id)
                       JOIN libraries l ON l.id=e.library_id WHERE e.id=$3 AND g.account_id=$1
                       AND e.available AND l.removed_at IS NULL))",
        ).bind(user).bind(cursor.library_id).bind(cursor.id).fetch_one(&mut *conn).await?;
        if !visible {
            return Err(hidden());
        }
    }
    lists::replace(conn, id, &rows).await?;
    let music = queue.music.as_ref();
    // Remember the seed's scope so a deleted optional FK can't broaden a cursor.
    let seed = if let Some(cursor) = &cursor {
        match (
            cursor.library_id.is_some(),
            cursor.id.is_some(),
            page_list.is_some(),
        ) {
            (true, true, _) => Some("page_library_entity"),
            (true, false, true) => Some("page_library_playlist"),
            (true, false, false) => Some("page_library"),
            (false, true, _) => Some("page_entity"),
            _ => None,
        }
    } else if music.is_some_and(|music| music.seed.is_some()) {
        Some("music_track")
    } else {
        None
    };
    sqlx::query(
        "UPDATE lists SET current_item_id=$3, shuffle=$4, queue_purpose=$5, queue_shuffle_seed=$6,
            queue_music_seed_id=$7, queue_music_remaining=$8, queue_music_approximate=$9,
            queue_page_view=$10, queue_page_library_id=$11, queue_page_entity_id=$12, queue_page_list_id=$13,
            queue_page_sort=$14, queue_page_order=$15, queue_page_limit=$16, queue_page_offset=$17,
            seed_key=$18, queue_dj=$19 WHERE origin='saved' AND account_id=$1 AND id=$2 AND type='queue'",
    ).bind(user).bind(id).bind(rows.get(queue.index).filter(|r| !r.queue_removed).map(|r| r.id))
        .bind(queue.shuffle.is_some()).bind(queue.purpose.map(|_| "album_playback"))
        .bind(queue.shuffle.and_then(|shuffle| shuffle.seed).map(i64::from))
        .bind(music.and_then(|m| m.seed)).bind(music.map(|m| m.remaining as i32))
        .bind(music.is_some_and(|m| m.approximate))
        .bind(cursor.as_ref().map(|c| &c.view)).bind(cursor.as_ref().and_then(|c| c.library_id))
        .bind(cursor.as_ref().and_then(|c| c.id)).bind(page_list)
        .bind(cursor.as_ref().and_then(|c| c.sort.as_deref())).bind(cursor.as_ref().and_then(|c| c.order.as_deref()))
        .bind(cursor.as_ref().map(|c| c.limit)).bind(cursor.as_ref().map(|c| c.offset)).bind(seed)
        .bind(queue.dj.map(GuestDj::name))
        .execute(conn).await?;
    Ok(true)
}
