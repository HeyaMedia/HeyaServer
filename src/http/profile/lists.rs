use std::collections::{BTreeMap, HashSet};

use sqlx::{PgConnection, QueryBuilder, types::Json};
use uuid::Uuid;

use super::{
    ApiError, Page, conflict,
    entry::{AudioBookmark, BookBookmark, Entry, NamedList, Playlist, Section},
    hidden, invalid,
    media::{Chapter, Media, Reference, Role},
    queue, sharing,
};
use crate::http::client::SmartRules;

#[derive(sqlx::FromRow)]
pub(super) struct Item {
    pub(super) id: Uuid,
    pub(super) entity_id: Uuid,
    pub(super) position: i32,
    pub(super) original_position: Option<i32>,
    pub(super) offset_ms: Option<i64>,
    pub(super) note: Option<String>,
    pub(super) bookmark_page: Option<f64>,
    pub(super) bookmark_chapter_id: Option<Uuid>,
    /// An audiobook chapter that is a whole file.
    pub(super) bookmark_file_id: Option<Uuid>,
    /// The file the listener chose for a queued track. It shares the
    /// `bookmark_file_id` column, and the kind of the entity tells them apart.
    pub(super) track_file_id: Option<Uuid>,
    pub(super) queue_removed: bool,
    pub(super) queue_shuffle_added: bool,
    pub(super) queue_dj_added: bool,
}

impl Item {
    pub(super) fn new(entity_id: Uuid, position: i32) -> Self {
        Self {
            id: Uuid::now_v7(),
            entity_id,
            position,
            original_position: None,
            offset_ms: None,
            note: None,
            bookmark_page: None,
            bookmark_chapter_id: None,
            bookmark_file_id: None,
            track_file_id: None,
            queue_removed: false,
            queue_shuffle_added: false,
            queue_dj_added: false,
        }
    }

    pub(super) fn chapter(&self) -> Chapter {
        Chapter {
            segment: self.bookmark_chapter_id,
            file: self.bookmark_file_id,
        }
    }

    pub(super) fn set_chapter(&mut self, chapter: Chapter) {
        self.bookmark_chapter_id = chapter.segment;
        self.bookmark_file_id = chapter.file;
    }

    /// The chapter or the title that the item plays.
    pub(super) fn asset(&self) -> Uuid {
        self.chapter().id().unwrap_or(self.entity_id)
    }
}

/// The list behind a public ID: `playlist-<uuid>`, `list-<uuid>`, or the bare UUID.
pub fn named_id(key: &str, kind: &str) -> Option<Uuid> {
    let raw = key
        .strip_prefix(kind)
        .and_then(|s| s.strip_prefix('-'))
        .unwrap_or(key);
    Uuid::parse_str(raw).ok()
}

#[cfg(test)]
#[test]
fn public_ids_name_their_list() {
    let id = Uuid::now_v7();
    assert_eq!(named_id(&format!("playlist-{id}"), "playlist"), Some(id));
    assert_eq!(named_id(&id.to_string(), "playlist"), Some(id));
    assert_eq!(named_id(&format!("list-{id}"), "playlist"), None);
    assert_eq!(named_id("loved", "playlist"), None);
}

pub(super) fn named_kind(section: Section) -> &'static str {
    match section {
        Section::Playlists => "playlist",
        Section::Lists => "list",
        _ => unreachable!("named lists and playlists"),
    }
}

/// What `items` and `singleton_items` read of an item.
macro_rules! item_rows {
    ($list:literal) => {
        concat!(
            "SELECT i.id,i.entity_id,i.position,i.original_position,i.offset_ms,i.note,i.bookmark_page,
                i.bookmark_chapter_id,i.queue_removed,i.queue_shuffle_added,i.queue_dj_added,
                CASE WHEN e.kind<>'track' THEN i.bookmark_file_id END AS bookmark_file_id,
                CASE WHEN e.kind='track' THEN i.bookmark_file_id END AS track_file_id
         FROM list_items i JOIN entities e ON e.id=i.entity_id WHERE i.origin='saved' AND i.list_id=",
            $list,
            " ORDER BY i.position"
        )
    };
}

pub(super) async fn items(conn: &mut PgConnection, list: Uuid) -> sqlx::Result<Vec<Item>> {
    sqlx::query_as(item_rows!("$1"))
        .bind(list)
        .fetch_all(conn)
        .await
}

/// The items of the account's list of this kind. None without the list.
async fn singleton_items(
    conn: &mut PgConnection,
    user: Uuid,
    kind: &str,
) -> sqlx::Result<Vec<Item>> {
    sqlx::query_as(item_rows!(
        "(SELECT id FROM lists WHERE origin='saved' AND account_id=$1 AND type=$2 ORDER BY id LIMIT 1)"
    ))
    .bind(user)
    .bind(kind)
    .fetch_all(conn)
    .await
}

pub(super) async fn singleton(
    conn: &mut PgConnection,
    user: Uuid,
    kind: &str,
) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar("SELECT id FROM lists WHERE origin='saved' AND account_id=$1 AND type=$2 ORDER BY id LIMIT 1")
        .bind(user)
        .bind(kind)
        .fetch_optional(conn)
        .await
}

// Profile writes serialize on the accounts row before creating any singleton.
pub(super) async fn ensure(conn: &mut PgConnection, user: Uuid, kind: &str) -> sqlx::Result<Uuid> {
    if let Some(id) = singleton(conn, user, kind).await? {
        return Ok(id);
    }
    sqlx::query_scalar("INSERT INTO lists(origin,id,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,account_id,type) VALUES ('saved',uuidv7(),false,'off',false,now(),'{}',false,$1,$2) RETURNING id")
        .bind(user)
        .bind(kind)
        .fetch_one(conn)
        .await
}

/// A queue's time says when its song was last chosen, which its writes are not.
async fn touch(conn: &mut PgConnection, list: Uuid) -> sqlx::Result<()> {
    sqlx::query("UPDATE lists SET updated_at=clock_timestamp() WHERE origin='saved' AND id=$1 AND type<>'queue'")
        .bind(list)
        .execute(conn)
        .await?;
    Ok(())
}

async fn insert(conn: &mut PgConnection, list: Uuid, rows: &[Item]) -> sqlx::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut query = QueryBuilder::new(
        "INSERT INTO list_items (origin,id,list_id,entity_id,position,original_position,offset_ms,note,
            bookmark_page,bookmark_chapter_id,bookmark_file_id,queue_removed,queue_shuffle_added,queue_dj_added) ",
    );
    query.push_values(rows, |mut out, item| {
        out.push("'saved'")
            .push_bind(item.id)
            .push_bind(list)
            .push_bind(item.entity_id)
            .push_bind(item.position)
            .push_bind(item.original_position)
            .push_bind(item.offset_ms)
            .push_bind(item.note.as_deref())
            .push_bind(item.bookmark_page)
            .push_bind(item.bookmark_chapter_id)
            .push_bind(item.bookmark_file_id.or(item.track_file_id))
            .push_bind(item.queue_removed)
            .push_bind(item.queue_shuffle_added)
            .push_bind(item.queue_dj_added);
    });
    query.build().execute(conn).await?;
    Ok(())
}

pub(super) async fn replace(
    conn: &mut PgConnection,
    list: Uuid,
    rows: &[Item],
) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM list_items WHERE origin='saved' AND list_id=$1")
        .bind(list)
        .execute(&mut *conn)
        .await?;
    insert(conn, list, rows).await
}

async fn next_position(conn: &mut PgConnection, list: Uuid) -> sqlx::Result<i32> {
    sqlx::query_scalar(
        "SELECT coalesce(max(position)+1,0) FROM list_items WHERE origin='saved' AND list_id=$1",
    )
    .bind(list)
    .fetch_one(conn)
    .await
}

async fn named_entry(
    conn: &mut PgConnection,
    user: Uuid,
    list: Uuid,
    name: String,
    kind: &str,
) -> Result<Entry, ApiError> {
    let members = items(conn, list)
        .await?
        .into_iter()
        .map(|row| Reference::canonical(row.entity_id))
        .collect();
    type Fields = (
        Option<Json<SmartRules>>,
        Option<i32>,
        Option<String>,
        Option<String>,
        Vec<String>,
        bool,
    );
    let (rules, pinned, cover, description, tags, unlearned): Fields = sqlx::query_as(
        "SELECT coalesce(l.rules||jsonb_build_object('mix',l.mix),l.rules),CASE WHEN l.account_id=$2 THEN l.pin_position ELSE m.pin_position END,
                l.cover,l.description,l.tags,l.unlearned AND l.account_id=$2
             FROM lists l LEFT JOIN list_members m ON m.list_id=l.id AND m.account_id=$2
             WHERE l.origin='saved' AND l.id=$1",
    )
    .bind(list)
    .bind(user)
    .fetch_one(&mut *conn)
    .await?;
    Ok(if kind == "playlist" {
        Entry::Playlist(Playlist {
            name,
            tracks: members,
            rules: rules.map(|rules| rules.0),
            pinned,
            cover: cover.map(|value| crate::http::client::cover_url(list, &value)),
            description,
            tags,
            unlearned,
            shared: sharing::shared(conn, user, list).await?,
        })
    } else {
        Entry::List(NamedList {
            name,
            items: members,
            rules: rules.map(|rules| rules.0),
            pinned,
        })
    })
}

pub(super) async fn entry(
    conn: &mut PgConnection,
    user: Uuid,
    section: Section,
    key: &str,
) -> Result<Option<Entry>, ApiError> {
    match section {
        Section::Queue => Ok(queue::load(conn, user)
            .await?
            .map(|(_, queue)| Entry::Queue(queue))),
        Section::Playlists | Section::Lists => {
            let kind = named_kind(section);
            let Some(id) = named_id(key, kind) else {
                return Ok(None);
            };
            let name: Option<String> = sqlx::query_scalar(concat!(
                "SELECT l.name FROM lists l WHERE l.origin='saved' AND l.id=$2 AND l.type=$3 AND ",
                crate::rights::list_open!("$1")
            ))
            .bind(user)
            .bind(id)
            .bind(kind)
            .fetch_optional(&mut *conn)
            .await?;
            match name {
                Some(name) => Ok(Some(named_entry(conn, user, id, name, kind).await?)),
                None => Ok(None),
            }
        }
        _ => Err(invalid()),
    }
}

async fn save_named(
    conn: &mut PgConnection,
    user: Uuid,
    section: Section,
    key: &str,
    entry: Entry,
) -> Result<bool, ApiError> {
    let kind = named_kind(section);
    let id = named_id(key, kind).ok_or_else(invalid)?;
    let (name, refs, rules, role) = match entry {
        Entry::List(list) => (list.name, list.items, list.rules, Role::Saved),
        Entry::Playlist(list) => (list.name, list.tracks, list.rules, Role::Song),
        _ => return Err(invalid()),
    };
    sharing::may_change(conn, user, id).await?;
    let old: Option<(String, Option<Json<SmartRules>>)> = sqlx::query_as(concat!(
        "SELECT l.name,coalesce(l.rules||jsonb_build_object('mix',l.mix),l.rules) FROM lists l WHERE l.origin='saved' AND l.id=$2 AND l.type=$3 AND ",
        crate::rights::list_open!("$1")
    ))
    .bind(user)
    .bind(id)
    .bind(kind)
    .fetch_optional(&mut *conn)
    .await?;
    let (old_name, old_rules) = old.unzip();
    let old_rules = old_rules.flatten().map(|rules| rules.0);
    // Rules pick the titles of a smart list, so it takes no items.
    if kind == "list" && old_rules.is_some() && !refs.is_empty() {
        return Err(invalid());
    }
    let same_rules = old_rules == rules;
    let rules = rules.map(Json);
    let old_members = if old_name.is_some() {
        items(conn, id).await?
    } else {
        Vec::new()
    };
    let old_ids: HashSet<_> = old_members.iter().map(|row| row.entity_id).collect();
    let media = Media::load(conn, user, refs.iter(), true, false).await?;
    let ids = refs
        .iter()
        .map(|reference| {
            media
                .resolve(reference, role)
                .or_else(|| reference.single().filter(|id| old_ids.contains(id)))
                .ok_or_else(hidden)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let same_members = old_members
        .iter()
        .map(|row| row.entity_id)
        .eq(ids.iter().copied());
    if same_members && same_rules && old_name.as_ref() == Some(&name) {
        return Ok(false);
    }
    if old_name.is_none() {
        let count = sqlx::query("INSERT INTO lists(origin,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,id,account_id,type,name,rules,mix) VALUES ('saved',false,'off',false,now(),'{}',false,$1,$2,$3,$4,$5::jsonb-'mix',$5::jsonb->'mix') ON CONFLICT (id) DO NOTHING")
            .bind(id).bind(user).bind(kind).bind(&name).bind(&rules).execute(&mut *conn).await?.rows_affected();
        if count == 0 {
            return Err(hidden());
        }
    } else {
        sqlx::query("UPDATE lists SET name=$3,rules=$4::jsonb-'mix',mix=$4::jsonb->'mix',updated_at=clock_timestamp() WHERE origin='saved' AND id=$1 AND type=$2")
            .bind(id).bind(kind).bind(&name).bind(&rules).execute(&mut *conn).await?;
    }
    if !same_members {
        if old_name.is_some() {
            sharing::note_additions(conn, user, id, &old_ids, &ids).await?;
        }
        let rows: Vec<_> = ids
            .into_iter()
            .enumerate()
            .map(|(i, entity)| Item::new(entity, i as i32))
            .collect();
        replace(conn, id, &rows).await?;
    }
    if old_name.is_some() {
        sharing::tell(conn, user, id).await?;
    }
    Ok(true)
}

pub(super) async fn flags(
    conn: &mut PgConnection,
    user: Uuid,
    kind: &str,
    ids: &[Uuid],
    add: bool,
) -> Result<bool, ApiError> {
    if ids.is_empty() {
        return Ok(false);
    }
    let Some(list) = (if add {
        Some(ensure(conn, user, kind).await?)
    } else {
        singleton(conn, user, kind).await?
    }) else {
        return Ok(false);
    };
    // Only what left the list is told to the listening services.
    let mut gone = Vec::new();
    let changed = if add {
        let position = next_position(conn, list).await?;
        let old = sqlx::query_scalar::<_, Uuid>(
            "SELECT entity_id FROM list_items WHERE origin='saved' AND list_id=$1 AND entity_id=ANY($2)",
        )
        .bind(list)
        .bind(ids)
        .fetch_all(&mut *conn)
        .await?;
        let mut seen: HashSet<_> = old.into_iter().collect();
        let rows: Vec<_> = ids
            .iter()
            .copied()
            .filter(|&id| seen.insert(id))
            .enumerate()
            .map(|(i, id)| Item::new(id, position + i as i32))
            .collect();
        insert(conn, list, &rows).await?;
        !rows.is_empty()
    } else {
        gone = sqlx::query_scalar(
            "DELETE FROM list_items WHERE origin='saved' AND list_id=$1 AND entity_id=ANY($2) RETURNING entity_id",
        )
        .bind(list)
        .bind(ids)
        .fetch_all(&mut *conn)
        .await?;
        !gone.is_empty()
    };
    if changed {
        touch(conn, list).await?;
        if kind == "loved" {
            let songs = if add { ids } else { &gone };
            crate::scrobble::love(conn, user, songs, add).await?;
        }
    }
    Ok(changed)
}

pub(super) async fn save(
    conn: &mut PgConnection,
    user: Uuid,
    section: Section,
    key: &str,
    entry: Entry,
) -> Result<bool, ApiError> {
    match entry {
        Entry::List(_) | Entry::Playlist(_) => save_named(conn, user, section, key, entry).await,
        Entry::Queue(entry) => queue::save(conn, user, entry).await,
        Entry::Preference(value) => super::preferences::change(conn, user, key, Some(&value)).await,
        Entry::Flag(_, Role::Subscription) => {
            super::podcasts::set_subscription(conn, user, key, true).await
        }
        entry => {
            let media = Media::load(
                conn,
                user,
                entry.references(),
                true,
                section == Section::AudioBookmarks,
            )
            .await?;
            let entity = entry.validate(&media)?.ok_or_else(invalid)?;
            match entry {
                Entry::Flag(_, _) => flags(conn, user, section.list_type(), &[entity], true).await,
                Entry::Reaction(_, rating) => {
                    let (add, remove) = if rating == 1 {
                        ("liked", "disliked")
                    } else {
                        ("disliked", "liked")
                    };
                    let removed = flags(conn, user, remove, &[entity], false).await?;
                    Ok(flags(conn, user, add, &[entity], true).await? || removed)
                }
                Entry::BookBookmarks(_, marks) => book_marks(conn, user, entity, Some(marks)).await,
                Entry::AudioBookmark(mark) => audio_mark(conn, user, entity, mark).await,
                _ => Err(invalid()),
            }
        }
    }
}

async fn book_marks(
    conn: &mut PgConnection,
    user: Uuid,
    entity: Uuid,
    marks: Option<Vec<BookBookmark>>,
) -> Result<bool, ApiError> {
    let Some(list) = (if marks.as_ref().is_some_and(|m| !m.is_empty()) {
        Some(ensure(conn, user, "bookmarks").await?)
    } else {
        singleton(conn, user, "bookmarks").await?
    }) else {
        return Ok(false);
    };
    let marks = marks.unwrap_or_default();
    let old = items(conn, list).await?;
    if old
        .iter()
        .filter(|item| item.entity_id == entity && item.bookmark_page.is_some())
        .map(|item| (item.bookmark_page, item.note.as_deref()))
        .eq(marks
            .iter()
            .map(|mark| (Some(mark.at), Some(mark.label.as_str()))))
    {
        return Ok(false);
    }
    sqlx::query(
        "DELETE FROM list_items WHERE origin='saved' AND list_id=$1 AND entity_id=$2 AND bookmark_page IS NOT NULL",
    )
    .bind(list)
    .bind(entity)
    .execute(&mut *conn)
    .await?;
    let start = next_position(conn, list).await?;
    let rows: Vec<_> = marks
        .into_iter()
        .enumerate()
        .map(|(i, mark)| {
            let mut row = Item::new(entity, start + i as i32);
            row.bookmark_page = Some(mark.at);
            row.note = Some(mark.label);
            row
        })
        .collect();
    insert(conn, list, &rows).await?;
    touch(conn, list).await?;
    Ok(true)
}

async fn audio_mark(
    conn: &mut PgConnection,
    user: Uuid,
    entity: Uuid,
    mark: AudioBookmark,
) -> Result<bool, ApiError> {
    if let Some(item) = mark.item.single()
        && let Some(episode) = super::super::listen::episode_ref(conn, user, item).await?
    {
        return super::podcasts::audio_mark(
            conn,
            user,
            &episode,
            mark.at as i64,
            Some(&mark.title),
        )
        .await;
    }
    let chapter = super::media::chapter_for(conn, entity, mark.item.single()).await?;
    let list = ensure(conn, user, "bookmarks").await?;
    let offset = mark.at as i64;
    let old = items(conn, list).await?;
    if let Some(row) = old.into_iter().find(|row| {
        row.entity_id == entity && row.chapter() == chapter && row.offset_ms == Some(offset)
    }) {
        if row.note.as_deref() == Some(mark.title.as_str()) {
            return Ok(false);
        }
        sqlx::query("UPDATE list_items SET note=$2 WHERE origin='saved' AND id=$1")
            .bind(row.id)
            .bind(mark.title)
            .execute(&mut *conn)
            .await?;
    } else {
        let mut row = Item::new(entity, next_position(conn, list).await?);
        row.set_chapter(chapter);
        row.offset_ms = Some(offset);
        row.note = Some(mark.title);
        insert(conn, list, &[row]).await?;
    }
    touch(conn, list).await?;
    Ok(true)
}

pub(super) async fn remove(
    conn: &mut PgConnection,
    user: Uuid,
    section: Section,
    key: &str,
) -> Result<bool, ApiError> {
    match section {
        Section::Preferences => return super::preferences::change(conn, user, key, None).await,
        Section::Subscriptions => {
            return super::podcasts::set_subscription(conn, user, key, false).await;
        }
        Section::Playlists | Section::Lists | Section::Queue => {
            if let Some(id) = named_id(key, "playlist").filter(|_| section == Section::Playlists) {
                sharing::tell(conn, user, id).await?;
                // Who does not own it only takes it off the own playlists.
                if sharing::leave(conn, user, id).await? {
                    return Ok(true);
                }
            }
            let (kind, id) = if section == Section::Queue {
                ("queue", singleton(conn, user, "queue").await?)
            } else {
                let kind = named_kind(section);
                (kind, named_id(key, kind))
            };
            let changed = sqlx::query(
                "DELETE FROM lists WHERE origin='saved' AND id=$1 AND account_id=$2 AND type=$3",
            )
            .bind(id)
            .bind(user)
            .bind(kind)
            .execute(conn)
            .await?
            .rows_affected();
            return Ok(changed > 0);
        }
        _ => {}
    }
    let (key, offset) = if section == Section::AudioBookmarks {
        let (key, at) = key.split_once('@').ok_or_else(invalid)?;
        (key, Some(at.parse::<i64>().map_err(|_| invalid())?))
    } else {
        (key, None)
    };
    let reference = Reference::parse(key)?;
    if let (Some(offset), Some(id)) = (offset, reference.single())
        && let Some(episode) = super::super::listen::episode_ref(conn, user, id).await?
    {
        return super::podcasts::audio_mark(conn, user, &episode, offset, None).await;
    }
    let role = match section {
        Section::BookBookmarks => Role::Book,
        Section::AudioBookmarks => Role::Playable,
        Section::Saved => Role::Saved,
        _ => section.mark_role().unwrap_or(Role::Song),
    };
    let media = Media::load(conn, user, std::iter::once(&reference), true, false).await?;
    let found = match section {
        Section::Reactions => media.rated(&reference),
        _ => media.resolve(&reference, role),
    };
    let Some(entity) = found else {
        return Ok(false);
    };
    match section {
        Section::Reactions => {
            let liked = flags(conn, user, "liked", &[entity], false).await?;
            Ok(flags(conn, user, "disliked", &[entity], false).await? || liked)
        }
        Section::BookBookmarks => book_marks(conn, user, entity, None).await,
        Section::AudioBookmarks => {
            let Some(list) = singleton(conn, user, "bookmarks").await? else {
                return Ok(false);
            };
            let chapter = super::media::chapter_for(conn, entity, reference.single()).await?;
            let changed = sqlx::query(
                "DELETE FROM list_items WHERE origin='saved' AND list_id=$1 AND entity_id=$2 AND offset_ms=$3
                 AND bookmark_chapter_id IS NOT DISTINCT FROM $4
                 AND bookmark_file_id IS NOT DISTINCT FROM $5",
            )
            .bind(list)
            .bind(entity)
            .bind(offset)
            .bind(chapter.segment)
            .bind(chapter.file)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            if changed > 0 {
                touch(conn, list).await?;
            }
            Ok(changed > 0)
        }
        _ => flags(conn, user, section.list_type(), &[entity], false).await,
    }
}

pub(super) async fn loved_page(
    conn: &mut PgConnection,
    user: Uuid,
    revision: i64,
    after: Option<Uuid>,
    size: i64,
    kind: &str,
) -> Result<Page, ApiError> {
    let (mut order, count, found): (Vec<Uuid>, i64, bool) = sqlx::query_as(concat!(
        "WITH visible AS MATERIALIZED (
            SELECT i.entity_id, i.position FROM lists l JOIN list_items i ON i.origin='saved' AND i.list_id=l.id
            JOIN entities e ON e.id=i.entity_id AND e.kind=$4 AND e.available
            JOIN libraries r ON r.id=e.library_id AND r.removed_at IS NULL
            JOIN library_access a ON a.account_id=l.account_id AND a.library_id=r.id
            WHERE l.origin='saved' AND l.account_id=$1 AND l.type='loved'",
        crate::rights::age_open!("e", "$1"),
        "), anchor AS (SELECT position FROM visible WHERE entity_id=$2)
         SELECT ARRAY(SELECT entity_id FROM visible
            WHERE $2::uuid IS NULL OR position<(SELECT position FROM anchor)
            ORDER BY position DESC LIMIT $3),
            (SELECT count(*) FROM visible), ($2::uuid IS NULL OR EXISTS (SELECT FROM anchor))"
    ))
    .bind(user)
    .bind(after)
    .bind(size + 1)
    .bind(kind)
    .fetch_one(conn)
    .await?;
    if !found {
        return Err(conflict());
    }
    let next = if order.len() > size as usize {
        order.pop();
        order.last().copied()
    } else {
        None
    };
    let entries = order
        .iter()
        .map(|id| (id.to_string(), serde_json::Value::Bool(true)))
        .collect();
    Ok(Page {
        revision: revision.to_string(),
        entries,
        next,
        count: Some(count),
        order: Some(order),
    })
}

pub(super) async fn rows(
    conn: &mut PgConnection,
    user: Uuid,
    section: Section,
) -> Result<Vec<(Uuid, String, Entry)>, ApiError> {
    let mut rows = Vec::new();
    if section == Section::Queue {
        if let Some((id, queue)) = queue::load(conn, user).await? {
            rows.push((id, "active".into(), Entry::Queue(queue)));
        }
        return Ok(rows);
    }
    if matches!(section, Section::Lists | Section::Playlists) {
        let kind = named_kind(section);
        let lists: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT id,name FROM lists WHERE origin='saved' AND account_id=$1 AND type=$2
                 UNION ALL SELECT l.id,l.name FROM list_members m JOIN lists l ON l.origin='saved' AND l.id=m.list_id
                 WHERE m.account_id=$1 AND l.type=$2 ORDER BY id",
        )
        .bind(user)
        .bind(kind)
        .fetch_all(&mut *conn)
        .await?;
        for (id, name) in lists {
            rows.push((
                id,
                format!("{kind}-{id}"),
                named_entry(conn, user, id, name, kind).await?,
            ));
        }
        return Ok(rows);
    }
    let kinds: &[&str] = match section {
        Section::Saved => &["saved"],
        Section::Loved => &["loved"],
        Section::Unlearned => &["unlearned"],
        Section::Reactions => &["liked", "disliked"],
        Section::BookBookmarks | Section::AudioBookmarks => &["bookmarks"],
        _ => return Err(invalid()),
    };
    let mut books = BTreeMap::<Uuid, (Uuid, Vec<BookBookmark>)>::new();
    for &kind in kinds {
        // The list and its items in one read: every client asks every few seconds.
        for item in singleton_items(conn, user, kind).await? {
            let reference = Reference::canonical(item.entity_id);
            let key = item.entity_id.to_string();
            let (key, entry) = match section {
                Section::Saved => (key, Entry::Flag(reference, Role::Saved)),
                Section::Loved | Section::Unlearned => (key, Entry::Flag(reference, Role::Song)),
                Section::Reactions => (
                    key,
                    Entry::Reaction(reference, if kind == "liked" { 1 } else { -1 }),
                ),
                Section::BookBookmarks => {
                    if let Some(at) = item.bookmark_page {
                        books
                            .entry(item.entity_id)
                            .or_insert_with(|| (item.id, Vec::new()))
                            .1
                            .push(BookBookmark {
                                at,
                                label: item.note.unwrap_or_default(),
                            });
                    }
                    continue;
                }
                Section::AudioBookmarks => {
                    let Some(at) = item.offset_ms else {
                        continue;
                    };
                    let asset = item.asset();
                    (
                        format!("{asset}@{at}"),
                        Entry::AudioBookmark(AudioBookmark {
                            parent: reference,
                            item: Reference::canonical(asset),
                            title: item.note.unwrap_or_default(),
                            at: at as u64,
                        }),
                    )
                }
                _ => unreachable!(),
            };
            rows.push((item.id, key, entry));
        }
    }
    rows.extend(books.into_iter().map(|(entity, (id, marks))| {
        (
            id,
            entity.to_string(),
            Entry::BookBookmarks(Reference::canonical(entity), marks),
        )
    }));
    Ok(rows)
}
