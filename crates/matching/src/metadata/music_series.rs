//! Ask for the MusicBrainz series of the albums, such as all volumes of a
//! compilation. `library::music_collections` keeps those that the library has
//! enough of.
use super::{checks, work::ACTIVE_LIBRARIES};
use crate::library::music_collections::{Sourced, Volume, save_sourced};
use anyhow::Result;
use heya_metadata_client::{Client, Uuid};
use sqlx::PgPool;
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

const JOB: &str = "album_series:1";
/// Records in one request, and the pause between two.
const BATCH: usize = 500;
const PAUSE: Duration = Duration::from_secs(1);
/// How long after a round the albums are looked through for new records.
const REST: Duration = Duration::from_secs(3600);
/// A new volume can come out at any time.
const AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub async fn run(pool: &PgPool, client: &Client) {
    loop {
        match round(pool, client).await {
            Ok(0) => {}
            Ok(changed) => {
                tracing::info!(target: "heya::metadata::music_series", changed, "series of albums from MusicBrainz")
            }
            // The service can be busy, or older than this request.
            Err(error) => {
                tracing::warn!(target: "heya::metadata::music_series", %error, "could not read the series of albums")
            }
        }
        tokio::time::sleep(REST).await;
    }
}

/// Ask for the records of all albums that were not asked for lately, those of the
/// series that the names have found first. Gives how many series changed.
async fn round(pool: &PgPool, client: &Client) -> Result<usize> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT e.id,d.value FROM {ACTIVE_LIBRARIES}
         JOIN entities e ON e.library_id=l.id AND e.kind='album' AND e.available
         JOIN entity_fields d ON d.field_type='detail' AND d.entity_id=e.id AND d.key IN ('musicbrainz','musicbrainz_release')
         WHERE l.kind='music'
         ORDER BY EXISTS(SELECT FROM music_collection_albums a WHERE a.album_id=e.id) DESC,e.id"
    )))
    .fetch_all(pool)
    .await?;
    let mut albums: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    let mut records: Vec<(Uuid, Vec<Uuid>)> = Vec::new();
    for (album, value) in rows {
        let Some(record) = super::tag_mbid(&value) else {
            continue;
        };
        if records.last().is_none_or(|(last, _)| *last != album) {
            records.push((album, Vec::new()));
        }
        if let Some((_, own)) = records.last_mut()
            && !own.contains(&record)
        {
            own.push(record);
            albums.entry(record).or_default().push(album);
        }
    }
    // An album is due again when its records are others.
    let known = checks::load(pool, JOB).await?;
    let state = |own: &[Uuid]| {
        let mut own = own.to_vec();
        own.sort_unstable();
        checks::stamp(own).to_string()
    };
    records.retain(|(album, own)| known.get(album).is_none_or(|(kept, _)| *kept != state(own)));
    drop(known);
    let mut changed = 0;
    // One series comes with each of its albums, always the same.
    let mut done = HashSet::new();
    let mut due = records.as_slice();
    while !due.is_empty() {
        let mut batch: Vec<Uuid> = Vec::new();
        let mut taken = 0;
        for (_, own) in due {
            if taken > 0 && batch.len() + own.len() > BATCH {
                break;
            }
            batch.extend(own.iter().take(BATCH));
            taken += 1;
        }
        let (now, later) = due.split_at(taken);
        due = later;
        let request = client.album_series(batch);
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
        let asked: Vec<_> = now.iter().map(|(id, own)| (*id, state(own))).collect();
        checks::save(pool, JOB, &asked, AGE).await?;
        tokio::time::sleep(PAUSE).await;
    }
    Ok(changed)
}
