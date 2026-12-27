//! Ask for the MusicBrainz series of the albums, such as all volumes of a
//! compilation. `library::music_collections` keeps those that the library has
//! enough of.
use super::work::ACTIVE_LIBRARIES;
use crate::library::music_collections::{Sourced, Volume, save_sourced};
use anyhow::Result;
use heya_metadata_client::{Client, Uuid};
use sqlx::PgPool;
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

/// Records in one request, and the pause between two.
const BATCH: usize = 500;
const PAUSE: Duration = Duration::from_secs(1);
/// How long after a round the albums are looked through for new records.
const REST: Duration = Duration::from_secs(3600);
/// A new volume can come out at any time. A restart asks again too.
const AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub(crate) async fn run(pool: &PgPool, client: &Client) {
    let mut asked: HashMap<Uuid, Instant> = HashMap::new();
    loop {
        match round(pool, client, &mut asked).await {
            Ok(0) => {}
            Ok(changed) => tracing::info!(changed, "series of albums from MusicBrainz"),
            // The service can be busy, or older than this request.
            Err(error) => tracing::warn!(%error, "could not read the series of albums"),
        }
        tokio::time::sleep(REST).await;
    }
}

/// Ask for all records that were not asked for lately, those of the series that
/// the names have found first. Gives how many series
/// changed.
async fn round(
    pool: &PgPool,
    client: &Client,
    asked: &mut HashMap<Uuid, Instant>,
) -> Result<usize> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT e.id,d.value FROM {ACTIVE_LIBRARIES}
         JOIN entities e ON e.library_id=l.id AND e.kind='album' AND e.available
         JOIN entities_details d ON d.entity_id=e.id AND d.key IN ('musicbrainz','musicbrainz_release')
         WHERE l.kind='music'
         ORDER BY EXISTS(SELECT FROM music_collection_albums a WHERE a.album_id=e.id) DESC,e.id"
    )))
    .fetch_all(pool)
    .await?;
    let mut albums: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    let mut due = Vec::new();
    for (album, value) in rows {
        let Some(record) = super::tag_mbid(&value) else {
            continue;
        };
        let holders = albums.entry(record).or_default();
        if holders.is_empty() && asked.get(&record).is_none_or(|at| at.elapsed() >= AGE) {
            due.push(record);
        }
        if !holders.contains(&album) {
            holders.push(album);
        }
    }
    let mut changed = 0;
    // One series comes with each of its albums, always the same.
    let mut done = HashSet::new();
    for batch in due.chunks(BATCH) {
        let request = client.album_series(batch.to_vec());
        for series in tokio::time::timeout(Duration::from_secs(30), request).await?? {
            if !done.insert(series.id) {
                continue;
            }
            let volumes = series.albums.into_iter().map(|album| Volume {
                record: album.id,
                title: album.title,
                year: album.year,
                number: album.number,
                albums: albums.get(&album.id).cloned().unwrap_or_default(),
            });
            let sourced = Sourced {
                id: series.id,
                title: series.title,
                volumes: volumes.collect(),
            };
            changed += usize::from(save_sourced(pool, sourced).await?);
        }
        let now = Instant::now();
        asked.extend(batch.iter().map(|record| (*record, now)));
        tokio::time::sleep(PAUSE).await;
    }
    Ok(changed)
}
