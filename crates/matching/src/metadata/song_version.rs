//! A song whose matched recording has another length than its file, mostly by a
//! tag with the ID of another version. It takes a recording that was proposed
//! for it, or else the first of these that [`rules`] call clearly better: the
//! one at its place on the edition of its album; the one of its title there;
//! the one of the file's Deezer ID; the one other recording of its artist with
//! its title and length, on an album of the same title, or the one that
//! [`takes`] finds by the version that both name. A song with no such recording
//! stays matched and gets the note `version_differs`.
//!
//! No way leads a song off the album of its file, see [`may_move`].
//!
//! A tag is taken as wrong only with a second sign: the record names another
//! version than the file, or a Deezer ID stands beside the recording ID (those
//! tools searched by title), or the length is far off.
//!
//! Only songs that are queued for the job in the check rows in `steps` are looked at.
//! The queued state names the proposed recording, or is empty.

pub(super) mod crossed;
mod rules;
mod takes;

use super::{
    checks, evidence, hierarchy, snapshots,
    work::{self, Job},
    writer,
};
use crate::rounds;
use anyhow::Result;
use heya_metadata_client::{
    Client, Read, Submission, Uuid,
    api::{Detail, Link, LinkQuery, versions::same_cut},
};
use sqlx::PgPool;
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

const JOB: &str = "song_version:1";
const PAUSE: Duration = Duration::from_secs(60);
/// How often new matches that are far off are looked for.
const QUEUE: Duration = Duration::from_secs(10 * 60);
/// A second try for a recording that the service had yet to read.
const AGAIN: &str = "again ";
const AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const RETRY: Duration = Duration::from_secs(60 * 60);

pub(super) async fn run(pool: &PgPool, client: &Client) {
    let mut queued: Option<Instant> = None;
    loop {
        // New matches that are far off take their turn, also while others wait.
        if queued.is_none_or(|at| at.elapsed() >= QUEUE) {
            if let Err(error) = enqueue_far(pool).await {
                tracing::warn!(target: "heya::metadata::song_version", %error, "could not queue songs of another version");
            }
            queued = Some(Instant::now());
        }
        match pass(pool, client).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(target: "heya::metadata::song_version", %error, "could not move songs to their version")
            }
        }
        tokio::time::sleep(PAUSE).await;
    }
}

async fn pass(pool: &PgPool, client: &Client) -> Result<bool> {
    let due: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT entity_id,input_state FROM steps WHERE family='check' AND step=$1 AND due_at<=now()
         ORDER BY due_at,entity_id LIMIT 50",
    )
    .bind(JOB)
    .fetch_all(pool)
    .await?;
    let mut cache = hierarchy::EditionCache::default();
    for (song, state) in &due {
        let proposed = state.trim_start_matches(AGAIN).parse().ok();
        let mut next = state.clone();
        let wait = match settle(pool, client, *song, proposed, &mut cache).await {
            Ok(None) => AGE,
            // The first read of a recording only asks for it.
            Ok(Some(target)) if !state.starts_with(AGAIN) => {
                next = format!("{AGAIN}{target}");
                RETRY
            }
            Ok(Some(_)) => AGE,
            // The others would fail the same way: all stay due, as they were.
            Err(error) if work::away(&error) => return Err(error),
            Err(error) => {
                tracing::warn!(target: "heya::metadata::song_version", %error, %song, "could not move a song to its version");
                RETRY
            }
        };
        checks::save(pool, JOB, &[(*song, next)], wait).await?;
    }
    Ok(!due.is_empty())
}

/// Queue the songs of a judged album whose record has another length than the
/// file. One that was queued before keeps its turn.
pub(super) async fn enqueue(pool: &PgPool, album: Uuid) -> sqlx::Result<()> {
    let mut tx = crate::db::begin_unsynced(pool).await?;
    sqlx::query(
        "INSERT INTO steps(family,step,entity_id,input_state,due_at,waited)
         SELECT 'check',$1,t.id,'',now(),0 FROM album_editions a
         JOIN entities t ON t.parent_id=a.album_id AND t.kind='track' AND t.available
             AND t.duration_ms>0
         JOIN entity_metadata m ON m.entity_id=t.id AND m.match_state='ready'
         JOIN entity_fields l ON l.field_type='detail' AND l.entity_id=t.id AND l.key='record_length_ms'
         WHERE a.album_id=$2 AND a.state IN ('all','most')
           AND abs(t.duration_ms-l.value::bigint)>greatest(t.duration_ms/50,3000)
         ON CONFLICT(step,entity_id) WHERE family='check' DO NOTHING",
    )
    .bind(JOB)
    .bind(album)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Queue songs matched in the last day whose record has another length than the
/// file. Files of about thirty seconds are samples. A round looks at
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
        "INSERT INTO steps(family,step,entity_id,input_state,due_at,waited)
         SELECT 'check',$1,t.id,'',now(),0 FROM entity_metadata m {changed}
         JOIN entities t ON t.id=m.entity_id AND t.kind='track' AND t.available
             AND t.duration_ms>0 AND t.duration_ms NOT BETWEEN $2 AND $3
         JOIN entity_fields l ON l.field_type='detail' AND l.entity_id=t.id AND l.key='record_length_ms'
         WHERE m.refreshed_at>now()-interval '{window}' AND m.match_state='ready'
           AND abs(t.duration_ms-l.value::bigint)>greatest(t.duration_ms/50,3000)
         ON CONFLICT(step,entity_id) WHERE family='check' DO NOTHING"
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
    album_title: String,
    /// The title that the record of the album has.
    album_record: String,
    album_matched: bool,
    title: String,
    duration_ms: i64,
    record_title: String,
    record_note: String,
    record_ms: i64,
    /// The edition of the album, and whether it was judged to be the files'.
    edition: Option<Uuid>,
    judged: bool,
    disc: Option<String>,
    track: Option<String>,
    deezer: Option<String>,
    tagged: bool,
    concert: bool,
    /// Most songs of the album are off from their records in the same way.
    shifted: bool,
}

impl Song {
    async fn read(pool: &PgPool, id: Uuid) -> sqlx::Result<Option<Self>> {
        // A song that a person placed, chose or took back keeps its match.
        sqlx::query_as(
            "WITH tags AS (
                SELECT k.key,k.value FROM entity_files x
                JOIN file_details k ON k.file_id=x.file_id AND k.ordinal=0
                WHERE x.entity_id=$1
             )
             SELECT al.title AS album_title,
                coalesce(al.display_title,al.title) AS album_record,
                EXISTS (SELECT FROM entity_metadata am WHERE am.entity_id=al.id
                    AND am.match_state='ready' AND am.provider_entity_key IS NOT NULL)
                    AS album_matched,t.title,
                t.duration_ms::bigint AS duration_ms,l.value::bigint AS record_ms,
                coalesce(t.display_title,t.title) AS record_title,
                coalesce((SELECT v.value FROM entity_fields v
                    WHERE v.field_type='detail' AND v.entity_id=t.id AND v.key='record_version' LIMIT 1),'') AS record_note,
                a.record_id AS edition,coalesce(a.state IN ('all','most'),false) AS judged,
                (SELECT value FROM tags WHERE key='probe_music_tag_discnumber' LIMIT 1) AS disc,
                (SELECT value FROM tags WHERE key='probe_music_tag_tracknumber' LIMIT 1) AS track,
                (SELECT value FROM tags WHERE key='probe_music_tag_deezer_track_id'
                    LIMIT 1) AS deezer,
                EXISTS (SELECT FROM tags WHERE key IN ('probe_music_tag_musicbrainz_trackid',
                    'probe_format_tag_musicbrainz_trackid')) AS tagged,
                al.title ~* '\\mlive\\M' OR (SELECT count(*) FILTER (WHERE EXISTS (
                        SELECT FROM entity_fields v WHERE v.field_type='detail' AND v.entity_id=o.id
                            AND v.key='record_version' AND v.value ~* '^live'))*2>count(*)
                    FROM entities o WHERE o.parent_id=t.parent_id AND o.kind='track'
                        AND o.available) AS concert,
                (SELECT count(*)>=4 AND count(*) FILTER (WHERE (v.value::bigint-o.duration_ms)
                        *CASE WHEN l.value::bigint>t.duration_ms THEN 1 ELSE -1 END
                        BETWEEN 1501 AND 10000)*2>count(*)
                    FROM entities o JOIN entity_fields v ON v.field_type='detail' AND v.entity_id=o.id
                        AND v.key='record_length_ms'
                    WHERE o.parent_id=t.parent_id AND o.kind='track' AND o.available
                        AND o.duration_ms>0) AS shifted
             FROM entities t JOIN entity_metadata m ON m.entity_id=t.id
             JOIN entities al ON al.id=t.parent_id
             LEFT JOIN album_editions a ON a.album_id=t.parent_id
             JOIN entity_fields l ON l.field_type='detail' AND l.entity_id=t.id AND l.key='record_length_ms'
             WHERE t.id=$1 AND t.available AND t.duration_ms>0 AND m.match_state='ready'
               AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
               AND NOT EXISTS (SELECT FROM entity_files x
                   JOIN file_details d ON d.file_id=x.file_id AND d.key='assigned'
                   WHERE x.entity_id=t.id)",
        )
        .bind(id)
        .fetch_optional(pool)
        .await
    }

    /// The tracks of the edition that the album was compared with.
    async fn tracks(&self, client: &Client) -> Result<Vec<Link>> {
        match self.edition {
            Some(release) => tracks(client, release).await,
            None => Ok(Vec::new()),
        }
    }

    fn file(&self) -> rules::File<'_> {
        rules::File {
            title: &self.title,
            album: &self.album_title,
            duration_ms: self.duration_ms,
            record_title: &self.record_title,
            record_note: &self.record_note,
            record_ms: self.record_ms,
            concert: self.concert,
        }
    }

    /// The disc and position that the file says it has.
    fn place(&self) -> Option<(i32, i32)> {
        let number = |text: &Option<String>| {
            let text = text.as_deref()?.trim();
            text.split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse::<i32>()
                .ok()
        };
        Some((number(&self.disc).unwrap_or(1), number(&self.track)?))
    }
}

/// Move one song. Returns the recording when it was not bound yet.
async fn settle(
    pool: &PgPool,
    client: &Client,
    id: Uuid,
    proposed: Option<Uuid>,
    cache: &mut hierarchy::EditionCache,
) -> Result<Option<Uuid>> {
    let song = Song::read(pool, id).await?;
    let Some(song) = song.filter(|s| !same_cut(s.duration_ms, s.record_ms)) else {
        return Ok(None);
    };
    let job = Job::find(pool, id).await?;
    let found = match proposed {
        Some(target) => {
            let listed = song.tracks(client).await?;
            may_move(client, &song, &listed, target, &job)
                .await?
                .then_some(target)
        }
        None => better(pool, client, &song, &job).await?,
    };
    let Some(target) = found else {
        sqlx::query(
            "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
             VALUES('detail',$1,'match_note',0,'version_differs') ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .execute(pool)
        .await?;
        return Ok(None);
    };
    if job.provider == Some(target) {
        return Ok(None);
    }
    let Some(mut wanted) =
        evidence::load(&mut *pool.acquire().await?, id, job.language.as_deref()).await?
    else {
        return Ok(None);
    };
    // The file chose the recording, so no tagged ID is a claim.
    wanted.ids.clear();
    snapshots::initial(pool, client, &job, target, &wanted, cache).await?;
    if Job::find(pool, id).await?.provider != Some(target) {
        return Ok(Some(target));
    }
    tracing::info!(target: "heya::metadata::song_version", song=%id, recording=%target, "moved a song to the version of its file");
    Ok(None)
}

/// The tracks of a release, whether MusicBrainz or a store listed them.
async fn tracks(client: &Client, release: Uuid) -> Result<Vec<Link>> {
    let mut links = Vec::new();
    for relation in ["track", "store_track"] {
        for offset in (0..1000).step_by(100) {
            let query = LinkQuery {
                relation: Some(relation.into()),
                offset: Some(offset),
                limit: Some(100),
                ..Default::default()
            };
            let page = client.links(release, &query).await?;
            links.extend(page.links);
            if page.next.is_none() {
                break;
            }
        }
    }
    Ok(links)
}

/// Whether a song may move to a recording. Each way that finds one asks this.
///
/// An album in order is worth more than the exact take: a song whose record is
/// on the album of its file moves only to another one there. A record that
/// names another version than the file has no such place to keep.
async fn may_move(
    client: &Client,
    song: &Song,
    listed: &[Link],
    id: Uuid,
    job: &Job,
) -> Result<bool> {
    let Some(present) = job.provider else {
        return Ok(false);
    };
    let language = heya_metadata_client::api::locale(job.language.as_deref());
    let Read::Found { value, .. } = client.record(id, language, None).await? else {
        return Ok(false);
    };
    let Detail::Recording(record) = &value.record.detail else {
        return Ok(false);
    };
    let title = &value.record.title;
    let note = record.disambiguation.as_deref().and_then(writer::clean);
    if !record
        .duration_ms
        .is_some_and(|ms| song.file().better(title, note.unwrap_or_default(), ms))
    {
        return Ok(false);
    }
    if song.file().holds_other() {
        return Ok(true);
    }
    // Nobody knows what stands on an album without a match.
    if !song.album_matched {
        return Ok(false);
    }
    // The album has the title of its files and that of its record.
    let titles = [&song.album_title, &song.album_record];
    let place = |id: Uuid, titled: Option<bool>| takes::Place {
        listed: listed.iter().any(|link| link.entity_id == Some(id)),
        titled,
    };
    let to = client.versions(present, title, parts(title).0).await?;
    let to = to.recordings.iter().find(|r| r.id == id);
    let to = to.map(|r| titles.iter().any(|title| takes::on_album(r, title)));
    let held = &song.record_title;
    let from = client.versions(id, held, parts(held).0).await?;
    let from = from.recordings.iter().find(|r| r.id == present);
    let from = from.map(|r| titles.iter().any(|title| takes::near_album(r, title)));
    Ok(!takes::leaves(place(present, from), place(id, to)))
}

/// The first recording that is clearly better for the file than the one it has.
async fn better(pool: &PgPool, client: &Client, song: &Song, job: &Job) -> Result<Option<Uuid>> {
    let differs = song.file().disagrees();
    let searched = song.tagged && song.deezer.is_some();
    let far = (song.duration_ms - song.record_ms).abs() > (song.duration_ms / 10).max(10_000);
    // Without a second sign only the album's own judgement speaks against a tag.
    if !(differs || searched || far || song.judged) {
        return Ok(None);
    }
    // Another master, or cut silence, shifts a whole album.
    let off = (song.duration_ms - song.record_ms).abs();
    if !differs && song.shifted && (1_501..=10_000).contains(&off) {
        return Ok(None);
    }
    let mut tried: HashSet<Uuid> = job.provider.into_iter().collect();
    let listed = song.tracks(client).await?;
    let recordings = || {
        listed
            .iter()
            .filter(|link| link.target.as_ref().is_some_and(|t| t.kind == "recording"))
    };
    let at_place = recordings().filter(|link| {
        song.place().is_some_and(|(disc, track)| {
            link.medium.unwrap_or(1) == disc && link.position == Some(track)
        })
    });
    for id in at_place.filter_map(|link| link.entity_id) {
        if tried.insert(id) && may_move(client, song, &listed, id, job).await? {
            return Ok(Some(id));
        }
    }
    // A version word or the album's own judgement allows any place on it.
    if differs || (song.judged && !searched) {
        let stem = letters(parts(&song.title).0);
        let named: HashSet<Uuid> = recordings()
            .filter(|link| {
                letters(parts(&link.title).0) == stem
                    && link
                        .duration_ms
                        .is_some_and(|ms| same_cut(song.duration_ms, ms))
            })
            .filter_map(|link| link.entity_id)
            .collect();
        let mut fitting = Vec::new();
        for id in named {
            if tried.insert(id) && may_move(client, song, &listed, id, job).await? {
                fitting.push(id);
            }
        }
        if let [only] = fitting.as_slice() {
            return Ok(Some(*only));
        }
    }
    if (differs || searched)
        && let Some(id) = by_deezer(pool, client, song, job).await?
        && tried.insert(id)
        && same_artist(client, song, job.provider, id).await?
        && may_move(client, song, &listed, id, job).await?
    {
        return Ok(Some(id));
    }
    let usual = differs || (far && !searched);
    if (usual || far)
        && let Some(id) = other_version(client, song, job.provider, usual).await?
        && tried.insert(id)
        && may_move(client, song, &listed, id, job).await?
    {
        return Ok(Some(id));
    }
    Ok(None)
}

/// Whether a recording is by the artist of the one the song has.
async fn same_artist(
    client: &Client,
    song: &Song,
    present: Option<Uuid>,
    id: Uuid,
) -> Result<bool> {
    let Some(present) = present else {
        return Ok(false);
    };
    let found = client
        .versions(present, &song.title, parts(&song.title).0)
        .await?;
    Ok(found.recordings.iter().any(|r| r.id == id))
}

/// The recording of the file's own Deezer ID, when the service knows it.
async fn by_deezer(pool: &PgPool, client: &Client, song: &Song, job: &Job) -> Result<Option<Uuid>> {
    let Some(deezer) = song.deezer.clone() else {
        return Ok(None);
    };
    let Some(mut wanted) =
        evidence::load(&mut *pool.acquire().await?, job.id, job.language.as_deref()).await?
    else {
        return Ok(None);
    };
    wanted.ids.clear();
    wanted.ids.insert("deezer".into(), deezer);
    Ok(match client.discover(&wanted).await {
        Ok(Submission::Complete(decision)) => decision.entity_id,
        // Asked now; the next comparison of the album finds it.
        Ok(Submission::Pending(_)) => None,
        Err(error) => {
            let error = anyhow::Error::from(error);
            if work::away(&error) {
                return Err(error);
            }
            tracing::debug!(target: "heya::metadata::song_version", %error, "could not look up a Deezer track");
            None
        }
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
/// Else, or when the `usual` way is closed, the one that [`takes`] finds.
async fn other_version(
    client: &Client,
    song: &Song,
    present: Option<Uuid>,
    usual: bool,
) -> Result<Option<Uuid>> {
    let Some(present) = present else {
        return Ok(None);
    };
    let (stem, versions) = parts(&song.title);
    let found = client.versions(present, &song.title, stem).await?;
    let fitting = found
        .recordings
        .iter()
        .filter(|r| r.length_ms.is_some_and(|ms| same_cut(song.duration_ms, ms)))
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
    if usual
        && let [only] = takes::joined(fitting).as_slice()
        && let Some(one) = only.iter().find(|r| takes::on_album(r, &song.album_title))
    {
        return Ok(Some(one.id));
    }
    let Some(one) = takes::take(&song.file(), &found.recordings) else {
        return Ok(None);
    };
    Ok(shares_artist(client, present, one.id)
        .await?
        .then_some(one.id))
}

/// Whether two recordings have an artist in common who has a name. The
/// stand-ins of MusicBrainz, such as `[unknown]`, are nobody.
async fn shares_artist(client: &Client, one: Uuid, other: Uuid) -> Result<bool> {
    let (one, other) = (artists(client, one).await?, artists(client, other).await?);
    Ok(!one.is_disjoint(&other))
}

async fn artists(client: &Client, recording: Uuid) -> Result<HashSet<Uuid>> {
    let query = LinkQuery {
        relation: Some("artist_credit".into()),
        limit: Some(100),
        ..Default::default()
    };
    Ok(client
        .links(recording, &query)
        .await?
        .links
        .into_iter()
        .filter(|link| !link.title.starts_with('[') && link.title != "Various Artists")
        .filter_map(|link| link.entity_id)
        .collect())
}
