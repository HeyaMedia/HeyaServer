//! A song whose matched recording has another length than its file, mostly by a
//! tag that names another version. It takes the recording that the edition
//! chosen for its album has at its place, or one that was proposed for it. One
//! that is far off may also take the one other recording of its artist that is
//! its title, version and length, on an album of the same title. A song with no
//! such recording stays matched and gets the note `version_differs`.
//!
//! Only songs that are queued for the job in `background_checks` are looked at.
//! The queued state names the proposed recording, or is empty.

use super::{
    checks, evidence, hierarchy, listed, snapshots,
    work::{self, Job},
};
use crate::rounds;
use anyhow::Result;
use heya_metadata_client::{Client, Uuid};
use sqlx::PgPool;
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

const JOB: &str = "song_version:1";
const PAUSE: Duration = Duration::from_secs(60);
/// How often new matches that are far off are looked for.
const QUEUE: Duration = Duration::from_secs(10 * 60);
const AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const RETRY: Duration = Duration::from_secs(60 * 60);

pub(super) async fn run(pool: &PgPool, client: &Client) {
    let mut queued: Option<Instant> = None;
    loop {
        // New matches that are far off take their turn, also while others wait.
        if queued.is_none_or(|at| at.elapsed() >= QUEUE) {
            if let Err(error) = enqueue_far(pool).await {
                tracing::warn!(%error, "could not queue songs of another version");
            }
            queued = Some(Instant::now());
        }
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
            // The others would fail the same way: all stay due, as they were.
            Err(error) if work::away(&error) => return Err(error),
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

/// Queue songs matched in the last day whose record is more than a tenth and
/// ten seconds off. Files of about thirty seconds are samples. A round looks at
/// the songs that were matched, edited or probed since the one before; once a
/// day all songs matched in the last 25 hours are read, for what that missed.
async fn enqueue_far(pool: &PgPool) -> sqlx::Result<()> {
    let round = rounds::since(pool, "far_songs").await?;
    let (changed, window) = match round.since {
        Some(_) => (
            "JOIN (SELECT entity_id FROM entity_metadata
                     WHERE refreshed_at>=$4::timestamptz-interval '10 minutes'
                 UNION SELECT e.id FROM libraries l
                     JOIN entities e ON e.library_id=l.id AND e.changed_at>=$4
                     WHERE l.removed_at IS NULL AND l.kind='music' AND e.kind='track'
                 UNION SELECT s.entity_id FROM library_files f
                     JOIN entity_files s ON s.file_id=f.id
                     WHERE f.class='primary' AND f.probed_at>=$4) c ON c.entity_id=m.entity_id",
            "1 hour",
        ),
        None => ("", "25 hours"),
    };
    let sql = format!(
        "INSERT INTO background_checks(job,entity_id,state,due_at,waited)
         SELECT $1,t.id,'',now(),0 FROM entity_metadata m {changed}
         JOIN entities t ON t.id=m.entity_id AND t.kind='track' AND t.available
             AND t.duration_ms>0 AND t.duration_ms NOT BETWEEN $2 AND $3
         JOIN entities_details l ON l.entity_id=t.id AND l.key='record_length_ms'
         WHERE m.refreshed_at>now()-interval '{window}' AND m.match_state='ready'
           AND abs(t.duration_ms-l.value::bigint)>greatest(t.duration_ms/10,10000)
         ON CONFLICT(job,entity_id) DO NOTHING"
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(JOB)
        .bind(25_000_i64)
        .bind(35_000_i64);
    if let Some(since) = round.since {
        query = query.bind(since);
    }
    query.execute(pool).await?;
    round.finish(pool).await
}

#[derive(sqlx::FromRow)]
struct Song {
    album: Uuid,
    album_title: String,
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
        "SELECT t.parent_id AS album,al.title AS album_title,t.title,t.duration_ms::bigint AS duration_ms,
                l.value::bigint AS record_ms
         FROM entities t JOIN entity_metadata m ON m.entity_id=t.id
         JOIN entities al ON al.id=t.parent_id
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
    let job = Job::find(pool, id).await?;
    let found = match proposed {
        Some(target) => Some(target),
        None => match in_edition(pool, client, &song).await? {
            Some(target) => Some(target),
            None => other_version(client, &song, job.provider).await?,
        },
    };
    let Some(target) = found else {
        sqlx::query(
            "INSERT INTO entities_details(entity_id,key,ordinal,value)
             VALUES($1,'match_note',0,'version_differs') ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .execute(pool)
        .await?;
        return Ok(());
    };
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

/// The title before its versions, and what those name. Guests and the words
/// that stand for the usual version name none.
fn parts(title: &str) -> (&str, Vec<String>) {
    const USUAL: [&str; 6] = [
        "originalmix",
        "original",
        "albumversion",
        "explicit",
        "clean",
        "remastered",
    ];
    let mut stem = title.trim();
    let mut versions = Vec::new();
    loop {
        let open = match stem.chars().last() {
            Some(')') => stem.rfind('(').map(|at| (at, 1)),
            Some(']') => stem.rfind('[').map(|at| (at, 1)),
            _ => stem.rfind(" - ").map(|at| (at, 3)),
        };
        let Some((at, width)) = open.filter(|(at, _)| !stem[..*at].trim().is_empty()) else {
            return (stem, versions);
        };
        let named = letters(&stem[at + width..]);
        let guest = ["feat", "ft", "with"]
            .iter()
            .any(|word| named.starts_with(word));
        if !named.is_empty() && !guest && !USUAL.contains(&named.as_str()) {
            versions.push(named);
        }
        stem = stem[..at].trim_end();
    }
}

fn letters(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The one other recording of the artist with the song's title, every version
/// its title names and its length, on an album with the title of the song's.
/// Only a song that is far off asks.
async fn other_version(
    client: &Client,
    song: &Song,
    present: Option<Uuid>,
) -> Result<Option<Uuid>> {
    let far = (song.duration_ms - song.record_ms).abs() > (song.duration_ms / 10).max(10_000);
    let Some(present) = present.filter(|_| far) else {
        return Ok(None);
    };
    let (stem, versions) = parts(&song.title);
    let album = letters(parts(&song.album_title).0);
    let found = client.versions(present, &song.title, stem).await?;
    let mut fitting: Vec<_> = found
        .recordings
        .iter()
        .filter(|r| r.length_ms.is_some_and(|ms| fits(song.duration_ms, ms)))
        .filter(|r| {
            let (theirs, _) = parts(&r.title);
            let named = letters(&format!(
                "{} {}",
                r.title,
                r.disambiguation.as_deref().unwrap_or_default()
            ));
            letters(theirs) == letters(stem) && versions.iter().all(|v| named.contains(v))
        })
        .collect();
    // One recording entered twice counts once.
    fitting.dedup_by_key(|r| {
        (
            letters(&r.title),
            r.disambiguation.clone(),
            r.length_ms.map(|ms| ms / 3_000),
        )
    });
    Ok(match fitting.as_slice() {
        [only] if only.albums.iter().any(|a| letters(parts(a).0) == album) => Some(only.id),
        _ => None,
    })
}
