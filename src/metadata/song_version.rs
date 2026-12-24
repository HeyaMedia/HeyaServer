//! A song whose matched recording has another length than its file, mostly by a
//! tag that names another version. It takes the recording that the edition
//! chosen for its album has at its place, or one that was proposed for it.
//!
//! Only songs that are queued for the job in `background_checks` are looked at.
//! The queued state names the proposed recording, or is empty for the edition.

use super::{checks, evidence, hierarchy, listed, snapshots, work::Job};
use anyhow::Result;
use heya_metadata_client::{Client, Uuid};
use sqlx::PgPool;
use std::{collections::HashSet, time::Duration};

const JOB: &str = "song_version:1";
const PAUSE: Duration = Duration::from_secs(60);
const AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const RETRY: Duration = Duration::from_secs(60 * 60);

pub(super) async fn run(pool: &PgPool, client: &Client) {
    loop {
        match pass(pool, client).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, "could not move songs to their version"),
        }
        tokio::time::sleep(PAUSE).await;
    }
}

async fn pass(pool: &PgPool, client: &Client) -> Result<bool> {
    let due: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT entity_id,state FROM background_checks WHERE job=$1 AND due_at<=now()
         ORDER BY due_at,entity_id LIMIT 50",
    )
    .bind(JOB)
    .fetch_all(pool)
    .await?;
    let mut cache = hierarchy::EditionCache::default();
    for (song, state) in &due {
        let proposed = state.parse().ok();
        let wait = match settle(pool, client, *song, proposed, &mut cache).await {
            Ok(()) => AGE,
            Err(error) => {
                tracing::warn!(%error, %song, "could not move a song to its version");
                RETRY
            }
        };
        checks::save(pool, JOB, &[(*song, state.clone())], wait).await?;
    }
    Ok(!due.is_empty())
}

/// Queue the songs of a judged album whose record has another length than the
/// file. One that was queued before keeps its turn.
pub(super) async fn enqueue(pool: &PgPool, album: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO background_checks(job,entity_id,state,due_at,waited)
         SELECT $1,t.id,'',now(),0 FROM album_editions a
         JOIN entities t ON t.parent_id=a.album_id AND t.kind='track' AND t.available
             AND t.duration_ms>0
         JOIN entity_metadata m ON m.entity_id=t.id AND m.match_state='ready'
         JOIN entities_details l ON l.entity_id=t.id AND l.key='record_length_ms'
         WHERE a.album_id=$2 AND a.state IN ('all','most')
           AND abs(t.duration_ms-l.value::bigint)>greatest(t.duration_ms/50,3000)
         ON CONFLICT(job,entity_id) DO NOTHING",
    )
    .bind(JOB)
    .bind(album)
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Song {
    album: Uuid,
    title: String,
    duration_ms: i64,
    record_ms: i64,
}

/// A length within three seconds or 2%, whichever is more.
fn fits(ours: i64, theirs: i64) -> bool {
    (ours - theirs).abs() <= (ours / 50).max(3_000)
}

async fn settle(
    pool: &PgPool,
    client: &Client,
    id: Uuid,
    proposed: Option<Uuid>,
    cache: &mut hierarchy::EditionCache,
) -> Result<()> {
    // A song that a person placed or chose keeps its match.
    let song: Option<Song> = sqlx::query_as(
        "SELECT t.parent_id AS album,t.title,t.duration_ms::bigint AS duration_ms,
                l.value::bigint AS record_ms
         FROM entities t JOIN entity_metadata m ON m.entity_id=t.id
         JOIN entities_details l ON l.entity_id=t.id AND l.key='record_length_ms'
         WHERE t.id=$1 AND t.available AND t.duration_ms>0 AND m.match_state='ready'
           AND m.review_choice_key IS NULL AND NOT EXISTS (SELECT FROM entity_files x
               JOIN library_files_details d ON d.file_id=x.file_id AND d.key='assigned'
               WHERE x.entity_id=t.id)",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some(song) = song.filter(|s| !fits(s.duration_ms, s.record_ms)) else {
        return Ok(());
    };
    let target = match proposed {
        Some(target) => target,
        None => match in_edition(pool, client, &song).await? {
            Some(target) => target,
            None => return Ok(()),
        },
    };
    let job = Job::find(pool, id).await?;
    if job.provider == Some(target) {
        return Ok(());
    }
    let Some(mut wanted) =
        evidence::load(&mut *pool.acquire().await?, id, job.language.as_deref()).await?
    else {
        return Ok(());
    };
    // The file chose the recording, so no tagged ID is a claim.
    wanted.ids.clear();
    snapshots::initial(pool, client, &job, target, &wanted, cache).await?;
    tracing::info!(song=%id, recording=%target, "moved a song to the version of its file");
    Ok(())
}

/// The one recording on the album's chosen edition with the song's title, its
/// version included, and its length.
async fn in_edition(pool: &PgPool, client: &Client, song: &Song) -> Result<Option<Uuid>> {
    let album: Option<String> = sqlx::query_scalar(
        "SELECT m.document_key FROM entity_metadata m JOIN album_editions a ON a.album_id=m.entity_id
         WHERE m.entity_id=$1 AND m.match_state='ready' AND a.state IN ('all','most')",
    )
    .bind(song.album)
    .fetch_optional(pool)
    .await?
    .flatten();
    let Some(document) = album else {
        return Ok(None);
    };
    let lists = hierarchy::track_list(pool, client, song.album, &document, None).await?;
    let [list] = lists.as_slice() else {
        return Ok(None);
    };
    let title = listed::key(&song.title).0;
    let found: HashSet<Uuid> = list
        .iter()
        .filter(|link| {
            link.target.as_ref().is_some_and(|t| t.kind == "recording")
                && link
                    .duration_ms
                    .is_some_and(|ms| fits(song.duration_ms, ms))
                && std::iter::once(&link.title)
                    .chain(link.titles.values())
                    .any(|theirs| listed::key(theirs).0 == title)
        })
        .filter_map(|link| link.entity_id)
        .collect();
    Ok(match found.len() {
        1 => found.into_iter().next(),
        _ => None,
    })
}
