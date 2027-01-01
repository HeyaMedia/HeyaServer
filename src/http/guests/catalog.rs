use std::{path::Path, time::Duration};

use futures_util::{StreamExt, stream};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, types::Json};
use uuid::Uuid;

use crate::{
    library::volume::{self, Kind, Purpose},
    rights,
};

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "GuestSong")]
pub(super) struct Song {
    id: Uuid,
    title: String,
    artist: Option<String>,
    album: Option<String>,
    artwork: String,
    /// Null for a guest who left their name empty. Absent for the host's songs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) by: Option<Option<String>>,
}

#[derive(Deserialize)]
struct File {
    root: Uuid,
    path: String,
}

#[derive(sqlx::FromRow)]
pub(super) struct Row {
    pub(super) id: Uuid,
    title: String,
    artist: Option<String>,
    album: Option<String>,
    files: Json<Vec<File>>,
}

impl Row {
    pub(super) fn song(&self, secret: &str) -> Song {
        Song {
            id: self.id,
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            artwork: format!("/v1/guest/{secret}/artwork/{}", self.id),
            by: None,
        }
    }

    async fn available(&self, pool: &PgPool) -> bool {
        for file in &self.files.0 {
            let found = tokio::time::timeout(Duration::from_secs(1), async {
                let root = volume::for_path(pool, file.root, Purpose::Playback)
                    .await
                    .ok()?;
                root.stat(Path::new(&file.path)).await.ok()
            })
            .await
            .ok()
            .flatten();
            if found.is_some_and(|stat| stat.kind == Kind::File) {
                return true;
            }
        }
        false
    }
}

pub(super) async fn available(pool: &PgPool, rows: Vec<Row>) -> Vec<Row> {
    let found = stream::iter(rows)
        .map(|row| async move { row.available(pool).await.then_some(row) })
        .buffered(8)
        .filter_map(std::future::ready)
        .take(25);
    tokio::pin!(found);
    let mut available = Vec::new();
    // Slow or offline storage must not hold the search open on a guest's phone.
    let _ = tokio::time::timeout(Duration::from_secs(4), async {
        while let Some(row) = found.next().await {
            available.push(row);
        }
    })
    .await;
    available
}

macro_rules! songs {
    ($filter:literal) => {
        concat!(
            "SELECT e.id,e.display_title AS title,coalesce(performers.names,artist.display_title) AS artist,
                    album.display_title AS album,files.rows AS files
             FROM entities e JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL AND l.kind='music'
             JOIN library_access g ON g.account_id=$1 AND g.library_id=l.id
             JOIN accounts a ON a.id=g.account_id AND NOT a.disabled
             LEFT JOIN entities album ON album.id=e.parent_id AND album.kind='album' AND album.library_id=l.id
             LEFT JOIN entities artist ON artist.id=album.parent_id AND artist.kind='artist' AND artist.library_id=l.id
             LEFT JOIN LATERAL (
                 SELECT string_agg(p.display_title,', ' ORDER BY c.position,p.sort_title,p.id) AS names
                 FROM item_credits c JOIN entities p ON p.id=c.artist_id AND p.kind='artist' AND p.library_id=l.id
                 WHERE c.entity_id=e.id AND c.credit_type='artist' AND c.role='performer'
                 HAVING NOT bool_or(p.id=album.parent_id)
             ) performers ON true
             JOIN LATERAL (
                 SELECT jsonb_agg(jsonb_build_object('root',f.root,'path',f.path)) AS rows
                 FROM (
                     SELECT f.library_path_id AS root,f.path FROM entity_files link
                     JOIN library_files f ON f.id=link.file_id AND f.library_id=l.id
                     WHERE link.entity_id=e.id AND link.library_id=l.id AND f.status='ok' AND f.class='primary'
                     ORDER BY f.id LIMIT 4
                 ) f
             ) files ON files.rows IS NOT NULL
             WHERE e.kind='track' AND e.available ", rights::age_open!("e", "$1"), $filter
        )
    };
}

pub(super) async fn songs(
    conn: &mut PgConnection,
    host: Uuid,
    ids: &[Uuid],
    q: Option<&str>,
) -> sqlx::Result<Vec<Row>> {
    if let Some(q) = q {
        let escaped = q
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        sqlx::query_as(songs!(
            " AND (e.display_title ILIKE $2 OR coalesce(performers.names,artist.display_title) ILIKE $2
                    OR album.display_title ILIKE $2)
              ORDER BY (e.display_title ILIKE $3) DESC,e.sort_title,e.id LIMIT 75"
        )).bind(host).bind(format!("%{escaped}%")).bind(format!("{escaped}%")).fetch_all(conn).await
    } else if ids.is_empty() {
        Ok(Vec::new())
    } else {
        sqlx::query_as(songs!(" AND e.id=ANY($2)"))
            .bind(host)
            .bind(ids)
            .fetch_all(conn)
            .await
    }
}
