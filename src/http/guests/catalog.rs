#[cfg(test)]
#[path = "catalog_plans.rs"]
mod plans;

use std::{path::Path, time::Duration};

use futures_util::{StreamExt, stream};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, types::Json};
use uuid::Uuid;

use crate::{
    http::client::music_artist::release_tags,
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
    artist_id: Option<Uuid>,
    album_id: Option<Uuid>,
    duration_ms: Option<i64>,
    disc: Option<i32>,
    number: Option<i32>,
    pub(super) queued: bool,
    /// Null for a guest who left their name empty. Absent for the host's songs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) by: Option<Option<String>>,
}

#[derive(Deserialize)]
pub(super) struct File {
    pub(super) id: Uuid,
    root: Uuid,
    path: String,
}

#[derive(sqlx::FromRow)]
pub(super) struct Row {
    pub(super) id: Uuid,
    title: String,
    artist: Option<String>,
    album: Option<String>,
    artist_id: Option<Uuid>,
    album_id: Option<Uuid>,
    duration_ms: Option<i64>,
    disc: Option<i32>,
    number: Option<i32>,
    pub(super) files: Json<Vec<File>>,
}

impl Row {
    pub(super) fn song(&self, secret: &str) -> Song {
        Song {
            id: self.id,
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            artwork: artwork(secret, self.id),
            artist_id: self.artist_id,
            album_id: self.album_id,
            duration_ms: self.duration_ms,
            disc: self.disc,
            number: self.number,
            queued: false,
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

pub(super) async fn available(pool: &PgPool, rows: Vec<Row>, budget: Duration) -> Vec<Row> {
    const LIMIT: usize = 25;
    let mut checked: Vec<_> = (0..rows.len()).map(|_| None).collect();
    let found = stream::iter(rows.into_iter().enumerate())
        .map(|(rank, row)| async move { (rank, row.available(pool).await.then_some(row)) })
        .buffer_unordered(8);
    tokio::pin!(found);
    let mut prefix = 0;
    let mut in_order = 0;
    // Keep ranked results even if an earlier file is on a slow or offline share.
    let _ = tokio::time::timeout(budget, async {
        while let Some((rank, row)) = found.next().await {
            checked[rank] = Some(row);
            while let Some(Some(row)) = checked.get(prefix) {
                prefix += 1;
                in_order += usize::from(row.is_some());
            }
            if in_order >= LIMIT {
                break;
            }
        }
    })
    .await;
    checked
        .into_iter()
        .flatten()
        .flatten()
        .take(LIMIT)
        .collect()
}

macro_rules! songs {
    ($filter:literal) => {
        concat!(
            "SELECT e.id,e.display_title AS title,coalesce(performers.names,artist.display_title) AS artist,
                    album.display_title AS album,files.rows AS files,album.id AS album_id,
                    coalesce(performers.first_id,artist.id) AS artist_id,e.duration_ms,
                    spec.disc_number::int AS disc,spec.track_number::int AS number
             FROM entities e JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL AND l.kind='music'
             JOIN library_access g ON g.account_id=$1 AND g.library_id=l.id
             JOIN accounts a ON a.id=g.account_id AND NOT a.disabled
             LEFT JOIN entity_specs spec ON spec.id=e.id AND spec.kind='track'
             LEFT JOIN entity_specs release ON release.id=e.parent_id AND release.kind='album' ", release_tags!("e.parent_id"), "
             LEFT JOIN entities album ON album.id=e.parent_id AND album.kind='album' AND album.available AND album.library_id=l.id ", rights::age_open!("album", "$1"), "
             LEFT JOIN entities artist ON artist.id=album.parent_id AND artist.kind='artist' AND artist.available AND artist.library_id=l.id ", rights::age_open!("artist", "$1"), "
             LEFT JOIN LATERAL (
                 SELECT string_agg(p.display_title,', ' ORDER BY c.position,p.sort_title,p.id) AS names,
                        (array_agg(p.id ORDER BY c.position,p.sort_title,p.id))[1] AS first_id
                 FROM item_credits c JOIN entities p ON p.id=c.artist_id AND p.kind='artist' AND p.library_id=l.id
                 WHERE c.entity_id=e.id AND c.credit_type='artist' AND c.role='performer' AND p.available ", rights::age_open!("p", "$1"), "
                 HAVING NOT coalesce(bool_or(p.id=artist.id),false)
             ) performers ON true
             JOIN LATERAL (
                 SELECT jsonb_agg(jsonb_build_object('id',f.id,'root',f.root,'path',f.path) ORDER BY f.id) AS rows
                 FROM (
                     SELECT f.id,f.library_path_id AS root,f.path FROM entity_files link
                     JOIN library_files f ON f.id=link.file_id AND f.library_id=l.id
                     WHERE link.entity_id=e.id AND link.library_id=l.id AND f.status='ok' AND f.class='primary'
                     ORDER BY f.id LIMIT 4
                 ) f
             ) files ON files.rows IS NOT NULL
             WHERE e.kind='track' AND e.available AND lower(coalesce(release.release_type,'')) <> 'bootleg' AND NOT coalesce(tags.bootleg,false) ", rights::age_open!("e", "$1"), $filter
        )
    };
}

fn artwork(secret: &str, id: Uuid) -> String {
    format!("/v1/guest/{secret}/artwork/{id}")
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "GuestArtist")]
pub(super) struct Artist {
    pub(super) id: Uuid,
    name: String,
    artwork: String,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "GuestAlbum")]
pub(super) struct Album {
    pub(super) id: Uuid,
    title: String,
    artist: Option<String>,
    artist_id: Option<Uuid>,
    artwork: String,
    year: Option<i32>,
    songs: Option<i64>,
    release: Option<Release>,
}

#[derive(Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "GuestRelease")]
pub(super) enum Release {
    Album,
    Ep,
    Single,
    Live,
    Compilation,
    AppearsOn,
}

impl Release {
    pub(super) fn from_type(kind: Option<&str>, appearance: bool) -> Self {
        if appearance {
            return Self::AppearsOn;
        }
        match kind.unwrap_or_default().to_ascii_lowercase().as_str() {
            "ep" => Self::Ep,
            "single" => Self::Single,
            "live" => Self::Live,
            "compilation" => Self::Compilation,
            _ => Self::Album,
        }
    }
}

#[derive(sqlx::FromRow)]
pub(super) struct Entry {
    pub(super) id: Uuid,
    pub(super) kind: String,
    title: String,
    artist: Option<String>,
    artist_id: Option<Uuid>,
    year: Option<i32>,
    songs: Option<i64>,
}

impl Entry {
    pub(super) fn artist(&self, secret: &str) -> Artist {
        Artist {
            id: self.id,
            name: self.title.clone(),
            artwork: artwork(secret, self.id),
        }
    }

    pub(super) fn album(&self, secret: &str, release: Option<Release>) -> Album {
        Album {
            id: self.id,
            title: self.title.clone(),
            artist: self.artist.clone(),
            artist_id: self.artist_id,
            artwork: artwork(secret, self.id),
            year: self.year,
            songs: self.songs,
            release,
        }
    }
}

const ENTRIES: &str = concat!(
    "SELECT e.id,e.kind,e.display_title AS title,p.id AS artist_id,p.display_title AS artist,
            coalesce(extract(year from e.release_date)::int,e.year::int) AS year,
            CASE WHEN $3 AND e.kind='album' THEN (
              SELECT count(*) FROM entities t WHERE t.parent_id=e.id AND t.kind='track' AND t.available ", rights::age_open!("t", "$1"), ") END AS songs
     FROM entities e JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL AND l.kind='music'
     JOIN library_access g ON g.account_id=$1 AND g.library_id=l.id
     JOIN accounts a ON a.id=g.account_id AND NOT a.disabled
     LEFT JOIN entities p ON e.kind='album' AND p.id=e.parent_id AND p.kind='artist' AND p.available ", rights::age_open!("p", "$1"), "
     LEFT JOIN entity_specs s ON s.kind='album' AND s.id=CASE e.kind WHEN 'album' THEN e.id WHEN 'track' THEN e.parent_id END ",
    release_tags!("CASE e.kind WHEN 'album' THEN e.id WHEN 'track' THEN e.parent_id END"),
    " WHERE e.id=ANY($2) AND e.available AND e.kind IN ('artist','album','track')
       AND lower(coalesce(s.release_type,'')) <> 'bootleg' AND NOT coalesce(tags.bootleg,false) ", rights::age_open!("e", "$1")
);

pub(super) async fn entries(
    conn: &mut PgConnection,
    host: Uuid,
    ids: &[Uuid],
    counts: bool,
) -> sqlx::Result<Vec<Entry>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<Entry> = sqlx::query_as(ENTRIES)
        .bind(host)
        .bind(ids)
        .bind(counts)
        .fetch_all(conn)
        .await?;
    let mut rows: std::collections::HashMap<_, _> =
        rows.into_iter().map(|row| (row.id, row)).collect();
    Ok(ids.iter().filter_map(|id| rows.remove(id)).collect())
}

const RECENT: &str = concat!(
    "SELECT e.id FROM library_access g
     JOIN libraries l ON l.id=g.library_id AND l.removed_at IS NULL AND l.kind='music'
     JOIN LATERAL (
       SELECT e.id,e.added_at FROM entities e
       LEFT JOIN entity_specs s ON s.id=e.id AND s.kind='album' ",
    release_tags!("e.id"),
    " WHERE e.library_id=l.id AND e.kind='album' AND e.available
         AND lower(coalesce(s.release_type,'')) <> 'bootleg' AND NOT coalesce(tags.bootleg,false) ",
    rights::age_open!("e", "$1"),
    "
       ORDER BY e.added_at DESC,e.id LIMIT 12
     ) e ON true WHERE g.account_id=$1 ORDER BY e.added_at DESC,e.id LIMIT 12"
);

const RANDOM_ARTISTS: &str = concat!(
    "SELECT e.id FROM library_access g
     JOIN libraries l ON l.id=g.library_id AND l.removed_at IS NULL AND l.kind='music'
     JOIN entities e ON e.library_id=l.id AND e.kind='artist' AND e.available
     WHERE g.account_id=$1 ",
    rights::age_open!("e", "$1"),
    " ORDER BY random() LIMIT 6"
);

pub(super) async fn start(conn: &mut PgConnection, host: Uuid) -> sqlx::Result<Vec<Uuid>> {
    let mut ids = sqlx::query_scalar(RECENT)
        .bind(host)
        .fetch_all(&mut *conn)
        .await?;
    ids.extend(
        sqlx::query_scalar::<_, Uuid>(RANDOM_ARTISTS)
            .bind(host)
            .fetch_all(conn)
            .await?,
    );
    Ok(ids)
}

pub(super) async fn tracks(
    conn: &mut PgConnection,
    host: Uuid,
    album: Uuid,
) -> sqlx::Result<Vec<Row>> {
    sqlx::query_as(songs!(
        " AND e.parent_id=$2
        ORDER BY spec.disc_number NULLS FIRST,spec.track_number NULLS LAST,e.sort_title,e.id"
    ))
    .bind(host)
    .bind(album)
    .fetch_all(conn)
    .await
}

pub(super) async fn songs(
    conn: &mut PgConnection,
    host: Uuid,
    ids: &[Uuid],
) -> sqlx::Result<Vec<Row>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // SQL's ANY matches a set. Read the bounded rows in the order Browse ranked them.
    let rows: Vec<Row> = sqlx::query_as(songs!(" AND e.id=ANY($2)"))
        .bind(host)
        .bind(ids)
        .fetch_all(conn)
        .await?;
    let mut rows: std::collections::HashMap<_, _> =
        rows.into_iter().map(|row| (row.id, row)).collect();
    Ok(ids.iter().filter_map(|id| rows.remove(id)).collect())
}
