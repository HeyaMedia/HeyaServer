use std::collections::BTreeSet;

use serde_json::Value;
use sqlx::{PgPool, types::Json};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

use super::{
    MAX_SOURCE_BYTES, Original, RESIZERS, Role, embedded,
    library::{Node, Place},
};
use crate::http::{
    client::display,
    files::{self, LocalFile},
};

#[derive(sqlx::FromRow)]
pub(super) struct Item {
    library_id: Uuid,
    kind: String,
    number: Option<i32>,
    artwork: Option<Value>,
    chain: Json<Vec<Node>>,
}

#[derive(sqlx::FromRow)]
pub(super) struct Source {
    id: Uuid,
    size_bytes: i64,
    modified_ns: i64,
    asset: Option<String>,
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
        format!("file:{}:{}:{}", self.id, self.size_bytes, self.modified_ns)
    }

    /// Read a sidecar in place, or extract an embedded cover to keep as the original.
    pub(super) async fn original(&self, role: Role, width: u32) -> Option<Original> {
        let (file, path, length) = files::open(&self.file).await.ok()?;
        if self.asset.is_some() {
            if length > MAX_SOURCE_BYTES as u64 {
                return None;
            }
            let mut data = Vec::new();
            file.take(length).read_to_end(&mut data).await.ok()?;
            return Original::new(data, role, width, false).await;
        }
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        let file = file.into_std().await;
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
        sqlx::query_as(concat!(
            "WITH RECURSIVE chain(id,parent_id,depth) AS (
                SELECT id,parent_id,0 FROM media_item WHERE id=$1
                UNION ALL SELECT p.id,p.parent_id,h.depth+1
                FROM chain h JOIN media_item p ON p.id=h.parent_id WHERE h.depth<3
             )
             SELECT i.library_id,i.kind,i.number,s.edition#>'{record,artwork}' AS artwork,
               (SELECT jsonb_agg(to_jsonb(x)-'depth' ORDER BY x.depth DESC) FROM (
                  SELECT h.depth,c.id,c.kind,c.number,",
            label!(),
            " FROM chain h JOIN media_item c ON c.id=h.id
                  LEFT JOIN metadata_item m ON m.local_id=c.id::text
                  LEFT JOIN metadata_snapshot s ON s.entity_id=m.entity_id AND s.language=m.language
               ) x) AS chain
             FROM media_item i JOIN library_access a USING(library_id)
             LEFT JOIN metadata_item m ON m.local_id=i.id::text
             LEFT JOIN metadata_snapshot s USING(entity_id,language)
             WHERE i.id=$1 AND a.account_id=$2 AND i.available",
        ))
        .bind(id)
        .bind(user)
        .fetch_optional(pool)
        .await
    }

    pub(super) fn place(&self, role: Role) -> Option<Place> {
        Place::new(&self.chain, role.name())
    }

    pub(super) fn provider(&self, role: Role) -> Option<String> {
        display::choose(self.artwork.as_ref()?, role.slot())
    }

    pub(super) async fn local_sources(
        &self,
        pool: &PgPool,
        id: Uuid,
        role: Role,
    ) -> sqlx::Result<Vec<Source>> {
        let containers = matches!(
            self.kind.as_str(),
            "tv" | "anime" | "artist" | "album" | "season"
        );
        let primary: Vec<String> = sqlx::query_scalar(
            "SELECT f.path FROM media_source s JOIN library_file f ON f.id=s.file_id
             WHERE s.item_id=$1 AND f.library_id=$2 AND NOT f.retired AND f.missing_since IS NULL
             ORDER BY CASE WHEN $3 THEN 0 ELSE s.position END,
                CASE WHEN $3 THEN f.path ELSE f.id::text END
             LIMIT CASE WHEN $3 THEN 1 ELSE NULL END",
        )
        .bind(id)
        .bind(self.library_id)
        .bind(containers)
        .fetch_all(pool)
        .await?;
        if primary.is_empty() {
            return Ok(Vec::new());
        }
        let directories: BTreeSet<_> = primary
            .iter()
            .map(|path| self.sidecar_directory(path))
            .collect();
        let sidecars: Vec<Source> = sqlx::query_as(
            "SELECT l.root_path,l.link_root,f.path,f.stamp,NULL::text AS container,
             f.id,f.asset,f.size_bytes,f.modified_ns
             FROM library_file f JOIN library l ON l.id=f.library_id
             WHERE f.library_id=$1 AND f.class='artwork' AND NOT f.retired AND f.missing_since IS NULL
             AND f.asset IN ('poster','backdrop','logo','thumb','season_poster')
             AND regexp_replace(f.path,'(^|/)[^/]*$','')=ANY($2)
             ORDER BY length(f.path),f.path",
        ).bind(self.library_id).bind(directories.into_iter().collect::<Vec<_>>()).fetch_all(pool).await?;
        let mut ranked: Vec<_> = sidecars
            .into_iter()
            .filter_map(|source| {
                let position = primary
                    .iter()
                    .position(|path| self.sidecar_matches(path, &source, role))?;
                Some((position, source))
            })
            .collect();
        ranked.sort_by_key(|(position, _)| *position);
        let mut candidates: Vec<_> = ranked.into_iter().map(|(_, source)| source).collect();
        if matches!(role, Role::Cover | Role::Poster)
            && matches!(self.kind.as_str(), "book" | "audiobook" | "track" | "album")
        {
            let media: Vec<Source> = sqlx::query_as(
                "SELECT l.root_path,l.link_root,f.path,f.stamp,NULL::text AS container,
                 f.id,NULL::text AS asset,f.size_bytes,f.modified_ns
                 FROM media_source s JOIN library_file f ON f.id=s.file_id JOIN library l ON l.id=f.library_id
                 WHERE s.item_id=$1 AND f.library_id=$2 AND f.class='primary' AND NOT f.retired
                 AND f.missing_since IS NULL AND f.probe->>'encrypted' IS DISTINCT FROM 'true'
                 AND lower(f.path) ~ '\\.(mp3|flac|m4a|m4b|mp4|alac|ogg|oga|opus|wav|aif|aiff|cbz|epub)$'
                 ORDER BY s.position,f.id",
            ).bind(id).bind(self.library_id).fetch_all(pool).await?;
            candidates.extend(media);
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
        match (self.kind.as_str(), role.slot(), candidate.asset.as_deref()) {
            ("episode", "still", Some("thumb")) => own,
            ("season", "poster", Some("season_poster")) => self
                .number
                .is_some_and(|n| name == format!("season{n:02}-poster")),
            ("episode" | "season", _, _) => false,
            ("track", "poster", Some("poster")) => own,
            ("track", _, _) => false,
            (_, "poster", Some("poster")) => {
                own || matches!(name.as_str(), "poster" | "cover" | "folder" | "primary")
            }
            (_, "backdrop", Some("backdrop")) | (_, "logo", Some("logo")) => true,
            (_, "still", Some("thumb")) => own || matches!(name.as_str(), "landscape" | "thumb"),
            _ => false,
        }
    }
}
