use std::collections::{HashMap, HashSet};

use crate::http::client::reading::resolve_chapters;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, QueryBuilder};
use uuid::Uuid;

use super::{ApiError, invalid};

#[derive(Clone, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub(super) struct Reference {
    text: String,
    ids: Vec<Uuid>,
}

impl TryFrom<String> for Reference {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        const ERROR: &str = "expected a local media reference";
        if text.len() > 110 {
            return Err(ERROR);
        }
        let mut ids = Vec::new();
        for part in text.split('/') {
            let id = Uuid::parse_str(part).map_err(|_| ERROR)?;
            if id.to_string() != part {
                return Err(ERROR);
            }
            ids.push(id);
        }
        Ok(Self { text, ids })
    }
}

impl From<Reference> for String {
    fn from(value: Reference) -> Self {
        value.text
    }
}

impl Reference {
    pub(super) fn parse(text: &str) -> Result<Self, ApiError> {
        Self::try_from(text.to_owned()).map_err(|_| invalid())
    }

    pub(super) fn as_str(&self) -> &str {
        &self.text
    }

    pub(super) fn single(&self) -> Option<Uuid> {
        match self.ids.as_slice() {
            [id] => Some(*id),
            _ => None,
        }
    }

    pub(super) fn canonical(id: Uuid) -> Self {
        Self {
            text: id.to_string(),
            ids: vec![id],
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Role {
    Saved,
    Song,
    Album,
    Artist,
    Book,
    Subscription,
    Playable,
}

impl Role {
    fn accepts(self, kind: &str) -> bool {
        match self {
            Self::Saved => matches!(
                kind,
                "movie" | "series" | "season" | "episode" | "artist" | "book" | "audiobook"
            ),
            Self::Song => kind == "track",
            Self::Album => kind == "album",
            Self::Artist => kind == "artist",
            Self::Book => kind == "book",
            Self::Subscription => kind == "podcast",
            Self::Playable => matches!(
                kind,
                "movie" | "episode" | "music_video" | "track" | "audiobook" | "podcast_episode"
            ),
        }
    }
}

#[derive(sqlx::FromRow)]
struct Item {
    id: Uuid,
    library_id: Uuid,
    kind: String,
    parent_id: Option<Uuid>,
    parent_kind: Option<String>,
    grandparent_id: Option<Uuid>,
}

#[derive(Default)]
pub(super) struct Media {
    items: HashMap<Uuid, Item>,
    chapters: HashMap<Uuid, Uuid>,
    feed_episodes: HashMap<Uuid, Uuid>,
}

/// The chapter an audiobook's queue item or bookmark names: a marked segment,
/// or a whole file without marks.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Chapter {
    pub(super) segment: Option<Uuid>,
    pub(super) file: Option<Uuid>,
}

impl Chapter {
    /// The ID clients use for the chapter.
    pub(super) fn id(self) -> Option<Uuid> {
        self.segment.or(self.file)
    }
}

pub(super) async fn chapter_for(
    conn: &mut PgConnection,
    entity: Uuid,
    alias: Option<Uuid>,
) -> sqlx::Result<Chapter> {
    let Some(alias) = alias.filter(|&alias| alias != entity) else {
        return Ok(Chapter::default());
    };
    let segment: Option<bool> = sqlx::query_scalar(
        "SELECT true FROM segments s JOIN entity_files ef ON ef.file_id=s.file_id
         WHERE s.owner='file' AND s.chapter_ref=$1 AND ef.entity_id=$2
         UNION ALL SELECT false FROM entity_files WHERE file_id=$1 AND entity_id=$2 LIMIT 1",
    )
    .bind(alias)
    .bind(entity)
    .fetch_optional(conn)
    .await?;
    Ok(Chapter {
        segment: segment.filter(|&marked| marked).map(|_| alias),
        file: segment.filter(|&marked| !marked).map(|_| alias),
    })
}

impl Media {
    pub(super) async fn load<'a>(
        conn: &mut PgConnection,
        account: Uuid,
        refs: impl Iterator<Item = &'a Reference>,
        lock: bool,
        audio_bookmarks: bool,
    ) -> Result<Self, ApiError> {
        let mut ids = HashSet::new();
        let mut singles = HashSet::new();
        let mut episode_candidates = HashSet::new();
        for r in refs {
            ids.extend(r.ids.iter().copied());
            singles.extend(r.single());
            if audio_bookmarks {
                episode_candidates.extend(r.ids.last().copied());
            }
        }
        if ids.is_empty() {
            return Ok(Self::default());
        }
        let mut items = QueryBuilder::new(
            "SELECT i.id, i.library_id, i.kind, p.id AS parent_id,
                    p.kind AS parent_kind, p.parent_id AS grandparent_id
             FROM entities i
             JOIN libraries l ON l.id = i.library_id AND l.removed_at IS NULL
             JOIN library_access a ON a.library_id = i.library_id
             LEFT JOIN entities p ON p.id = i.parent_id
                 AND p.library_id = i.library_id AND p.available
             WHERE i.available AND a.account_id = ",
        );
        items.push_bind(account).push(" AND i.id = ANY(");
        items
            .push_bind(ids.into_iter().collect::<Vec<_>>())
            .push(")")
            // The account is the first bound value.
            .push(crate::rights::age_open!("i", "$1"));
        if lock {
            // Grant locks serialize revocation. Catalog publication can finish
            // independently, and response snapshots recheck availability.
            items.push(" ORDER BY a.library_id, i.id FOR SHARE OF a");
        }
        let items: HashMap<_, _> = items
            .build_query_as::<Item>()
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .map(|item| (item.id, item))
            .collect();

        let unresolved = singles
            .iter()
            .copied()
            .filter(|id| !items.contains_key(id))
            .collect();
        let chapters = resolve_chapters(conn, account, unresolved, lock).await?;
        let mut feed_episodes = HashMap::new();
        if audio_bookmarks {
            for episode in episode_candidates
                .into_iter()
                .filter(|id| !items.contains_key(id) && !chapters.contains_key(id))
            {
                if let Some(item) =
                    super::super::listen::episode_ref(conn, account, episode).await?
                {
                    feed_episodes.insert(episode, super::super::listen::podcast_id(&item.feed_key));
                }
            }
        }
        Ok(Self {
            items,
            chapters,
            feed_episodes,
        })
    }

    pub(super) fn resolve(&self, reference: &Reference, role: Role) -> Option<Uuid> {
        let found = match reference.ids.as_slice() {
            [id] => {
                if matches!(role, Role::Playable)
                    && let Some(book) = self.chapters.get(id)
                {
                    return Some(*book);
                }
                self.items.get(id)?
            }
            [root, child] if matches!(role, Role::Playable) => {
                let (root, child) = (self.items.get(root)?, self.items.get(child)?);
                let episode = root.kind == "series"
                    && child.kind == "episode"
                    && child.parent_kind.as_deref() == Some("season")
                    && child.grandparent_id == Some(root.id);
                if root.library_id != child.library_id
                    || !(episode || self.podcast_child(root, child))
                {
                    return None;
                }
                child
            }
            [artist, album, track] if matches!(role, Role::Song | Role::Playable) => {
                let artist = self.items.get(artist)?;
                let album = self.items.get(album)?;
                let track = self.items.get(track)?;
                if artist.kind != "artist"
                    || album.kind != "album"
                    || track.kind != "track"
                    || track.parent_id != Some(album.id)
                    || album.parent_id != Some(artist.id)
                    || artist.library_id != album.library_id
                    || album.library_id != track.library_id
                {
                    return None;
                }
                track
            }
            _ => return None,
        };
        // A feed entry can also have the kind `episode`. Only a TV episode can be saved.
        if matches!(role, Role::Saved)
            && found.kind == "episode"
            && found.parent_kind.as_deref() != Some("season")
        {
            return None;
        }
        role.accepts(&found.kind).then_some(found.id)
    }

    /// A thumb goes on a song, an album or an artist.
    pub(super) fn rated(&self, reference: &Reference) -> Option<Uuid> {
        [Role::Song, Role::Album, Role::Artist]
            .into_iter()
            .find_map(|role| self.resolve(reference, role))
    }

    pub(super) fn canonical(&self, reference: &Reference, role: Role) -> Option<Uuid> {
        let id = self.resolve(reference, role)?;
        let chapter = reference
            .single()
            .filter(|id| self.chapters.contains_key(id));
        Some(chapter.unwrap_or(id))
    }

    pub(super) fn canonical_stored(&self, reference: &Reference, role: Role) -> Option<Uuid> {
        // A saved composite reference was validated when written. Its last ID stays
        // stable when a scan changes an album or episode's parent.
        let id = *reference.ids.last()?;
        if matches!(role, Role::Playable) && self.chapters.contains_key(&id) {
            return Some(id);
        }
        role.accepts(&self.items.get(&id)?.kind).then_some(id)
    }

    pub(super) fn is_podcast_episode(&self, item: &Reference) -> bool {
        item.ids
            .last()
            .is_some_and(|id| self.feed_episodes.contains_key(id))
    }

    pub(super) fn audio_bookmark(&self, parent: &Reference, item: &Reference) -> Option<Uuid> {
        let parent_id = parent.single()?;
        if let Some(episode) = item.single()
            && self.feed_episodes.get(&episode) == Some(&parent_id)
        {
            return Some(episode);
        }
        let parent = self.items.get(&parent_id)?;
        let id = self.resolve(item, Role::Playable)?;
        let matches = match parent.kind.as_str() {
            "audiobook" => id == parent.id,
            "podcast" => self
                .items
                .get(&id)
                .is_some_and(|child| self.podcast_child(parent, child)),
            _ => false,
        };
        matches.then_some(id)
    }

    fn podcast_child(&self, parent: &Item, child: &Item) -> bool {
        parent.kind == "podcast"
            && matches!(child.kind.as_str(), "episode" | "podcast_episode")
            && child.parent_id == Some(parent.id)
            && child.library_id == parent.library_id
    }
}
