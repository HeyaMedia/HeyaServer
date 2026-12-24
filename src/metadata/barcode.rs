//! An album without a match whose files name a barcode. The releases with that
//! code are compared with the files here, more strictly than a lookup: the
//! artist must agree and every file must have its own song at its length. A
//! barcode alone never decides.

use super::{album_editions, checks, evidence, storefront::plain, work::Job};
use anyhow::Result;
use heya_metadata_client::{
    Client, Uuid,
    api::{BarcodeRelease, EditionSong},
};
use sqlx::PgPool;
use std::{collections::HashSet, time::Duration};

const JOB: &str = "album_barcode:1";
const PAUSE: Duration = Duration::from_secs(60);
const AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const RETRY: Duration = Duration::from_secs(60 * 60);

pub(super) async fn run(pool: &PgPool, client: &Client) {
    loop {
        match pass(pool, client).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, "could not match albums by barcode"),
        }
        tokio::time::sleep(PAUSE).await;
    }
}

async fn pass(pool: &PgPool, client: &Client) -> Result<bool> {
    sqlx::query(
        "INSERT INTO background_checks(job,entity_id,state,due_at,waited)
         SELECT $1,e.id,'',now(),0 FROM entity_metadata m JOIN entities e ON e.id=m.entity_id
         WHERE e.kind='album' AND e.available AND m.provider_entity_key IS NULL
           AND m.match_state IN ('needs_review','no_match') AND m.review_choice_key IS NULL
           AND m.dismissed_fingerprint IS NULL
           AND EXISTS (SELECT FROM entities t JOIN entity_files f ON f.entity_id=t.id
               JOIN library_files_details d ON d.file_id=f.file_id
                 AND d.key='probe_music_tag_barcode'
               WHERE t.parent_id=e.id AND t.available)
         ON CONFLICT DO NOTHING",
    )
    .bind(JOB)
    .execute(pool)
    .await?;
    let due: Vec<Uuid> = sqlx::query_scalar(
        "SELECT entity_id FROM background_checks WHERE job=$1 AND due_at<=now()
         ORDER BY due_at,entity_id LIMIT 50",
    )
    .bind(JOB)
    .fetch_all(pool)
    .await?;
    for &album in &due {
        let wait = match check(pool, client, album).await {
            Ok(()) => AGE,
            Err(error) => {
                tracing::warn!(%error, %album, "could not match an album by barcode");
                RETRY
            }
        };
        checks::save(pool, JOB, &[(album, String::new())], wait).await?;
    }
    Ok(!due.is_empty())
}

async fn check(pool: &PgPool, client: &Client, album: Uuid) -> Result<()> {
    let job = match Job::find(pool, album).await {
        Ok(job) => job,
        Err(sqlx::Error::RowNotFound) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !matches!(job.match_state.as_str(), "needs_review" | "no_match") {
        return Ok(());
    }
    let Some(code) = evidence::barcode(&mut *pool.acquire().await?, album).await? else {
        return Ok(());
    };
    let artist: String = sqlx::query_scalar(
        "SELECT p.title FROM entities e JOIN entities p ON p.id=e.parent_id WHERE e.id=$1",
    )
    .bind(album)
    .fetch_one(pool)
    .await?;
    let songs: Vec<(String, Option<i64>)> = sqlx::query_as(
        "SELECT title,duration_ms FROM entities WHERE parent_id=$1 AND kind='track' AND available",
    )
    .bind(album)
    .fetch_all(pool)
    .await?;
    if songs.is_empty() {
        return Ok(());
    }
    let mut fitting = Vec::new();
    for release in client.barcode(&code).await?.releases {
        if !credited(&artist, &release) {
            continue;
        }
        let found = client.editions(release.id, songs.len()).await?;
        let Some(edition) = found.editions.into_iter().find(|e| e.id == release.id) else {
            continue;
        };
        if holds(&songs, &edition.songs) {
            fitting.push((release, edition.songs));
        }
    }
    let Some((first, list)) = fitting.first() else {
        return Ok(());
    };
    let titles = |songs: &[EditionSong]| songs.iter().map(|s| plain(&s.title)).collect::<Vec<_>>();
    let target = if fitting.len() == 1 {
        first.id
    } else {
        let same = fitting
            .iter()
            .all(|(release, songs)| release.group == first.group && titles(songs) == titles(list));
        match first.group {
            Some(group) if same => group,
            _ => return Ok(()),
        }
    };
    if album_editions::rebind(pool, client, &job, target).await? {
        tracing::info!(%album, record = %target, "matched an album by its barcode and songs");
    }
    Ok(())
}

/// Whether one of the release's artists, or its whole credit, is a name in the
/// tag or starts with one as a whole word.
fn credited(tag: &str, release: &BarcodeRelease) -> bool {
    let words = |name: &str| {
        name.split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect::<Vec<_>>()
    };
    let whole = release.artists.join(" ");
    let names: Vec<_> = release
        .artists
        .iter()
        .map(String::as_str)
        .chain([whole.as_str()])
        .map(words)
        .collect();
    std::iter::once(tag)
        .chain(tag.split(';'))
        .map(words)
        .any(|ours| !ours.is_empty() && names.iter().any(|theirs| theirs.starts_with(&ours)))
}

/// Whether every file has its own song, by title and by length within a tenth.
fn holds(ours: &[(String, Option<i64>)], theirs: &[EditionSong]) -> bool {
    let mut used = HashSet::new();
    ours.iter().all(|(title, length)| {
        let Some(length) = *length else {
            return false;
        };
        let closest = theirs
            .iter()
            .enumerate()
            .filter(|(at, song)| {
                !used.contains(at) && album_editions::same_title(title, &song.title)
            })
            .filter_map(|(at, song)| Some(((song.duration_ms? - length).abs(), at)))
            .min();
        match closest {
            Some((off, at)) if off <= length / 10 => used.insert(at),
            _ => false,
        }
    })
}
