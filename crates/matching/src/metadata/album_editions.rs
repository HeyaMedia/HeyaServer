//! Which edition of its record the files of a matched album are. The songs of
//! every saved edition are compared with the files by title and length, and the
//! result is kept in `album_editions`. A store or single release that is not
//! the files' is exchanged for the one that is, and the songs follow. A release
//! group stays bound, its edition is only noted.
//!
//! Only albums that are queued for the job in the check rows in `steps` are looked at.
//! A round queues those that were never compared and those whose songs changed.

use super::{
    checks, documents, evidence, hierarchy, snapshots, song_version,
    storefront::{plain, unguested},
    work::{self, Job},
};
use crate::rounds;
use anyhow::Result;
use futures_util::{StreamExt, stream};
use heya_metadata_client::{
    Client, Uuid,
    api::{
        Detail, Edition, EditionsAnswer, EditionsAsk, EditionsSearchState, ReleaseEdition,
        versions::listed_length,
    },
};
use sqlx::{PgPool, postgres::PgAdvisoryLock};
use std::{
    cmp::Reverse,
    collections::HashSet,
    time::{Duration, Instant},
};

const JOB: &str = "album_edition:1";
const PAUSE: Duration = Duration::from_secs(60);
const AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Changes when the rules below do, so that every album is judged again.
const RULES: u8 = 4;
const RETRY: Duration = Duration::from_secs(60 * 60);
/// A search at Deezer waits its turn in the provider queue.
const SEARCHING: Duration = Duration::from_secs(10 * 60);
/// Albums asked about in one request, how many of them are read at once, and
/// how long one round starts new requests.
const ALBUMS: usize = 50;
const SIDE_BY_SIDE: usize = 8;
const BUDGET: Duration = Duration::from_secs(30);
/// An album's songs may still be coming in: it waits this long after the last
/// change before it is compared.
const SETTLING: Duration = Duration::from_secs(10 * 60);
/// Albums whose songs one statement reads to see whether they changed.
const READ: usize = 2_000;

pub(super) async fn run(pool: &PgPool, client: &Client) {
    loop {
        match pass(pool, client).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(target: "heya::metadata::album_editions", %error, "could not compare album editions")
            }
        }
        tokio::time::sleep(PAUSE).await;
    }
}

/// One of our songs.
#[derive(sqlx::FromRow)]
struct Song {
    id: Uuid,
    title: String,
    duration_ms: Option<i64>,
    disc: Option<i32>,
    position: Option<i32>,
}

/// How well one edition is the files.
#[derive(Clone, Copy, Default)]
struct Score {
    /// Our songs on it at their length.
    fitting: usize,
    /// How far its number of songs is from ours.
    apart: usize,
    /// Songs on the same disc and position.
    placed: usize,
    /// Sum of the length differences in milliseconds.
    off: i64,
}

impl Score {
    fn rank(&self) -> (Reverse<usize>, usize, Reverse<usize>, i64) {
        (
            Reverse(self.fitting),
            self.apart,
            Reverse(self.placed),
            self.off,
        )
    }
}

/// Whether two titles name one song. A version such as "(extended mix)" that
/// only one side has says nothing here: the length is compared beside it.
pub(super) fn same_title(ours: &str, theirs: &str) -> bool {
    let (mine, other) = (unguested(ours), unguested(theirs));
    plain(ours) == plain(theirs)
        || mine == other
        || unversioned(ours).is_some_and(|stem| stem == other)
        || unversioned(theirs).is_some_and(|stem| stem == mine)
}

/// The title before its version, when it ends in one.
fn unversioned(title: &str) -> Option<String> {
    let title = title.trim();
    let end = if title.ends_with([')', ']']) {
        title.rfind([if title.ends_with(')') { '(' } else { '[' }])?
    } else {
        title.rfind(" - ")?
    };
    Some(unguested(&title[..end])).filter(|stem| !stem.is_empty())
}

/// Pair our songs with those of an edition, each used once, the closest first.
fn score(ours: &[Song], edition: &ReleaseEdition) -> Score {
    let mut pairs = Vec::new();
    for (i, song) in ours.iter().enumerate() {
        let Some(length) = song.duration_ms else {
            continue;
        };
        for (j, theirs) in edition.songs.iter().enumerate() {
            let Some(other) = theirs.duration_ms else {
                continue;
            };
            if listed_length(length, other) && same_title(&song.title, &theirs.title) {
                let placed = song.position == i32::try_from(theirs.position).ok()
                    && song.disc.unwrap_or(1) == i32::try_from(theirs.disc).unwrap_or(1);
                pairs.push((!placed, (length - other).abs(), i, j));
            }
        }
    }
    pairs.sort_unstable();
    let (mut mine, mut used) = (HashSet::new(), HashSet::new());
    let mut score = Score::default();
    for (unplaced, off, i, j) in pairs {
        if !mine.contains(&i) && !used.contains(&j) {
            mine.insert(i);
            used.insert(j);
            score.fitting += 1;
            score.placed += usize::from(!unplaced);
            score.off += off;
        }
    }
    score.apart = edition.songs.len().abs_diff(ours.len());
    score
}

/// What the files' tags say of their edition.
struct Tags(Vec<(String, String)>);

impl Tags {
    fn any(&self, keys: &[&str], value: Option<&str>) -> bool {
        value.is_some_and(|value| {
            self.0
                .iter()
                .any(|(k, v)| keys.contains(&k.as_str()) && v.trim().eq_ignore_ascii_case(value))
        })
    }

    /// How many facts of the edition the tags repeat.
    fn backing(&self, edition: &ReleaseEdition) -> usize {
        let id = edition.id.to_string();
        let year = edition.date.as_deref().and_then(|d| d.get(..4));
        [
            self.any(&["musicbrainz_release"], Some(&id)),
            self.any(&["probe_music_tag_barcode"], edition.barcode.as_deref()),
            self.any(
                &["probe_music_tag_catalognumber"],
                edition.catalog_number.as_deref(),
            ),
            self.any(&["probe_music_tag_label"], edition.label.as_deref()),
            self.any(
                &["probe_music_tag_releasecountry"],
                edition.country.as_deref(),
            ),
            year.is_some_and(|year| {
                self.0
                    .iter()
                    .any(|(k, v)| k.ends_with("_date") && v.get(..4) == Some(year))
            }),
            self.any(&["probe_music_tag_media"], edition.media.as_deref()),
        ]
        .into_iter()
        .filter(|backed| *backed)
        .count()
    }
}

/// Words by which a title says that it is another edition than the plain one.
const EDITIONS: [&str; 5] = ["deluxe", "anniversary", "expanded", "remaster", "live"];

fn edition_words(title: &str) -> Vec<&'static str> {
    let words: Vec<_> = title
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .collect();
    EDITIONS
        .into_iter()
        .filter(|edition| {
            words
                .iter()
                .any(|w| w == edition || (*edition == "remaster" && w.starts_with("remaster")))
        })
        .collect()
}

fn folded(title: &str) -> String {
    title
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

impl Tags {
    /// How much the files say that they are this edition: its ID or barcode,
    /// or its name in their album title.
    fn naming(&self, edition: &ReleaseEdition) -> i32 {
        let albums: Vec<&str> = self
            .0
            .iter()
            .filter(|(k, _)| k.ends_with("_tag_album"))
            .map(|(_, v)| v.as_str())
            .collect();
        let said: HashSet<_> = albums.iter().flat_map(|a| edition_words(a)).collect();
        let theirs = edition_words(&edition.title);
        let shared = theirs.iter().filter(|w| said.contains(*w)).count();
        let exact = albums.iter().any(|a| folded(a) == folded(&edition.title));
        let id = edition.id.to_string();
        let identified = self.any(&["musicbrainz_release"], Some(&id))
            || self.any(&["probe_music_tag_barcode"], edition.barcode.as_deref());
        i32::from(identified) * 10 + i32::from(exact) * 2 + shared as i32 * 2
            - (theirs.len() - shared) as i32
    }
}

impl Tags {
    /// Whether the files' album title has a word that the first title has and
    /// the second lacks.
    fn loses(&self, has: &str, lacks: &str) -> bool {
        let words = |title: &str| -> HashSet<String> {
            title
                .split(|c: char| !c.is_alphanumeric())
                .filter(|word| !word.is_empty())
                .map(str::to_lowercase)
                .collect()
        };
        let (has, lacks) = (words(has), words(lacks));
        self.0
            .iter()
            .filter(|(k, _)| k.ends_with("_tag_album"))
            .flat_map(|(_, v)| words(v))
            .any(|word| has.contains(&word) && !lacks.contains(&word))
    }
}

/// Whether an album stays on the release that it is bound to, rather than take
/// another one that the files fit. It changes only for more of our songs or
/// for what the files name.
fn stays(
    tags: &Tags,
    ours: usize,
    (bound, held): (&ReleaseEdition, Score),
    (other, fit): (&ReleaseEdition, Score),
) -> bool {
    // Without any length, how many songs fit it is not known.
    bound.songs.iter().all(|s| s.duration_ms.is_none())
        || tags.loses(&bound.title, &other.title)
        || (other.songs.len() < ours && bound.songs.len() >= ours)
        || (fit.fitting <= held.fitting && tags.naming(other) <= tags.naming(bound))
}

fn state(fitting: usize, ours: usize) -> &'static str {
    if fitting == ours {
        "all"
    } else if fitting >= 3 && fitting * 5 >= ours * 4 {
        "most"
    } else if fitting * 2 < ours {
        "none_fits"
    } else {
        "some"
    }
}

/// The result for one album.
struct Verdict<'a> {
    state: &'static str,
    best: Option<(&'a ReleaseEdition, Score)>,
    tied: bool,
}

/// Choose among the editions. `present` is the one that is bound or was chosen
/// before, `tagged` the release that the tags name.
fn judge<'a>(
    ours: &[Song],
    editions: &'a [ReleaseEdition],
    present: Option<Uuid>,
    tagged: Option<Uuid>,
    tags: &Tags,
) -> Verdict<'a> {
    let mut ranked: Vec<_> = editions
        .iter()
        .filter(|e| e.songs.iter().any(|s| s.duration_ms.is_some()))
        .map(|e| (e, score(ours, e)))
        .collect();
    if ranked.is_empty() {
        return Verdict {
            state: "unjudged",
            best: None,
            tied: false,
        };
    }
    ranked.sort_by_cached_key(|(e, s)| {
        (
            Reverse(s.fitting),
            Reverse(tags.naming(e)),
            s.rank(),
            Reverse(tags.backing(e)),
            Some(e.id) != present,
            e.status.as_deref() != Some("Official"),
            e.date.clone().unwrap_or_else(|| "9999".into()),
            e.id,
        )
    });
    let (top, best) = (ranked[0].0, ranked[0].1);
    let tied = ranked
        .get(1)
        .is_some_and(|(e, s)| s.rank() == best.rank() && tags.backing(e) == tags.backing(top));
    // The edition that the tags name stays when it holds all our songs.
    let chosen = ranked
        .iter()
        .find(|(e, s)| Some(e.id) == tagged && s.fitting == ours.len())
        .copied()
        .unwrap_or((top, best));
    Verdict {
        state: state(chosen.1.fitting, ours.len()),
        best: Some(chosen),
        tied,
    }
}

/// What is stored for an album.
#[derive(Default)]
struct Row<'a> {
    state: &'a str,
    record: Option<&'a ReleaseEdition>,
    record_id: Option<Uuid>,
    songs: usize,
    fitting: usize,
    tied: bool,
    hash: Option<&'a str>,
}

async fn store(pool: &PgPool, album: Uuid, version: &str, row: Row<'_>) -> sqlx::Result<()> {
    let count = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
    sqlx::query(
        "INSERT INTO album_editions(album_id,record_id,record_title,deezer,apple,barcode,
             songs,fitting,record_songs,tied,state,files_version,editions_hash)
         SELECT $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13
         WHERE EXISTS (SELECT FROM entity_specs WHERE kind='album' AND id=$1)
         ON CONFLICT(album_id) DO UPDATE SET record_id=excluded.record_id,
             record_title=excluded.record_title,deezer=excluded.deezer,apple=excluded.apple,
             barcode=excluded.barcode,songs=excluded.songs,fitting=excluded.fitting,
             record_songs=excluded.record_songs,tied=excluded.tied,state=excluded.state,
             files_version=excluded.files_version,editions_hash=excluded.editions_hash,
             checked_at=now()
         WHERE album_editions.state<>'kept'",
    )
    .bind(album)
    .bind(row.record.map(|e| e.id).or(row.record_id))
    .bind(row.record.map(|e| e.title.as_str()))
    .bind(row.record.and_then(|e| e.deezer.as_deref()))
    .bind(row.record.and_then(|e| e.apple.as_deref()))
    .bind(row.record.and_then(|e| e.barcode.as_deref()))
    .bind(count(row.songs))
    .bind(count(row.fitting))
    .bind(row.record.map(|e| count(e.songs.len())))
    .bind(row.tied)
    .bind(row.state)
    .bind(version)
    .bind(row.hash)
    .execute(pool)
    .await?;
    Ok(())
}

/// Bind the album to another release, the way a first match does.
pub(super) async fn rebind(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    target: Uuid,
) -> Result<bool> {
    let Some(mut wanted) =
        evidence::load(&mut *pool.acquire().await?, job.id, job.language.as_deref()).await?
    else {
        return Ok(false);
    };
    // The files chose the release, so no tagged ID is a claim.
    wanted.ids.clear();
    let mut cache = hierarchy::EditionCache::default();
    snapshots::initial(pool, client, job, target, &wanted, &mut cache).await?;
    let now: Option<Uuid> =
        sqlx::query_scalar("SELECT provider_entity_key FROM entity_metadata WHERE entity_id=$1")
            .bind(job.id)
            .fetch_one(pool)
            .await?;
    if now != Some(target) {
        return Ok(false);
    }
    // Songs with a match keep it. One that waits for its turn is named by the
    // new edition's track list, so it takes its turn now.
    sqlx::query(
        "UPDATE entity_metadata m SET next_retry_at=now() FROM entities e
         WHERE e.id=m.entity_id AND e.parent_id=$1 AND e.available AND m.match_state='queued'
           AND m.attempts=0 AND m.last_error IS NULL AND m.lookup_request_key IS NULL
           AND m.next_retry_at>now()",
    )
    .bind(job.id)
    .execute(pool)
    .await?;
    Ok(true)
}

/// What one queued album is judged by.
struct Album {
    job: Job,
    bound: Uuid,
    group: bool,
    ours: Vec<Song>,
    tags: Tags,
    version: String,
    stored: Option<Stored>,
}

#[derive(sqlx::FromRow)]
struct Stored {
    state: String,
    files_version: String,
    editions_hash: Option<String>,
    /// Deezer was searched for it within the last 30 days.
    searched: bool,
}

async fn pass(pool: &PgPool, client: &Client) -> Result<bool> {
    let lock = PgAdvisoryLock::new("heya:metadata:album-editions");
    let Some(_guard) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok(false);
    };
    enqueue(pool).await?;
    let due: Vec<Uuid> = sqlx::query_scalar(
        "SELECT entity_id FROM steps WHERE family='check' AND step=$1 AND due_at<=now() AND input_state=''
         ORDER BY due_at,entity_id LIMIT 500",
    )
    .bind(JOB)
    .fetch_all(pool)
    .await?;
    // Those that wait for a search are only asked how it stands, so that they
    // do not take the turn of albums that were never compared.
    let waiting = look(pool, client).await?;
    let until = Instant::now() + BUDGET;
    for together in due.chunks(ALBUMS) {
        if Instant::now() > until {
            return Ok(true);
        }
        let read: Vec<_> = stream::iter(together.iter().copied())
            .map(async |id| (id, prepare(pool, id).await))
            .buffered(SIDE_BY_SIDE)
            .collect()
            .await;
        let mut albums = Vec::new();
        for (id, album) in read {
            match album {
                Ok(Some(album)) => albums.push(album),
                Ok(None) => save(pool, id, AGE).await?,
                Err(error) => {
                    tracing::warn!(target: "heya::metadata::album_editions", %error, album = %id, "could not read an album to compare");
                    save(pool, id, RETRY).await?;
                }
            }
        }
        if albums.is_empty() {
            continue;
        }
        let asks = albums
            .iter()
            .map(|album| EditionsAsk {
                id: album.bound,
                songs: u32::try_from(album.ours.len()).unwrap_or(u32::MAX),
                hash: album
                    .stored
                    .as_ref()
                    .filter(|stored| stored.files_version == album.version)
                    .and_then(|stored| stored.editions_hash.clone()),
            })
            .collect();
        let answers = client.editions_of(asks).await?;
        let mut sought = Vec::new();
        for (album, answer) in albums.into_iter().zip(answers) {
            // One that did not fit in the answer stays due.
            if answer.status != 200 {
                continue;
            }
            let id = album.job.id;
            let wait = match settle(pool, client, album, answer).await {
                Ok(Next::Done) => AGE,
                Ok(Next::Seek(bound)) => {
                    sought.push((id, bound));
                    continue;
                }
                Err(error) if work::away(&error) => return Err(error),
                Err(error) => {
                    tracing::warn!(target: "heya::metadata::album_editions", %error, album = %id, "could not compare an album's editions");
                    RETRY
                }
            };
            song_version::enqueue(pool, id).await?;
            save(pool, id, wait).await?;
        }
        for (id, _) in &sought {
            song_version::enqueue(pool, *id).await?;
        }
        seek(pool, client, &sought).await?;
    }
    Ok(!due.is_empty() || waiting)
}

fn version(bound: Uuid, songs: &[(Uuid, Option<i64>)]) -> String {
    let mut songs = songs.to_vec();
    songs.sort_unstable();
    format!("{:x}", checks::stamp((RULES, bound, songs.as_slice())))
}

/// Queue the matched albums that were never compared, and those whose songs
/// are not the ones they were compared by. A round reads the albums with a
/// song that was added, edited, removed or probed since the one before; once a
/// day all are read, for what no change time showed.
async fn enqueue(pool: &PgPool) -> sqlx::Result<()> {
    let round = rounds::since(pool, "album_editions").await?;
    // Albums never compared. A match writes the album, so a round reads those
    // changed since the one before; once a day all are read.
    let from = match round.since {
        Some(_) => {
            "libraries l JOIN entities e ON e.library_id=l.id AND e.changed_at>=$3
             JOIN entity_metadata m ON m.entity_id=e.id
             WHERE l.removed_at IS NULL AND l.kind='music' AND"
        }
        None => "entity_metadata m JOIN entities e ON e.id=m.entity_id WHERE",
    };
    let sql = format!(
        "INSERT INTO steps(family,step,entity_id,input_state,due_at,waited)
         SELECT 'check',$1,e.id,'',now()+make_interval(secs=>$2),$2 FROM {from}
             e.kind='album' AND e.available AND m.match_state='ready'
             AND m.provider_entity_key IS NOT NULL AND m.review_choice_key IS NULL
             AND m.dismissed_fingerprint IS NULL
             AND NOT EXISTS (SELECT FROM album_editions a WHERE a.album_id=e.id)
             AND NOT EXISTS (SELECT FROM steps c
                 WHERE c.family='check' AND c.step=$1 AND c.entity_id=e.id)
         ON CONFLICT DO NOTHING"
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(JOB)
        .bind(SETTLING.as_secs() as i64);
    if let Some(since) = round.since {
        query = query.bind(since);
    }
    query.execute(pool).await?;
    let albums: Vec<Uuid> = match round.since {
        Some(since) => {
            sqlx::query_scalar(
                "SELECT t.parent_id FROM libraries l
                 JOIN entities t ON t.library_id=l.id AND t.changed_at>=$1
                 WHERE l.removed_at IS NULL AND l.kind='music' AND t.kind='track'
                     AND t.parent_id IS NOT NULL
                 UNION SELECT t.parent_id FROM library_files f
                 JOIN entity_files s ON s.file_id=f.id
                 JOIN entities t ON t.id=s.entity_id AND t.kind='track'
                 WHERE f.class='primary' AND f.probed_at>=$1 AND t.parent_id IS NOT NULL",
            )
            .bind(since)
            .fetch_all(pool)
            .await?
        }
        None => {
            sqlx::query_scalar("SELECT album_id FROM album_editions ORDER BY album_id")
                .fetch_all(pool)
                .await?
        }
    };
    for albums in albums.chunks(READ) {
        requeue(pool, albums).await?;
    }
    round.finish(pool).await
}

/// Queue those of these albums whose songs or record are not the ones that they
/// were compared by. One that is queued already waits anew.
async fn requeue(pool: &PgPool, albums: &[Uuid]) -> sqlx::Result<()> {
    type Songs = (Uuid, Uuid, Option<String>, Vec<Uuid>, Vec<Option<i64>>);
    let found: Vec<Songs> = sqlx::query_as(
        "SELECT e.id,m.provider_entity_key,a.files_version,
             array_agg(t.id ORDER BY t.id),array_agg(t.duration_ms::bigint ORDER BY t.id)
         FROM unnest($1::uuid[]) w(id)
         JOIN entities e ON e.id=w.id AND e.kind='album' AND e.available
         JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
             AND m.provider_entity_key IS NOT NULL AND m.review_choice_key IS NULL
             AND m.dismissed_fingerprint IS NULL
         JOIN entities t ON t.parent_id=e.id AND t.kind='track' AND t.available
         LEFT JOIN album_editions a ON a.album_id=e.id
         WHERE a.state IS DISTINCT FROM 'kept'
         GROUP BY e.id,m.provider_entity_key,a.files_version",
    )
    .bind(albums)
    .fetch_all(pool)
    .await?;
    let changed: Vec<Uuid> = found
        .into_iter()
        .filter_map(|(album, bound, compared, songs, lengths)| {
            // Without the lengths of the files there is nothing to compare.
            if lengths.iter().any(|ms| ms.is_none_or(|ms| ms <= 0)) {
                return None;
            }
            let songs: Vec<_> = songs.into_iter().zip(lengths).collect();
            (compared != Some(version(bound, &songs))).then_some(album)
        })
        .collect();
    sqlx::query(
        "INSERT INTO steps(family,step,entity_id,input_state,due_at,waited)
         SELECT 'check',$1,id,'',now()+make_interval(secs=>$3),$3 FROM unnest($2::uuid[]) id
         ON CONFLICT(step,entity_id) WHERE family='check' DO UPDATE
         SET input_state='',due_at=excluded.due_at,waited=excluded.waited",
    )
    .bind(JOB)
    .bind(changed)
    .bind(SETTLING.as_secs() as i64)
    .execute(pool)
    .await?;
    Ok(())
}

/// Ask how the searches stand that albums wait for. True when more are due.
async fn look(pool: &PgPool, client: &Client) -> Result<bool> {
    let waiting: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT entity_id,input_state FROM steps
         WHERE family='check' AND step=$1 AND due_at<=now() AND input_state<>'' ORDER BY due_at,entity_id LIMIT 500",
    )
    .bind(JOB)
    .fetch_all(pool)
    .await?;
    let sought: Vec<_> = waiting
        .iter()
        .filter_map(|(album, bound)| Some((*album, Uuid::parse_str(bound).ok()?)))
        .collect();
    seek(pool, client, &sought).await?;
    Ok(waiting.len() == 500)
}

/// Have Deezer searched for albums, each with the record that is bound, and
/// keep in the queue which of them wait for it.
async fn seek(pool: &PgPool, client: &Client, albums: &[(Uuid, Uuid)]) -> Result<()> {
    for together in albums.chunks(ALBUMS) {
        let bound = together.iter().map(|(_, bound)| *bound).collect();
        let answers = client.search_editions_of(bound).await?;
        for (&(id, bound), answer) in together.iter().zip(answers) {
            let wait = match answer.state {
                EditionsSearchState::Pending => SEARCHING,
                EditionsSearchState::Unavailable => RETRY,
                EditionsSearchState::Done => {
                    sqlx::query("UPDATE album_editions SET searched_at=now() WHERE album_id=$1")
                        .bind(id)
                        .execute(pool)
                        .await?;
                    // Look once more: what was found is among the editions now.
                    save(pool, id, Duration::ZERO).await?;
                    continue;
                }
            };
            checks::save(pool, JOB, &[(id, bound.to_string())], wait).await?;
        }
    }
    Ok(())
}

async fn save(pool: &PgPool, album: Uuid, wait: Duration) -> sqlx::Result<()> {
    checks::save(pool, JOB, &[(album, String::new())], wait).await
}

/// None for an album that is left alone.
async fn prepare(pool: &PgPool, album: Uuid) -> Result<Option<Album>> {
    let job = match Job::find(pool, album).await {
        Ok(job) => job,
        Err(sqlx::Error::RowNotFound) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    // What a person chose or edited stays.
    if job.match_state != "ready" || job.review_choice_key.is_some() {
        return Ok(None);
    }
    let (Some(bound), Some(key)) = (job.provider, job.document_key.as_deref()) else {
        return Ok(None);
    };
    let edited: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM entity_fields o JOIN entities e ON o.field_type='edit' AND e.id=o.entity_id
             WHERE e.id=$1 OR e.parent_id=$1)
           OR EXISTS (SELECT FROM album_editions WHERE album_id=$1 AND state='kept')",
    )
    .bind(album)
    .fetch_one(pool)
    .await?;
    if edited {
        return Ok(None);
    }
    let ours: Vec<Song> = sqlx::query_as(
        "SELECT e.id,e.title,e.duration_ms::bigint AS duration_ms,
                t.disc_number::int4 AS disc,t.track_number::int4 AS position
         FROM entities e LEFT JOIN entity_specs t ON t.kind='track' AND t.id=e.id
         WHERE e.parent_id=$1 AND e.kind='track' AND e.available ORDER BY e.id",
    )
    .bind(album)
    .fetch_all(pool)
    .await?;
    // Without the lengths of the files there is nothing to compare.
    if ours.is_empty() || ours.iter().any(|s| s.duration_ms.is_none_or(|ms| ms <= 0)) {
        return Ok(None);
    }
    let lengths: Vec<_> = ours.iter().map(|s| (s.id, s.duration_ms)).collect();
    let version = version(bound, &lengths);
    let record: Edition = serde_json::from_value(documents::document(key).await?)?;
    let group = matches!(record.record.detail, Detail::ReleaseGroup(_));
    let tags = Tags(
        sqlx::query_as(
            "SELECT key,value FROM entity_fields
             WHERE field_type='detail' AND entity_id=$1 AND ordinal<$2 AND key='musicbrainz_release'
             UNION
             SELECT d.key,d.value FROM entities e
             JOIN entity_files ef ON ef.entity_id=e.id
             JOIN file_details d ON d.file_id=ef.file_id
             WHERE e.parent_id=$1 AND d.key IN ('probe_music_tag_barcode',
                 'probe_music_tag_catalognumber','probe_music_tag_label',
                 'probe_music_tag_releasecountry','probe_music_tag_media',
                 'probe_music_tag_date','probe_format_tag_date',
                 'probe_music_tag_album','probe_format_tag_album')",
        )
        .bind(album)
        .bind(super::NFO_ORDINAL)
        .fetch_all(pool)
        .await?,
    );
    let stored = sqlx::query_as(
        "SELECT state,files_version,editions_hash,
                coalesce(searched_at>now()-interval '30 days',false) AS searched
         FROM album_editions WHERE album_id=$1",
    )
    .bind(album)
    .fetch_optional(pool)
    .await?;
    Ok(Some(Album {
        job,
        bound,
        group,
        ours,
        tags,
        version,
        stored,
    }))
}

/// What follows a comparison.
enum Next {
    Done,
    /// None of the editions is the files: search Deezer with this record.
    Seek(Uuid),
}

/// Judge an album against the editions that the service answered.
async fn settle(
    pool: &PgPool,
    client: &Client,
    album: Album,
    answer: EditionsAnswer,
) -> Result<Next> {
    let Album {
        job,
        bound,
        group,
        ours,
        tags,
        version,
        stored,
    } = album;
    let id = job.id;
    let searched = stored.as_ref().is_some_and(|s| s.searched);
    let state = match stored {
        Some(stored) if answer.unchanged => stored.state,
        _ => {
            let tagged = tags
                .0
                .iter()
                .filter(|(k, v)| k == "musicbrainz_release" && evidence::tag_mbid(v).is_some())
                .find_map(|(_, v)| v.trim().parse::<Uuid>().ok());
            let present = if group { tagged } else { Some(bound) };
            let mut verdict = judge(&ours, &answer.editions, present, tagged, &tags);
            let current = answer.editions.iter().find(|e| e.id == bound);
            if let (Some(best), Some(current), false) = (verdict.best, current, group)
                && matches!(verdict.state, "all" | "most")
                && best.0.id != bound
            {
                let held = score(&ours, current);
                if stays(&tags, ours.len(), (current, held), best) {
                    verdict.best = Some((current, held));
                    verdict.state = state(held.fitting, ours.len());
                }
            }
            let row = Row {
                state: verdict.state,
                record: verdict.best.map(|(e, _)| e),
                record_id: present,
                songs: ours.len(),
                fitting: verdict.best.map_or(0, |(_, s)| s.fitting),
                tied: verdict.tied,
                hash: answer.hash.as_deref(),
            };
            let other = verdict.best.filter(|(edition, _)| {
                !group && matches!(verdict.state, "all" | "most") && edition.id != bound
            });
            store(pool, id, &version, row).await?;
            if let Some((edition, _)) = other {
                let bound_again = rebind(pool, client, &job, edition.id).await?;
                tracing::info!(target: "heya::metadata::album_editions", album=%id, from=%bound, to=%edition.id, bound_again,
                    title=%edition.title, "another edition is the files");
            }
            verdict.state.to_owned()
        }
    };
    // Where no saved edition is the files, Deezer may have one more.
    let search = !searched && matches!(state.as_str(), "none_fits" | "some");
    Ok(if search {
        Next::Seek(bound)
    } else {
        Next::Done
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_album_title_in_the_files_names_their_edition() {
        let tags = |album: &str| Tags(vec![("probe_music_tag_album".to_owned(), album.to_owned())]);
        let edition = |title: &str| ReleaseEdition {
            title: title.to_owned(),
            ..Default::default()
        };
        let (plain, deluxe) = (edition("2112"), edition("2112 (deluxe edition)"));
        let files = tags("2112 (Deluxe Edition) [2012 Remaster]");
        assert!(files.naming(&deluxe) > files.naming(&plain));
        let files = tags("2112");
        assert!(files.naming(&plain) > files.naming(&deluxe));
    }

    #[test]
    fn a_release_is_not_left_for_a_lesser_one() {
        let release = |title: &str, songs: usize| ReleaseEdition {
            title: title.to_owned(),
            songs: (0..songs)
                .map(|_| heya_metadata_client::api::EditionSong {
                    duration_ms: Some(200_000),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let fit = |fitting| Score {
            fitting,
            ..Score::default()
        };
        let tags = Tags(vec![(
            "probe_music_tag_album".to_owned(),
            "Anthem (Charity Edition)".to_owned(),
        )]);
        let bound = release("Anthem (charity)", 11);
        let stays = |other: &ReleaseEdition| stays(&tags, 11, (&bound, fit(8)), (other, fit(10)));
        assert!(!stays(&release("Anthem charity reissue", 11)));
        // The files name what only the bound one has.
        assert!(stays(&release("Anthem", 11)));
        // Fewer songs than there are files.
        assert!(stays(&release("Anthem (charity)", 10)));
    }
}
