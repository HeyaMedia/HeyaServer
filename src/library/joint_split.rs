//! Publish the files of a combined artist, or of albums that change artist,
//! again from their saved facts.
use std::collections::BTreeMap;

use anyhow::Result;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{Credited, Kind, catalog, deferred, inventory::facts, parse};

pub async fn split_joint_artist(
    pool: &PgPool,
    library: Uuid,
    artist: Uuid,
    parts: &[Credited],
) -> Result<()> {
    let mut conn = pool.acquire().await?;
    let entries = of_artist(&mut conn, artist).await?;
    catalog::split_artist(&mut conn, library, artist, parts, &entries).await
}

/// Publish the songs of an artist again, after what its tags say about it
/// changed.
pub async fn republish_artist(pool: &PgPool, library: Uuid, artist: Uuid) -> Result<()> {
    let mut conn = pool.acquire().await?;
    let entries = of_artist(&mut conn, artist).await?;
    catalog::republish(&mut conn, library, &entries).await
}

/// The parsed files of an artist's albums and songs.
async fn of_artist(
    conn: &mut PgConnection,
    artist: Uuid,
) -> Result<Vec<(Uuid, Option<parse::Entry>)>> {
    let files: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "WITH songs AS (
             SELECT t.id FROM entity_specs a JOIN entities t ON t.parent_id=a.id
             WHERE a.kind='album' AND a.primary_artist_id=$1
             UNION SELECT entity_id FROM item_credits WHERE credit_type='artist' AND artist_id=$1
         )
         SELECT DISTINCT f.id,f.library_path_id,f.path FROM songs s
         JOIN entity_files x ON x.entity_id=s.id
         JOIN library_files f ON f.id=x.file_id AND f.status='ok' AND f.class='primary'
           AND NOT f.inspection_pending AND NOT f.rescan_needed
         ORDER BY f.library_path_id,f.path",
    )
    .bind(artist)
    .fetch_all(&mut *conn)
    .await?;
    read(conn, files).await
}

/// Split a credit in another way, on all songs that show it.
pub async fn split_credit_again(
    pool: &PgPool,
    library: Uuid,
    songs: &[Uuid],
    parts: &[Credited],
) -> Result<()> {
    let mut conn = pool.acquire().await?;
    let files: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT DISTINCT f.id,f.library_path_id,f.path FROM entity_files x
         JOIN library_files f ON f.id=x.file_id AND f.status='ok' AND f.class='primary'
           AND NOT f.inspection_pending AND NOT f.rescan_needed
         WHERE x.entity_id=ANY($1) ORDER BY f.library_path_id,f.path",
    )
    .bind(songs)
    .fetch_all(&mut *conn)
    .await?;
    let entries = read(&mut conn, files).await?;
    catalog::split_again(&mut conn, library, songs, parts, &entries).await
}

/// Publish the songs of these albums again, after their artist changed.
pub async fn republish_albums(pool: &PgPool, library: Uuid, albums: &[Uuid]) -> Result<()> {
    let mut conn = pool.acquire().await?;
    let files: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT DISTINCT f.id,f.library_path_id,f.path FROM entities t
         JOIN entity_files x ON x.entity_id=t.id
         JOIN library_files f ON f.id=x.file_id AND f.status='ok' AND f.class='primary'
           AND NOT f.inspection_pending AND NOT f.rescan_needed
         WHERE t.parent_id=ANY($1) AND t.kind='track'
         ORDER BY f.library_path_id,f.path",
    )
    .bind(albums)
    .fetch_all(&mut *conn)
    .await?;
    let entries = read(&mut conn, files).await?;
    catalog::republish(&mut conn, library, &entries).await
}

/// Parse `(file, root, path)` rows again.
async fn read(
    conn: &mut PgConnection,
    files: Vec<(Uuid, Uuid, String)>,
) -> Result<Vec<(Uuid, Option<parse::Entry>)>> {
    let ids: Vec<Uuid> = files.iter().map(|file| file.0).collect();
    let mut saved = facts::load(conn, &ids).await?;
    let mut roots: BTreeMap<Uuid, Vec<(Uuid, String)>> = BTreeMap::new();
    for (id, root, path) in files {
        roots.entry(root).or_default().push((id, path));
    }
    let mut entries = Vec::new();
    for files in roots.values() {
        let ids: Vec<Uuid> = files.iter().map(|file| file.0).collect();
        let hints = deferred::sidecars(conn, &ids).await?;
        for (id, path) in files {
            let probe = saved.remove(id).map(|facts| facts.probe);
            // A file that no longer parses keeps its links.
            if let (Some(entry), _) = parse::identify(Kind::Music, path, &hints, probe.as_ref()) {
                entries.push((*id, Some(entry)));
            }
        }
    }
    Ok(entries)
}
