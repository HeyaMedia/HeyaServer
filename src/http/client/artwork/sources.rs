use std::{collections::BTreeSet, path::Path};

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use tokio::io::AsyncReadExt;
use uuid::Uuid;

use super::{
    MAX_SOURCE_BYTES, Original, RESIZERS, Role, embedded,
    library::{Node, Place},
};
use crate::{
    http::{
        client::display,
        files::{self, LocalFile},
    },
    keys::{Key, Scope},
    library::{Kind, inventory},
};

pub(super) struct Item {
    library_id: Uuid,
    library_kind: Kind,
    pub(super) kind: String,
    number: Option<i32>,
    /// Stored image keys and values. The flag marks a choice made in Heya.
    artwork: Vec<(String, String, bool)>,
    chain: Vec<Node>,
}

#[derive(sqlx::FromRow)]
struct ItemNode {
    library_id: Uuid,
    library_kind: Kind,
    #[sqlx(flatten)]
    node: Node,
}

#[derive(sqlx::FromRow)]
pub(super) struct Source {
    id: Uuid,
    size_bytes: i64,
    modified_at: DateTime<Utc>,
    can_extract: bool,
    #[sqlx(skip)]
    asset: Option<&'static str>,
    #[sqlx(flatten)]
    file: LocalFile,
}

fn directory(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn stem(path: &str) -> &str {
    path.rsplit('/')
        .next()
        .and_then(|n| n.rsplit_once('.'))
        .map_or("", |(stem, _)| stem)
}

impl Source {
    pub(super) fn identity(&self) -> String {
        let version = self.modified_at.timestamp_nanos_opt().unwrap_or_default();
        format!("file:{}:{}:{version}", self.id, self.size_bytes)
    }

    pub(super) fn id(&self) -> Uuid {
        self.id
    }

    /// The name of the file, without its folder.
    pub(super) fn name(&self) -> &str {
        self.file.path.rsplit('/').next().unwrap_or_default()
    }

    /// Whether this is a picture file beside the music.
    pub(super) fn beside(&self) -> bool {
        self.asset.is_some()
    }

    /// The library path and the file within it.
    pub(super) fn place(&self) -> (Uuid, String) {
        (self.file.library_path_id, self.file.path.clone())
    }

    /// Whether the file can be opened now.
    pub(super) async fn opens(&self, pool: &PgPool) -> bool {
        files::open(pool, &self.file).await.is_ok()
    }

    /// Read a sidecar in place, or extract an embedded cover to keep as the original.
    pub(super) async fn original(&self, pool: &PgPool, role: Role, width: u32) -> Option<Original> {
        let file = files::open(pool, &self.file).await.ok()?;
        let length = file.size();
        if self.asset.is_some() {
            if length > MAX_SOURCE_BYTES as u64 {
                return None;
            }
            let mut data = Vec::new();
            file.take(length).read_to_end(&mut data).await.ok()?;
            return Original::new(data, role, width, false).await;
        }
        let extension = file.target().extension()?.to_str()?.to_ascii_lowercase();
        let file = file.into_blocking().await;
        let slot = RESIZERS.acquire().await.ok()?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            embedded::render(file, &extension, role, width)
        })
        .await
        .ok()
        .flatten()
    }
}

impl Item {
    pub(super) async fn get(pool: &PgPool, id: Uuid, user: Uuid) -> sqlx::Result<Option<Self>> {
        let chain: Vec<ItemNode> = sqlx::query_as(concat!(
            "WITH RECURSIVE chain(id,parent_id,library_id,depth) AS (
                SELECT i.id,i.parent_id,i.library_id,0 FROM entities i
                JOIN libraries lib ON lib.id=i.library_id AND lib.removed_at IS NULL
                JOIN library_access a ON a.library_id=i.library_id AND a.account_id=$2
                WHERE i.id=$1 AND i.available",
            crate::rights::age_open!("i", "$2"),
            "
                UNION ALL SELECT p.id,p.parent_id,p.library_id,h.depth+1
                FROM chain h JOIN entities p ON p.id=h.parent_id AND p.library_id=h.library_id
                WHERE h.depth<2
             ) SELECT c.library_id,lib.kind AS library_kind,",
            node_columns!(),
            " FROM chain h JOIN entities c ON c.id=h.id JOIN libraries lib ON lib.id=c.library_id ",
            node_joins!(),
            "ORDER BY h.depth DESC",
        ))
        .bind(id)
        .bind(user)
        .fetch_all(pool)
        .await?;
        Self::of(pool, id, chain).await
    }

    /// The same for the server itself, which every library is open to.
    #[cfg(unix)]
    pub(super) async fn any(pool: &PgPool, id: Uuid) -> sqlx::Result<Option<Self>> {
        let chain = sqlx::query_as(concat!(
            "WITH RECURSIVE chain(id,parent_id,library_id,depth) AS (
                SELECT i.id,i.parent_id,i.library_id,0 FROM entities i
                WHERE i.id=$1 AND i.available
                UNION ALL SELECT p.id,p.parent_id,p.library_id,h.depth+1
                FROM chain h JOIN entities p ON p.id=h.parent_id AND p.library_id=h.library_id
                WHERE h.depth<2
             ) SELECT c.library_id,lib.kind AS library_kind,",
            node_columns!(),
            " FROM chain h JOIN entities c ON c.id=h.id
              JOIN libraries lib ON lib.id=c.library_id AND lib.removed_at IS NULL ",
            node_joins!(),
            "ORDER BY h.depth DESC",
        ))
        .bind(id)
        .fetch_all(pool)
        .await?;
        Self::of(pool, id, chain).await
    }

    async fn of(pool: &PgPool, id: Uuid, chain: Vec<ItemNode>) -> sqlx::Result<Option<Self>> {
        let Some(item) = chain.last() else {
            return Ok(None);
        };
        let artwork = sqlx::query_as(
            "SELECT key,value,ordinal<0 FROM (
                SELECT key,value,-1 AS ordinal FROM entity_fields WHERE field_type='edit' AND entity_id=$1
                UNION ALL SELECT key,value,ordinal FROM entity_fields WHERE field_type='detail' AND entity_id=$1
             ) images WHERE key IN ('artwork_poster','artwork_cover','artwork_portrait',
                                    'artwork_backdrop','artwork_logo','artwork_still',
                                    'artwork_cutout','artwork_clearart','artwork_banner',
                                    'artwork_wide','artwork_backdrops')
             ORDER BY ordinal,key",
        )
        .bind(id)
        .fetch_all(pool)
        .await?;
        Ok(Some(Self {
            library_id: item.library_id,
            library_kind: item.library_kind,
            kind: item.node.kind.clone(),
            number: item.node.number,
            artwork,
            chain: chain.into_iter().map(|row| row.node).collect(),
        }))
    }

    pub(super) fn place(&self, role: Role) -> Option<Place> {
        Place::new(&self.chain, role.name())
    }

    pub(super) fn named_place(&self, stem: String) -> Option<Place> {
        Place::named(&self.chain, stem)
    }

    pub(super) fn library_id(&self) -> Uuid {
        self.library_id
    }

    /// Movies and series prefer the files that the owner put beside them to
    /// downloaded artwork.
    pub(super) fn sidecars_first(&self) -> bool {
        matches!(
            self.kind.as_str(),
            "movie" | "music_video" | "tv" | "anime" | "season" | "episode"
        )
    }

    /// The stored image of a role, and whether someone chose it in Heya.
    pub(super) fn provider(&self, role: Role) -> Option<(String, bool)> {
        self.stored(role, true)
    }

    /// The same without a choice.
    pub(super) fn automatic(&self, role: Role) -> Option<(String, bool)> {
        self.stored(role, false)
    }

    /// The backdrops that somebody chose to change softly, in their order.
    pub(super) fn chosen_backdrops(&self) -> Vec<String> {
        self.artwork
            .iter()
            .find(|(name, _, chosen)| *chosen && name == "artwork_backdrops")
            .and_then(|(_, raw, _)| serde_json::from_str(raw).ok())
            .unwrap_or_default()
    }

    fn stored(&self, role: Role, choices: bool) -> Option<(String, bool)> {
        let slot = role.slot();
        let known = self.artwork.iter().filter(|row| choices || !row.2);
        known.into_iter().find_map(|(name, raw, chosen)| {
            let stored_slot = match name.strip_prefix("artwork_")? {
                "cover" | "portrait" => "poster",
                other => other,
            };
            if stored_slot != slot {
                return None;
            }
            let value = Key::lookup(Scope::Entity, name).ok()?.parse(raw).ok()?;
            let path = value.public_text()?;
            if path.starts_with("upload:") || path.starts_with("file:") {
                return Some((path.to_owned(), *chosen));
            }
            let source = if path.starts_with('/') { "tmdb" } else { "" };
            let url = display::image_url(&serde_json::json!({"path":path,"source":source}), slot)?;
            Some((url, *chosen))
        })
    }

    pub(super) async fn local_sources(
        &self,
        pool: &PgPool,
        id: Uuid,
        role: Role,
    ) -> sqlx::Result<Vec<Source>> {
        let primary: Vec<Source> = sqlx::query_as(
            "SELECT f.id,f.library_path_id,f.path,f.content_stamp AS stamp,f.container,
                    f.size_bytes,f.modified_at,f.status='ok' AND f.class='primary' AS can_extract
             FROM entities i JOIN libraries lib ON lib.id=i.library_id AND lib.removed_at IS NULL
             JOIN LATERAL (
                 SELECT ef.file_id,ef.part_number FROM entity_files ef WHERE ef.entity_id=i.id
                 UNION ALL
                 SELECT ef.file_id,ef.part_number FROM entities track
                 JOIN entity_files ef ON ef.entity_id=track.id
                 WHERE i.kind='album' AND track.parent_id=i.id AND track.library_id=i.library_id
                   AND track.kind='track' AND track.available
                 UNION ALL
                 (SELECT ef.file_id,ef.part_number FROM entities child
                  LEFT JOIN entities leaf ON i.kind IN ('series','artist') AND leaf.parent_id=child.id
                      AND leaf.library_id=i.library_id AND leaf.available
                  JOIN entity_files ef ON ef.entity_id=coalesce(leaf.id,child.id)
                  JOIN library_files candidate ON candidate.id=ef.file_id AND candidate.status='ok'
                  WHERE i.kind IN ('series','artist','season') AND child.parent_id=i.id
                    AND child.library_id=i.library_id AND child.available
                  ORDER BY child.id,leaf.id,ef.part_number,ef.file_id LIMIT 1)
             ) s ON true
             JOIN library_files f ON f.id=s.file_id AND f.library_id=i.library_id
             WHERE i.id=$1 AND i.library_id=$2 AND i.available AND f.status<>'missing'
             ORDER BY s.part_number,f.id",
        )
        .bind(id)
        .bind(self.library_id)
        .fetch_all(pool)
        .await?;
        if primary.is_empty() {
            return Ok(Vec::new());
        }
        let directories: BTreeSet<_> = primary
            .iter()
            .map(|src| {
                (
                    src.file.library_path_id,
                    self.sidecar_directory(&src.file.path),
                )
            })
            .collect();
        let (paths, folders): (Vec<_>, Vec<_>) = directories.into_iter().unzip();
        let sidecars: Vec<Source> = sqlx::query_as(
            "SELECT f.id,f.library_path_id,f.path,f.content_stamp AS stamp,f.container,
                    f.size_bytes,f.modified_at,false AS can_extract
             FROM unnest($1::uuid[],$2::text[]) dirs(root,folder)
             -- One index range per folder; a library root spans every path.
             CROSS JOIN LATERAL (
                 SELECT * FROM library_files WHERE library_path_id=dirs.root
                   AND status<>'missing' AND status='ok' AND class='artwork'
                   AND path >= CASE WHEN dirs.folder='' THEN '' ELSE dirs.folder||'/' END
                   AND path < CASE WHEN dirs.folder='' THEN U&'\\+10FFFF' ELSE dirs.folder||'0' END
                   AND regexp_replace(path,'(^|/)[^/]*$','')=dirs.folder
                 OFFSET 0) f
             -- A picture that Heya saved there is a copy of the provider's.
             WHERE f.library_id=$3 AND NOT EXISTS (SELECT FROM file_operations s
                 WHERE s.operation='save' AND s.library_path_id=f.library_path_id AND s.path=f.path
                   AND s.kind='picture' AND s.size_bytes=f.size_bytes)
               AND NOT EXISTS (SELECT FROM libraries_config c
                 WHERE c.library_id=$3 AND c.library_path_id IS NULL
                   AND c.key='use_local_data' AND c.value='false')
             ORDER BY length(f.path),f.path,f.id",
        )
        .bind(paths)
        .bind(folders)
        .bind(self.library_id)
        .fetch_all(pool)
        .await?;
        let mut ranked: Vec<_> = sidecars
            .into_iter()
            .filter_map(|mut source| {
                let (_, asset) =
                    inventory::classify(self.library_kind, Path::new(&source.file.path))?;
                source.asset = asset;
                let position = primary.iter().position(|src| {
                    src.file.library_path_id == source.file.library_path_id
                        && self.sidecar_matches(&src.file.path, &source, role)
                })?;
                Some((position, source))
            })
            .collect();
        ranked.sort_by_key(|(position, _)| *position);
        let mut candidates: Vec<_> = ranked.into_iter().map(|(_, source)| source).collect();
        if matches!(role, Role::Cover | Role::Poster)
            && matches!(self.kind.as_str(), "book" | "audiobook" | "track" | "album")
        {
            candidates.extend(primary.into_iter().filter(|src| {
                let extension = src.file.path.rsplit('.').next().unwrap_or_default();
                src.can_extract
                    && matches!(
                        extension.to_ascii_lowercase().as_str(),
                        "mp3"
                            | "flac"
                            | "m4a"
                            | "m4b"
                            | "mp4"
                            | "alac"
                            | "ogg"
                            | "oga"
                            | "opus"
                            | "wav"
                            | "aif"
                            | "aiff"
                            | "cbz"
                            | "epub"
                    )
            }));
        }
        Ok(candidates)
    }

    fn sidecar_directory<'a>(&self, path: &'a str) -> &'a str {
        let dir = directory(path);
        let parent = dir
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let series = matches!(self.kind.as_str(), "tv" | "anime" | "season");
        if self.kind == "artist"
            || (series
                && (parent.starts_with("season")
                    || matches!(parent.as_str(), "specials" | "extras")))
        {
            directory(dir)
        } else {
            dir
        }
    }

    fn sidecar_matches(&self, path: &str, candidate: &Source, role: Role) -> bool {
        let dir = self.sidecar_directory(path);
        if dir != directory(&candidate.file.path) {
            return false;
        }
        let name = stem(&candidate.file.path).to_ascii_lowercase();
        let base = stem(path).to_ascii_lowercase();
        let own = !base.is_empty() && name.strip_prefix(&base).is_some_and(|s| s.starts_with('-'));
        if dir.is_empty() && !own && self.kind != "season" {
            return false;
        }
        match (self.kind.as_str(), role.slot(), candidate.asset) {
            ("episode", "still", Some("thumb")) => own,
            ("season", "poster", Some("season_poster")) => self.number.is_some_and(|n| {
                name == format!("season{n:02}-poster") || n == 0 && name == "season-specials-poster"
            }),
            ("episode" | "season", _, _) => false,
            ("track", "poster", Some("poster")) => own,
            ("track", _, _) => false,
            (_, "poster", Some("poster")) => {
                own || matches!(name.as_str(), "poster" | "cover" | "folder" | "primary")
            }
            (_, "backdrop", Some("backdrop")) | (_, "logo", Some("logo")) => true,
            (kind, slot, Some(asset))
                if display::extras::own_kind(kind, asset, &name) == Some(slot) =>
            {
                own || !name.contains('-')
            }
            (_, "still", Some("thumb")) => own || matches!(name.as_str(), "landscape" | "thumb"),
            _ => false,
        }
    }
}
