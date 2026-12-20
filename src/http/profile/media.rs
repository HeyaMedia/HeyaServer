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
    Book,
    Subscription,
    Playable,
}

impl Role {
    fn accepts(self, kind: &str) -> bool {
        match self {
            Self::Saved => matches!(
                kind,
                "movie" | "tv" | "anime" | "artist" | "book" | "podcast" | "audiobook"
            ),
            Self::Song => kind == "track",
            Self::Book => kind == "book",
            Self::Subscription => kind == "podcast",
            Self::Playable => matches!(
                kind,
                "movie" | "episode" | "track" | "audiobook" | "podcast_episode"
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
        for r in refs {
            ids.extend(r.ids.iter().copied());
            singles.extend(r.single());
        }
        if ids.is_empty() {
            return Ok(Self::default());
        }
        let mut items = QueryBuilder::new(
            "SELECT i.id, i.library_id, i.kind, p.id AS parent_id,
                    p.kind AS parent_kind, p.parent_id AS grandparent_id
             FROM media_item i
             JOIN library_access a ON a.library_id = i.library_id
             LEFT JOIN media_item p ON p.id = i.parent_id
                 AND p.library_id = i.library_id AND p.available
             WHERE i.available AND a.account_id = ",
        );
        items.push_bind(account).push(" AND i.id = ANY(");
        items
            .push_bind(ids.into_iter().collect::<Vec<_>>())
            .push(")");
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
            let mut query = QueryBuilder::new(
                "SELECT e.id, p.id FROM listen_episode e
                 JOIN listen_podcast p ON p.id = e.podcast_id WHERE p.account_id = ",
            );
            query.push_bind(account).push(" AND e.id = ANY(");
            query
                .push_bind(singles.into_iter().collect::<Vec<_>>())
                .push(") ORDER BY e.id");
            if lock {
                query.push(" FOR SHARE OF p, e");
            }
            feed_episodes.extend(
                query
                    .build_query_as::<(Uuid, Uuid)>()
                    .fetch_all(conn)
                    .await?,
            );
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
                let episode = matches!(root.kind.as_str(), "tv" | "anime")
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
        role.accepts(&found.kind).then_some(found.id)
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
