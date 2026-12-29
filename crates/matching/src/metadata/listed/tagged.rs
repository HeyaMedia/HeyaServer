//! A tagger that went by track position on another edition gives a file the
//! recording ID of another song. The ID contradicts the file when its recording
//! has an unrelated title, and either the lengths differ or the album lists
//! another recording of exactly the file's title. Such an ID is remembered as
//! `musicbrainz_rejected`, and the song is matched again without it.
//!
//! Another title with the same length stays a match: that is how translated and
//! romanised titles look, and files whose title tag is the wrong one.

use super::{
    super::{
        PROVIDER_ORDINAL, checks, documents, hierarchy,
        kept::{self, Kept},
        snapshots,
        work::{self, ACTIVE_LIBRARIES, Job},
    },
    Pass, Song, base, key, recordings, unfeatured,
};
use anyhow::Result;
use futures_util::future::join_all;
use heya_metadata_client::{
    Client, Uuid,
    api::{Detail, Edition, Link, Record, versions::SAME_CUT_MS},
};
use sqlx::PgPool;
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    time::{Duration, Instant},
};

/// Albums checked side by side.
const ALBUMS: usize = 8;
const JOB: &str = "tagged_ids:2";
/// The state of the song and its album says when to check again.
const AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// A file agrees with its own recording almost to the second. An unrelated
/// title that is further off than this is of another song.
const EXACT: i64 = SAME_CUT_MS as i64;

/// Whether a title is in Latin letters. A translated or romanised title keeps
/// the usual leeway in length.
fn latin(title: &str) -> bool {
    !title.chars().any(|c| c.is_alphabetic() && c > '\u{24f}')
}

/// Track lists read for this check, by album.
pub(super) type Lists = HashMap<Uuid, Vec<Link>>;

/// Why a song does not take a record.
enum Refusal {
    /// The tagged ID contradicts the file.
    Contradicted(String),
    /// The song has refused this recording before.
    Again,
}

/// Whether every title of a record names another remixer than the file's.
fn another_remixer<'a>(
    file: &str,
    mut titles: impl Iterator<Item = &'a String>,
    album: &str,
) -> bool {
    titles.all(|title| heya_metadata_client::api::versions::other_names(file, title, album))
}

#[cfg(test)]
mod remixer_tests {
    use super::another_remixer;

    #[test]
    fn a_record_of_another_remixer_is_not_taken() {
        let refused = |file, titles: &[&str]| {
            let titles: Vec<String> = titles.iter().map(|title| (*title).into()).collect();
            another_remixer(file, titles.iter(), "")
        };
        assert!(refused("Song (Ian Carey remix)", &["Song (Nebbra remix)"]));
        assert!(!refused(
            "Song (Ian Carey remix)",
            &["Song (Nebbra remix)", "Song (Ian Carey Mix)"]
        ));
        assert!(!refused("Song (Ian Carey remix)", &["Song"]));
    }
}

fn letters_apart(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, c) in a.chars().enumerate() {
        let mut corner = row[0];
        row[0] = i + 1;
        for (j, d) in b.iter().enumerate() {
            let next = (row[j + 1] + 1)
                .min(row[j] + 1)
                .min(corner + usize::from(c != *d));
            corner = std::mem::replace(&mut row[j + 1], next);
        }
    }
    row[b.len()]
}

/// Whether two titles can name one song. This errs towards yes.
fn alike(local: &str, other: &str) -> bool {
    let (local, other) = (local.replace('&', " and "), other.replace('&', " and "));
    let (a, b) = (key(&local).0, key(&other).0);
    // A title of signs only says nothing.
    if a.is_empty() || b.is_empty() {
        return true;
    }
    let (one, two) = (base(&local), base(&other));
    if one == two || a.contains(&two) || b.contains(&one) {
        return true;
    }
    let words = |title: &str| {
        let text = unfeatured(title);
        let mut words: Vec<String> = text
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect();
        words.sort();
        words
    };
    let digits = |text: &str| {
        text.chars()
            .filter(char::is_ascii_digit)
            .collect::<String>()
    };
    // A spelling slip, but never another number.
    words(&local) == words(&other)
        || digits(&a) == digits(&b)
            && letters_apart(&a, &b) <= a.chars().count().min(b.chars().count()) / 8
}

fn titles(link: &Link) -> impl Iterator<Item = &String> {
    std::iter::once(&link.title).chain(link.titles.values())
}

/// The tracks of the song's album, or none while the album has no match.
async fn album_list<'a>(
    pool: &PgPool,
    client: &Client,
    album: Uuid,
    lists: &'a mut Lists,
) -> Result<&'a [Link]> {
    if let Entry::Vacant(place) = lists.entry(album) {
        let row: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT m.document_key,(SELECT d.value FROM entity_fields d
                 WHERE d.field_type='detail' AND d.entity_id=m.entity_id AND d.key='musicbrainz_release' AND d.ordinal<$2
                 ORDER BY d.ordinal LIMIT 1)
             FROM entity_metadata m
             WHERE m.entity_id=$1 AND m.match_state='ready' AND m.document_key IS NOT NULL",
        )
        .bind(album)
        .bind(PROVIDER_ORDINAL)
        .fetch_optional(pool)
        .await?;
        let links = match row {
            Some((document, release)) => {
                hierarchy::track_list(pool, client, album, &document, release.as_deref())
                    .await?
                    .concat()
            }
            None => Vec::new(),
        };
        place.insert(links);
    }
    Ok(lists.get(&album).map_or(&[], Vec::as_slice))
}

async fn refusal(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    record: &Record,
    lists: &mut Lists,
) -> Result<Option<Refusal>> {
    let Detail::Recording(recording) = &record.detail else {
        return Ok(None);
    };
    // A match made by hand stays.
    if job.review_choice_key.is_some() {
        return Ok(None);
    }
    let Some(mbid) = record.ids.get("musicbrainz") else {
        return Ok(None);
    };
    let (tag, again, edited): (Option<String>, bool, bool) = sqlx::query_as(
        "SELECT (SELECT lower(value) FROM entity_fields
                     WHERE field_type='detail' AND entity_id=$1 AND key='musicbrainz' AND ordinal=0),
                EXISTS (SELECT FROM entity_fields
                    WHERE field_type='detail' AND entity_id=$1 AND key='musicbrainz_rejected' AND value=$2),
                EXISTS (SELECT FROM entity_fields WHERE field_type='edit' AND entity_id=$1)",
    )
    .bind(job.id)
    .bind(mbid)
    .fetch_one(pool)
    .await?;
    let new = job.document_key.is_none();
    if edited || (!again && tag.is_none() && !new) {
        return Ok(None);
    }
    // Nor does a file that an administrator placed.
    let Some(song) = Song::read(pool, job.id).await? else {
        return Ok(None);
    };
    if again {
        return Ok(Some(Refusal::Again));
    }
    // A new match only: those that songs show already change in one reviewed
    // run over the library.
    let named = std::iter::once(&record.title)
        .chain(record.original_title.iter())
        .chain(&record.aliases);
    if new && another_remixer(&song.title, named, &song.album_title) {
        return Ok(Some(Refusal::Contradicted(mbid.clone())));
    }
    let Some(tag) = tag.filter(|tag| {
        // A merged recording answers the old ID under its new one.
        tag == mbid
            || record
                .evidence
                .contains_key(&format!("ids.musicbrainz.{tag}"))
    }) else {
        return Ok(None);
    };
    if std::iter::once(&record.title)
        .chain(record.original_title.iter())
        .chain(&record.aliases)
        .any(|title| alike(&song.title, title))
    {
        return Ok(None);
    }
    let links = album_list(pool, client, song.album, lists).await?;
    if recordings(links)
        .filter(|(id, _)| *id == record.id)
        .any(|(_, link)| titles(link).any(|title| alike(&song.title, title)))
    {
        return Ok(None);
    }
    let far = song
        .duration_ms
        .zip(recording.duration_ms)
        .is_some_and(|(a, b)| {
            let exact = latin(&song.title) && latin(&record.title);
            a > 0 && b > 0 && (!hierarchy::near(a, b) || exact && (a - b).abs() > EXACT)
        });
    let wanted = key(&song.title).0;
    let listed = || {
        recordings(links)
            .any(|(id, link)| id != record.id && titles(link).any(|title| key(title).0 == wanted))
    };
    Ok((far || listed()).then_some(Refusal::Contradicted(tag)))
}

/// Drop what the song shows. A contradicted ID is remembered, so that neither
/// a scan nor a later answer restores it, and the song is queued again. False
/// when the song changed meanwhile.
async fn apply(pool: &PgPool, job: &Job, record: &Record, refusal: Refusal) -> Result<bool> {
    let mut tx = pool.begin().await?;
    if !job.lock(&mut tx).await? {
        return Ok(false);
    }
    let queued = matches!(refusal, Refusal::Contradicted(_));
    if let Refusal::Contradicted(tag) = refusal {
        let mut wrong = vec![tag];
        wrong.extend(record.ids.get("musicbrainz").cloned());
        wrong.dedup();
        sqlx::query(
            "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
             SELECT 'detail',$1,'musicbrainz_rejected',
                    coalesce((SELECT max(ordinal)+1 FROM entity_fields
                        WHERE field_type='detail' AND entity_id=$1 AND key='musicbrainz_rejected'),0)
                        +(row_number() OVER (ORDER BY value))::integer-1,value
             FROM unnest($2::text[]) wrong(value) WHERE NOT EXISTS (SELECT FROM entity_fields r
                 WHERE r.field_type='detail' AND r.entity_id=$1 AND r.key='musicbrainz_rejected' AND r.value=wrong.value)",
        )
        .bind(job.id)
        .bind(&wrong)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM entity_fields
             WHERE field_type='detail' AND entity_id=$1 AND key='musicbrainz' AND ordinal=0 AND lower(value)=ANY($2)",
        )
        .bind(job.id)
        .bind(&wrong)
        .execute(&mut *tx)
        .await?;
    }
    snapshots::clear_projection(&mut tx, job.id).await?;
    // The delay lets the check finish the album first: a song that still shows
    // another's recording keeps that one from it.
    sqlx::query(
        "UPDATE entity_metadata SET provider_entity_key=NULL,document_key=NULL,refreshed_at=NULL,
            match_state=CASE WHEN $2 THEN 'queued' ELSE 'needs_review' END,
            next_retry_at=CASE WHEN $2 THEN now()+interval '2 minutes' END,
            last_error=CASE WHEN $2 THEN NULL ELSE 'tagged_id_contradicts' END,
            attempts=0,lookup_request_key=NULL,refresh_request_key=NULL,lookup_retry_key=$3
         WHERE entity_id=$1",
    )
    .bind(job.id)
    .bind(queued)
    .bind(Uuid::now_v7())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    tracing::info!(target: "heya::metadata::listed::tagged", song=%job.id, recording=%record.title, queued, "the tagged ID is of another song");
    Ok(true)
}

/// Whether a record about to be published is refused.
pub(in crate::metadata) async fn refused(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    record: &Record,
) -> Result<bool> {
    let refusal = match refusal(pool, client, job, record, &mut Lists::new()).await {
        Ok(refusal) => refusal,
        // The pass over matched songs comes back to it.
        Err(error) => {
            tracing::warn!(target: "heya::metadata::listed::tagged", %error, song=%job.id, "could not check a song's tagged ID");
            None
        }
    };
    let Some(refusal) = refusal else {
        return Ok(false);
    };
    apply(pool, job, record, refusal).await?;
    Ok(true)
}

/// The listed recordings that songs have refused, by song.
pub(in crate::metadata) async fn rejected(
    pool: &PgPool,
    songs: &[Uuid],
    links: &[Link],
) -> sqlx::Result<HashMap<Uuid, HashSet<Uuid>>> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT entity_id,value FROM entity_fields
         WHERE field_type='detail' AND entity_id=ANY($1) AND key='musicbrainz_rejected'",
    )
    .bind(songs)
    .fetch_all(pool)
    .await?;
    let mut found = HashMap::<Uuid, HashSet<Uuid>>::new();
    for (song, mbid) in rows {
        found.entry(song).or_default().extend(
            recordings(links)
                .filter(|(_, link)| {
                    link.target
                        .as_ref()
                        .is_some_and(|t| t.scheme == "musicbrainz" && t.value == mbid)
                })
                .map(|(id, _)| id),
        );
    }
    Ok(found)
}

/// The matched songs that show another title than their own, kept between
/// rounds, see [`kept`].
pub(super) type Rows = Kept<Matched>;

#[derive(Clone, sqlx::FromRow)]
pub(super) struct Matched {
    song: Uuid,
    album: Uuid,
    version: String,
    record: Option<Uuid>,
    document: String,
    title: String,
    /// The title of the matched recording.
    shown: String,
}

/// The matched songs that show another title, of all or of the `only` albums.
async fn renamed(pool: &PgPool, only: Option<&[Uuid]>) -> sqlx::Result<Vec<Matched>> {
    let narrow = only.map_or("", |_| " AND t.parent_id=ANY($1)");
    // A song that shows its own title agrees with its record.
    let sql = format!(
        "SELECT t.id AS song,t.parent_id AS album,m.xmin::text AS version,
                am.provider_entity_key AS record,m.document_key AS document,
                t.title,t.display_title AS shown
         FROM {ACTIVE_LIBRARIES}
         JOIN entities t ON t.library_id=l.id AND t.kind='track' AND t.available
           AND lower(t.title)<>lower(t.display_title)
         JOIN entity_metadata m ON m.entity_id=t.id AND m.match_state='ready'
           AND m.document_key IS NOT NULL AND m.review_choice_key IS NULL
         JOIN entity_fields tag ON tag.field_type='detail' AND tag.entity_id=t.id AND tag.key='musicbrainz' AND tag.ordinal=0
         LEFT JOIN entity_metadata am ON am.entity_id=t.parent_id AND am.match_state='ready'
         WHERE l.kind='music'
           AND NOT EXISTS (SELECT FROM entity_fields o WHERE o.field_type='edit' AND o.entity_id=t.id){narrow}
         ORDER BY t.parent_id,t.id"
    );
    let mut query = sqlx::query_as(sqlx::AssertSqlSafe(sql));
    if let Some(only) = only {
        query = query.bind(only);
    }
    query.fetch_all(pool).await
}

/// Check the songs of one album. Returns its rows as they are now, and what
/// came of each song.
async fn check_album(
    pool: &PgPool,
    client: &Client,
    album: &[Matched],
) -> Result<(Vec<Matched>, Vec<(Matched, Result<()>)>)> {
    let mut lists = Lists::new();
    // The kept rows only say where to look.
    let current = renamed(pool, Some(&[album[0].album])).await?;
    let mut checked = Vec::new();
    for song in current
        .iter()
        .filter(|song| album.iter().any(|kept| kept.song == song.song))
    {
        let result = async {
            let job = match Job::find(pool, song.song).await {
                Ok(job) => job,
                Err(sqlx::Error::RowNotFound) => return Ok(()),
                Err(error) => return Err(error.into()),
            };
            if job.match_state != "ready" {
                return Ok(());
            }
            let edition: Edition =
                serde_json::from_value(documents::document(&song.document).await?)?;
            let record = &edition.record;
            if let Some(refusal) = refusal(pool, client, &job, record, &mut lists).await? {
                apply(pool, &job, record, refusal).await?;
            }
            anyhow::Ok(())
        };
        checked.push((song.clone(), result.await));
    }
    Ok((current, checked))
}

/// Queue the matched songs whose tagged ID contradicts them, some albums at a
/// time. Each is read once for each state of the song and its album. False
/// when some are left for the next run.
pub(super) async fn repair(
    pool: &PgPool,
    client: &Client,
    state: &mut Pass,
    until: Instant,
) -> Result<bool> {
    if !state.loaded {
        state.checked = checks::load(pool, JOB)
            .await?
            .into_iter()
            .map(|(song, (seen, _))| {
                let (version, record) = seen.split_once(' ').unwrap_or((&seen, ""));
                (song, (version.to_owned(), record.parse().ok()))
            })
            .collect();
        state.loaded = true;
    }
    let scope = state
        .matched
        .scope(pool, "kept_tagged", kept::ALBUMS)
        .await?;
    let rows = renamed(pool, scope.only.as_deref()).await?;
    let matched = state.matched.update(scope, rows, |song| song.album);
    let mut open: Vec<Uuid> = matched
        .iter()
        .filter(|m| state.checked.get(&m.song) != Some(&(m.version.clone(), m.record)))
        .map(|m| m.album)
        .collect();
    open.dedup();
    state.matched.keep(pool, "kept_tagged", &open).await?;
    let now = Instant::now();
    let new: Vec<Matched> = matched
        .into_iter()
        .filter(|m| state.checked.get(&m.song) != Some(&(m.version.clone(), m.record)))
        .filter(|m| !state.waits(m.song, now))
        .collect();
    // Titles that have nothing in common come first, the wrong ones are there.
    let mut albums: Vec<_> = new.chunk_by(|a, b| a.album == b.album).collect();
    albums.sort_by_key(|songs| songs.iter().all(|song| alike(&song.title, &song.shown)));
    for together in albums.chunks(ALBUMS) {
        if Instant::now() > until {
            return Ok(false);
        }
        let read = together
            .iter()
            .map(|album| check_album(pool, client, album));
        for (album, found) in together.iter().zip(join_all(read).await) {
            let (current, checked) = found?;
            state.matched.replace(album[0].album, current);
            for (song, checked) in checked {
                match checked {
                    Ok(()) => {
                        state.later.remove(&song.song);
                        let record = song.record.map_or_else(String::new, |id| id.to_string());
                        let seen = format!("{} {record}", song.version);
                        checks::save(pool, JOB, &[(song.song, seen)], AGE).await?;
                        state.checked.insert(song.song, (song.version, song.record));
                    }
                    Err(error) if work::away(&error) => return Err(error),
                    Err(error) => {
                        tracing::warn!(target: "heya::metadata::listed::tagged", %error, song=%song.song, "could not check a song's tagged ID");
                        state.put_off(song.song);
                    }
                }
            }
        }
    }
    Ok(true)
}
