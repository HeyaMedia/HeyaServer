//! What a match review needs for each row, and accepting the items that have
//! one candidate.

use std::{collections::HashMap, sync::Arc, time::Duration};

use futures_util::{StreamExt, stream};
use heya_metadata_client::api::Hit;
use tokio::time::Instant;

use super::{
    agree::{named, same_artist, same_title},
    cache::{self, Details, Key},
    *,
};
use crate::http::say::Say;
use crate::library::{
    Kind,
    assigned::{Parsed, reason_text},
};
use crate::metadata::{local_evidence, same_runtime};

// The list answers with what it has after this long. The client asks again.
const LIST_WAIT: Duration = Duration::from_millis(100);
// Approval needs the facts, and must end before the request times out.
const APPROVE_WAIT: Duration = Duration::from_secs(7);

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/libraries/{id}/review/approve",
        post_with(approve, |op| {
            errors::<409>(
                admin(op, "adminApproveMatches")
                    .summary("Accept the items whose only candidate agrees, or count them")
                    .response::<200, Json<Approval>>()
                    .response::<404, Json<Problem>>(),
                &["enrichment_disabled", "undo_taken"],
            )
        }),
    )
}

/// One record that an item or file could be.
#[derive(Clone, Serialize, JsonSchema)]
pub(super) struct Candidate {
    /// Send this to `/v1/admin/metadata/{id}/select`.
    pub choice: Uuid,
    pub provider_id: Option<Uuid>,
    pub kind: String,
    pub title: String,
    /// Release year. Artists have none.
    pub year: Option<i32>,
    pub artist: Option<String>,
    /// What tells records of one name apart, such as type, country or comment.
    pub note: Option<String>,
    /// The cover of a music candidate can be missing at its address: then the
    /// address answers 404.
    #[serde(serialize_with = "crate::http::poster_address")]
    pub poster: Option<String>,
    /// For a song, the first album that has it.
    pub album: Option<String>,
    /// Length of a song that is a candidate.
    pub duration_ms: Option<i64>,
    /// Length of the file here, for a song.
    pub duration_here_ms: Option<i64>,
    /// The songs of an album candidate, of the edition that is nearest to the
    /// files here. Only with `songs=true`.
    pub edition: Option<CandidateEdition>,
    pub runtime_minutes: Option<i32>,
    /// Songs of the album here, for an album.
    pub songs_here: Option<i64>,
    /// Songs of the candidate, where stored data says. For a release group it
    /// is the fewest songs of its editions.
    pub songs_there: Option<i32>,
    /// The most songs of those editions, when they differ: the candidate has
    /// from `songs_there` to this many.
    pub songs_there_to: Option<i32>,
    /// Year of the files or folder, for an album.
    pub year_here: Option<i32>,
    /// Year of the candidate, for an album.
    pub year_there: Option<i32>,
    /// Title, and year, runtime or artist agree and no other candidate has
    /// this title.
    pub sure: bool,
    /// Why it is or is not a sure match, one fact per entry.
    pub why: Vec<String>,
    /// The entries of `why`, for other languages.
    pub why_say: Vec<Fact>,
    /// The record is still being read. Ask again for the rest.
    pub details_pending: bool,
}

/// One fact about a candidate, and whether it speaks for the match. Null when it
/// says nothing either way.
#[derive(Clone, Serialize, JsonSchema)]
#[schemars(rename = "CandidateFact")]
pub(super) struct Fact {
    #[serde(flatten)]
    pub say: Say,
    pub agrees: Option<bool>,
}

/// The edition of a candidate that is nearest to the album here.
#[derive(Clone, Serialize, JsonSchema)]
pub(super) struct CandidateEdition {
    title: String,
    date: Option<String>,
    country: Option<String>,
    /// Medium of the first disc, such as "CD".
    media: Option<String>,
    songs: Vec<CandidateSong>,
}

#[derive(Clone, Serialize, JsonSchema)]
struct CandidateSong {
    title: String,
    disc: u32,
    position: u32,
    duration_ms: Option<i64>,
    /// A file here has this title and this length.
    here: bool,
}

impl From<&cache::Nearest> for CandidateEdition {
    fn from(found: &cache::Nearest) -> Self {
        let edition = &found.edition;
        Self {
            title: edition.title.clone(),
            date: edition.date.clone(),
            country: edition.country.clone(),
            media: edition.media.clone(),
            songs: edition
                .songs
                .iter()
                .enumerate()
                .map(|(at, song)| CandidateSong {
                    title: song.title.clone(),
                    disc: song.disc,
                    position: song.position,
                    duration_ms: song.duration_ms,
                    here: found.held.contains(&at),
                })
                .collect(),
        }
    }
}

/// What the local item says about itself.
pub(super) struct Wanted {
    pub(super) kind: String,
    pub(super) title: String,
    pub(super) artist: Option<String>,
    pub(super) year: Option<i32>,
    pub(super) duration_ms: Option<i64>,
    pub(super) song_ms: Option<i64>,
}

impl Wanted {
    fn music(&self) -> bool {
        matches!(self.kind.as_str(), "album" | "track")
    }

    fn video(&self) -> bool {
        matches!(self.kind.as_str(), "movie" | "series")
    }
}

async fn wanted(pool: &PgPool, id: Uuid, kind: String, title: String) -> Result<Wanted> {
    let evidence = local_evidence(&mut *pool.acquire().await?, id).await?;
    let (query, artist, year, duration) = match evidence {
        Some(found) => {
            let (artist, duration) = found
                .hints
                .map_or((None, None), |h| (h.artist, h.duration_ms));
            (found.query, artist, found.year, duration)
        }
        None => (None, None, None, None),
    };
    Ok(Wanted {
        duration_ms: duration.filter(|_| kind == "movie"),
        song_ms: duration.filter(|_| kind == "track"),
        title: query.unwrap_or(title),
        artist: artist.filter(|_| matches!(kind.as_str(), "album" | "track")),
        year,
        kind,
    })
}

async fn paired(pool: PgPool, (id, kind, title): (Uuid, String, String)) -> Result<(Uuid, Wanted)> {
    Ok((id, wanted(&pool, id, kind, title).await?))
}

pub(super) async fn wanted_all(
    pool: &PgPool,
    items: Vec<(Uuid, String, String)>,
) -> Result<Vec<(Uuid, Wanted)>> {
    let reads: Vec<_> = items
        .into_iter()
        .map(|item| paired(pool.clone(), item))
        .collect();
    stream::iter(reads)
        .buffered(8)
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect()
}

pub(super) struct Judged {
    pub(super) title: bool,
    pub(super) artist: Option<bool>,
    pub(super) year: Option<i32>,
    /// A read that could change the answer is not over.
    unknown: bool,
    /// Such a read failed.
    failed: bool,
}

impl Judged {
    /// The candidate is not read to the end, so nothing is known for sure.
    pub(super) fn open(&self) -> bool {
        self.unknown || self.failed
    }
}

/// Compare one candidate with the item, and name the reads that are missing.
pub(super) fn judge(
    wanted: &Wanted,
    hit: &Hit,
    missing: &mut Vec<Key>,
) -> (Judged, String, Vec<String>, Option<Arc<Details>>) {
    let (title, mut artists) = named(hit);
    let read = hit.id.map(cache::record);
    let unread = matches!(read, Some(None));
    let mut failed = matches!(read, Some(Some(None)));
    if let (true, Some(id)) = (unread, hit.id) {
        missing.push(Key::Record(id));
    }
    let details = read.flatten().flatten();
    if artists.is_empty() {
        artists = details
            .as_ref()
            .map_or_else(Vec::new, |d| d.artists.clone());
    }
    let released = year(hit.date.as_deref()).or_else(|| details.as_ref().and_then(|d| d.year));
    let mut title_agrees = same_title(&wanted.title, &title);
    // An artist can be filed under any of its names.
    if !title_agrees && wanted.kind == "artist" {
        title_agrees = details.as_ref().is_some_and(|d| {
            d.names
                .iter()
                .chain([&d.title])
                .any(|name| same_title(&wanted.title, name))
        });
    }
    let mut unknown = unread
        && ((wanted.artist.is_some() && artists.is_empty())
            || (wanted.video() && wanted.year.is_some() && released.is_none())
            || (wanted.kind == "artist" && !title_agrees));
    let mut artist_agrees = None;
    if let Some(ours) = wanted.artist.as_deref().filter(|_| wanted.music()) {
        let mut known = details
            .as_ref()
            .map_or_else(Vec::new, |d| d.artist_names.clone());
        artist_agrees = same_artist(ours, &artists, &known);
        // Another script can hide the same artist. Ask for their other names.
        if artist_agrees == Some(false) {
            for name in [Some(ours), artists.first().map(String::as_str)]
                .into_iter()
                .flatten()
            {
                match cache::artist(name) {
                    Some(found) => {
                        failed |= found.is_none();
                        known.extend(found.iter().flat_map(|names| names.iter().cloned()));
                    }
                    None => {
                        missing.push(Key::Artist(name.to_owned()));
                        unknown = true;
                    }
                }
            }
            artist_agrees = same_artist(ours, &artists, &known);
        }
    }
    (
        Judged {
            title: title_agrees,
            artist: artist_agrees,
            year: released.filter(|_| wanted.kind != "artist"),
            unknown,
            failed,
        },
        title,
        artists,
        details,
    )
}

pub(super) fn year(date: Option<&str>) -> Option<i32> {
    date?.get(..4)?.parse().ok()
}

/// The length of a song that is a candidate, from what is known of it so far.
pub(super) fn song_length(hit: &Hit) -> Option<i64> {
    if hit.kind != "recording" {
        return None;
    }
    hit.duration_ms
        .or_else(|| hit.recording.as_ref()?.duration_ms)
        .or_else(|| hit.store.as_ref()?.duration_ms)
        .or_else(|| cache::record(hit.id?)??.duration_ms)
}

fn assess(hits: &[Hit], wanted: &Wanted) -> Vec<Candidate> {
    let mut missing = Vec::new();
    let judged: Vec<_> = hits
        .iter()
        .map(|hit| (hit, judge(wanted, hit, &mut missing)))
        .collect();
    let same = judged.iter().filter(|(_, (j, ..))| j.title).count();
    judged
        .into_iter()
        .filter_map(|(hit, (judged, title, artists, details))| {
            let minutes = details.as_ref().and_then(|d| d.runtime);
            let (mut why, mut why_say) = (Vec::new(), Vec::new());
            let mut tell = |text: String, say, agrees| {
                why.push(text);
                why_say.push(Fact { say, agrees });
            };
            let (text, code) = if judged.title {
                ("The title is the same.", "title_same")
            } else {
                ("The title differs.", "title_differs")
            };
            tell(text.into(), Say::plain(code), Some(judged.title));
            match judged.artist {
                Some(true) => tell(
                    "The artist is the same.".into(),
                    Say::plain("artist_same"),
                    Some(true),
                ),
                Some(false) => tell(
                    "The artist differs.".into(),
                    Say::plain("artist_differs"),
                    Some(false),
                ),
                None => {}
            }
            let year_agrees = match (wanted.year, judged.year) {
                _ if wanted.kind == "artist" => None,
                (Some(ours), Some(theirs)) if ours == theirs => {
                    tell(
                        "The year is the same.".into(),
                        Say::plain("year_same"),
                        Some(true),
                    );
                    Some(true)
                }
                (Some(ours), Some(theirs)) => {
                    tell(
                        format!("The year is {theirs}, not {ours}."),
                        Say::one("year_differs", "theirs", i64::from(theirs))
                            .with("ours", i64::from(ours)),
                        Some(false),
                    );
                    Some(false)
                }
                _ => {
                    tell(
                        "There is no year to compare.".into(),
                        Say::plain("year_unknown"),
                        None,
                    );
                    None
                }
            };
            let length_agrees = match (wanted.duration_ms, minutes) {
                (Some(duration), Some(minutes)) => {
                    let agrees = same_runtime(duration, minutes);
                    let local = (duration + 30_000) / 60_000;
                    let (text, say) = if agrees {
                        (
                            format!("The runtime agrees: {minutes} minutes."),
                            Say::one("runtime_agrees", "minutes", i64::from(minutes)),
                        )
                    } else {
                        (
                            format!("The runtime is {minutes} minutes, the file is {local}."),
                            Say::one("runtime_differs", "theirs", i64::from(minutes))
                                .with("ours", local),
                        )
                    };
                    tell(text, say, Some(agrees));
                    Some(agrees)
                }
                _ if hit.kind == "movie" => {
                    tell(
                        "The runtime is not known yet.".into(),
                        Say::plain("runtime_unknown"),
                        None,
                    );
                    None
                }
                _ => None,
            };
            if judged.title && same > 1 {
                tell(
                    format!("{same} candidates have this title."),
                    Say::one("same_title", "count", same as i64),
                    None,
                );
            }
            Some(Candidate {
                choice: hit.candidate.or(hit.id)?,
                provider_id: hit.id,
                kind: hit.kind.clone(),
                title,
                year: judged.year,
                artist: (!artists.is_empty()).then(|| artists.join(", ")),
                note: details.as_ref().and_then(|d| d.note.clone()),
                poster: details.as_ref().and_then(|d| d.poster.clone()).or_else(|| {
                    // A fingerprint names the albums of a recording.
                    let group = hit.recording.as_ref()?.release_groups.first()?;
                    Some(cache::front_cover("release-group", group.id))
                }),
                album: hit
                    .recording
                    .as_ref()
                    .and_then(|r| Some(r.release_groups.first()?.title.clone()))
                    .or_else(|| details.as_ref().and_then(|d| d.album.clone())),
                duration_ms: song_length(hit),
                duration_here_ms: wanted.song_ms,
                edition: None,
                runtime_minutes: minutes,
                // The list adds what only its own rows know.
                songs_here: None,
                songs_there: details.as_ref().and_then(|d| d.songs).or(hit.songs_min),
                songs_there_to: hit.songs_max.filter(|most| {
                    details.as_ref().and_then(|d| d.songs).is_none() && hit.songs_min != Some(*most)
                }),
                year_here: wanted.year.filter(|_| wanted.kind == "album"),
                year_there: judged.year.filter(|_| wanted.kind == "album"),
                sure: judged.title
                    && same == 1
                    && judged.artist != Some(false)
                    && year_agrees != Some(false)
                    && length_agrees != Some(false)
                    && [year_agrees, length_agrees, judged.artist].contains(&Some(true)),
                why,
                why_say,
                details_pending: judged.unknown
                    || hit.id.is_some_and(|id| cache::record(id).is_none()),
            })
        })
        .collect()
}

/// The candidates of an item, or `None` while they are being read. A failed
/// read is an error.
pub(super) type Found = Option<std::result::Result<Arc<Vec<Hit>>, ()>>;

/// Read the candidates of these items and what is needed to judge them, until
/// `until`.
pub(super) async fn gather(
    pool: &PgPool,
    wanted: &[(Uuid, Wanted)],
    until: Instant,
) -> Result<Vec<Found>> {
    let ids: Vec<_> = wanted.iter().map(|item| item.0).collect();
    let receipts: HashMap<Uuid, Uuid> = sqlx::query_as(
        "SELECT entity_id,lookup_request_key FROM entity_metadata
         WHERE entity_id=ANY($1) AND match_state='needs_review' AND lookup_request_key IS NOT NULL",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let keys: Vec<_> = receipts
        .iter()
        .map(|(item, receipt)| Key::Hits(*item, *receipt))
        .collect();
    for key in &keys {
        cache::want(pool, key.clone());
    }
    cache::wait(&keys, until).await;
    let found = |item: &Uuid| match receipts.get(item) {
        None => Some(Ok(Arc::new(Vec::new()))),
        Some(receipt) => cache::hits(*item, *receipt).map(|hits| hits.ok_or(())),
    };
    let mut open = keys;
    // Records first, then what they leave open.
    for _ in 0..2 {
        let mut missing = Vec::new();
        for (item, wanted) in wanted {
            if let Some(Ok(hits)) = found(item) {
                for hit in hits.iter() {
                    judge(wanted, hit, &mut missing);
                }
            }
        }
        for key in &missing {
            cache::want(pool, key.clone());
        }
        cache::wait(&missing, until).await;
        open.extend(missing);
    }
    if let Some((item, _)) = wanted.first() {
        cache::tell_later(pool, *item, open);
    }
    Ok(wanted.iter().map(|(item, _)| found(item)).collect())
}

#[derive(sqlx::FromRow)]
struct Local {
    id: Uuid,
    library_kind: Kind,
    first: Option<String>,
    last: Option<String>,
    file_id: Option<Uuid>,
    files: i64,
    title: String,
    year: Option<i32>,
    season: Option<i32>,
    episode: Option<i32>,
    disc: Option<i32>,
    track: Option<i32>,
}

/// The folder that holds both paths, which covers every path between them.
fn common_folder(first: &str, last: &str) -> String {
    let parent = |path: &str| {
        path.rsplit_once('/')
            .map(|(folder, _)| folder.split('/').map(str::to_owned).collect::<Vec<_>>())
            .unwrap_or_default()
    };
    parent(first)
        .into_iter()
        .zip(parent(last))
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a)
        .collect::<Vec<_>>()
        .join("/")
}

/// Add the file, the parsed name, the reason and the candidates to each row,
/// and with `songs` the songs of the album candidates.
pub(super) async fn describe(pool: &PgPool, rows: &mut [ReviewRow], songs: bool) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let until = Instant::now() + LIST_WAIT;
    let ids: Vec<_> = rows.iter().map(|row| row.id).collect();
    let locals: Vec<Local> = sqlx::query_as(
        "WITH RECURSIVE tree(root,id) AS (
             SELECT id,id FROM unnest($1::uuid[]) u(id)
             UNION ALL
             SELECT t.root,e.id FROM tree t JOIN entities e ON e.parent_id=t.id
         ), held AS (
             SELECT t.root,min(f.path) AS first,max(f.path) AS last,count(DISTINCT f.id) AS files,
                 (array_agg(f.id ORDER BY f.path))[1] AS file_id
             FROM tree t
             -- Item by item: the tree is short, and as a join this read the
             -- links of all files.
             CROSS JOIN LATERAL (
                 SELECT f.id,f.path FROM entity_files ef JOIN library_files f ON f.id=ef.file_id
                 WHERE ef.entity_id=t.id AND f.status<>'missing' OFFSET 0) f
             GROUP BY t.root
         )
         SELECT e.id,l.kind AS library_kind,h.first,h.last,h.file_id,coalesce(h.files,0) AS files,
                CASE e.kind WHEN 'episode' THEN g.title ELSE e.title END AS title,
                CASE e.kind WHEN 'episode' THEN g.year ELSE e.year END AS year,
                coalesce(s.season_number,ps.season_number) AS season,
                ep.episode_number AS episode,t.disc_number AS disc,t.track_number AS track
         FROM entities e JOIN libraries l ON l.id=e.library_id
         LEFT JOIN entities p ON p.id=e.parent_id LEFT JOIN entities g ON g.id=p.parent_id
         LEFT JOIN entity_specs s ON s.kind='season' AND s.id=e.id LEFT JOIN entity_specs ps ON ps.kind='season' AND ps.id=p.id
         LEFT JOIN entity_specs ep ON ep.kind='episode' AND ep.id=e.id LEFT JOIN entity_specs t ON t.kind='track' AND t.id=e.id
         LEFT JOIN held h ON h.root=e.id WHERE e.id=ANY($1)",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let locals: HashMap<_, _> = locals.into_iter().map(|local| (local.id, local)).collect();

    let items: Vec<(Uuid, String, String)> = rows
        .iter()
        .filter(|row| row.enabled && row.state.as_deref() == Some("needs_selection"))
        .map(|row| (row.id, row.kind.clone(), row.title.clone()))
        .collect();
    let waiting = wanted_all(pool, items).await?;
    let found = gather(pool, &waiting, until).await?;
    let albums: Vec<Uuid> = rows
        .iter()
        .filter(|row| row.kind == "album")
        .map(|row| row.id)
        .collect();
    let counts: HashMap<Uuid, i64> = sqlx::query_as(
        "SELECT parent_id,count(*) FROM entities
         WHERE parent_id=ANY($1) AND kind='track' AND available GROUP BY parent_id",
    )
    .bind(&albums)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    // An album that was matched before knows the songs of that release.
    let editions: HashMap<(Uuid, Uuid), i32> = sqlx::query_as(
        "SELECT album_id,record_id,record_songs FROM album_editions
         WHERE album_id=ANY($1) AND record_id IS NOT NULL AND record_songs IS NOT NULL",
    )
    .bind(&albums)
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(album, record, songs): (Uuid, Uuid, i32)| ((album, record), songs))
    .collect();
    let mut candidates: HashMap<Uuid, Option<Vec<Candidate>>> = waiting
        .iter()
        .zip(found)
        .map(|((id, wanted), found)| {
            let list = found.map(|hits| hits.map_or_else(|()| Vec::new(), |h| assess(&h, wanted)));
            (*id, list)
        })
        .collect();

    for row in rows {
        row.reason_text = reason_text(&row.reason).to_owned();
        match candidates.remove(&row.id) {
            Some(Some(mut list)) => {
                for candidate in &mut list {
                    if row.kind != "album" {
                        break;
                    }
                    candidate.songs_here = counts.get(&row.id).copied();
                    let known = candidate.provider_id.map(|record| (row.id, record));
                    // The edition it was matched to says more than the range.
                    if let Some(songs) = known.and_then(|key| editions.get(&key).copied()) {
                        candidate.songs_there = Some(songs);
                        candidate.songs_there_to = None;
                    }
                    // They follow with a later answer.
                    if songs && let Some(record) = candidate.provider_id {
                        cache::want(pool, Key::Songs(row.id, record));
                        match cache::songs(row.id, record) {
                            Some(found) => candidate.edition = found.as_deref().map(Into::into),
                            None => candidate.details_pending = true,
                        }
                    }
                }
                if let Some(first) = list.first() {
                    row.proposed = Some(first.title.clone());
                }
                row.candidates = list;
            }
            Some(None) => row.candidates_pending = true,
            None => {}
        }
        let Some(local) = locals.get(&row.id) else {
            continue;
        };
        if let (Some(first), Some(last)) = (&local.first, &local.last) {
            // Only an item of one file has a path of its own.
            row.path = (local.files == 1).then(|| first.clone());
            row.folder = Some(common_folder(first, last));
        }
        row.files = local.files;
        row.file_id = local.file_id;
        let name = local
            .first
            .as_deref()
            .filter(|_| local.files == 1)
            .map(|path| crate::library::assigned::parsed(local.library_kind, path));
        row.parsed = Parsed {
            title: Some(local.title.clone()),
            year: local.year,
            season: local.season,
            episodes: local.episode.into_iter().collect(),
            absolute: name.and_then(|name| name.absolute),
            disc: local.disc,
            track: local.track,
        };
    }
    Ok(())
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, default)]
struct Approve {
    /// movie, series, artist, album, track, book or audiobook.
    kind: Option<String>,
    /// Restrict to these items.
    ids: Option<Vec<Uuid>>,
    /// Report what would be accepted and change nothing.
    dry_run: bool,
    /// Items to examine. Defaults to 100, maximum 200.
    limit: Option<i64>,
    /// Continue after the `next` of an earlier response.
    after: Option<Uuid>,
    /// Names what is accepted for an undo. Calls of one action share it. The
    /// server makes one when it is left out.
    batch: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
struct Accepted {
    id: Uuid,
    title: String,
    artist: Option<String>,
    year: Option<i32>,
    candidate: String,
    candidate_year: Option<i32>,
    candidate_artist: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct Skipped {
    id: Uuid,
    title: String,
    /// no_candidates, several_candidates, kind_mismatch, title_differs,
    /// artist_differs, year_differs, candidates_unavailable or review_changed.
    reason: String,
}

#[derive(Serialize, JsonSchema)]
struct Approval {
    dry_run: bool,
    /// Send this to the library's undo to take back what was accepted. Null
    /// with `dry_run`.
    undo: Option<Uuid>,
    /// Queued for matching, or with `dry_run` what would be.
    accepted: Vec<Accepted>,
    skipped: Vec<Skipped>,
    /// Waiting items that this request did not examine.
    remaining: i64,
    next: Option<Uuid>,
}

pub(super) fn kind_fits(item: &str, hit: &str) -> bool {
    match item {
        "series" => matches!(hit, "tv" | "anime"),
        "album" => matches!(hit, "release_group" | "release"),
        "track" => hit == "recording",
        other => hit == other,
    }
}

/// Why the candidates of an item cannot be accepted without a person, or the
/// one that can.
pub(super) fn only<'a>(
    wanted: &Wanted,
    found: &'a Found,
) -> std::result::Result<(&'a Hit, Judged), &'static str> {
    let Some(Ok(hits)) = found else {
        return Err("candidates_unavailable");
    };
    let hit = match hits.as_slice() {
        [] => return Err("no_candidates"),
        [hit] => hit,
        _ => return Err("several_candidates"),
    };
    if !kind_fits(&wanted.kind, &hit.kind) {
        return Err("kind_mismatch");
    }
    let (judged, ..) = judge(wanted, hit, &mut Vec::new());
    // Without the record there is nothing that could speak against it.
    if judged.unknown || judged.failed {
        return Err("candidates_unavailable");
    }
    if !judged.title {
        return Err("title_differs");
    }
    if judged.artist == Some(false) {
        return Err("artist_differs");
    }
    if wanted.video()
        && let (Some(ours), Some(theirs)) = (wanted.year, judged.year)
        && ours.abs_diff(theirs) > 1
    {
        return Err("year_differs");
    }
    Ok((hit, judged))
}

/// Why an item waits, or `None` while its candidates could not all be read.
/// `clear` is what approval accepts.
fn group(wanted: &Wanted, found: &Found) -> Option<&'static str> {
    let Some(Ok(hits)) = found else {
        return None;
    };
    if hits.is_empty() {
        return Some("none");
    }
    let judged: Vec<_> = hits
        .iter()
        .map(|hit| judge(wanted, hit, &mut Vec::new()).0)
        .collect();
    let unread = hits.iter().any(|hit| {
        hit.id
            .is_some_and(|id| !matches!(cache::record(id), Some(Some(_))))
    }) || judged.iter().any(|j| j.unknown || j.failed);
    if unread {
        return None;
    }
    Some(if only(wanted, found).is_ok() {
        "clear"
    } else if hits.len() == 1 {
        "one"
    } else if judged.iter().filter(|j| j.title).count() > 1 {
        "same_name"
    } else {
        "several"
    })
}

/// The group of each of these items, from reads that end by `until`.
pub(super) async fn groups(
    pool: &PgPool,
    items: Vec<(Uuid, String, String)>,
    until: Instant,
) -> Result<Vec<(Uuid, Option<&'static str>)>> {
    let waiting = wanted_all(pool, items).await?;
    let found = gather(pool, &waiting, until).await?;
    Ok(waiting
        .iter()
        .zip(&found)
        .map(|((id, wanted), found)| (*id, group(wanted, found)))
        .collect())
}

/// Fails for a library that is gone or does not look up metadata.
pub(super) async fn library_takes_choices(pool: &PgPool, id: Uuid) -> Result<()> {
    let mut tx = pool.begin().await?;
    if !library_enabled(&mut tx, id).await? {
        return Err(conflict("enrichment_disabled"));
    }
    tx.commit().await?;
    Ok(())
}

async fn approve(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Approve>,
) -> Result<Json<Approval>> {
    if input.ids.as_ref().is_some_and(|ids| ids.len() > 1000) {
        return Err(invalid());
    }
    let until = Instant::now() + APPROVE_WAIT;
    library_takes_choices(&pool, id).await?;
    let size = input.limit.unwrap_or(100).clamp(1, 200);
    let batch = if input.dry_run {
        None
    } else {
        Some(undo::batch(&pool, &actor, input.batch).await?)
    };
    // A dismissed item stays dismissed.
    // Nor is one accepted that needs no choice, so that the count of clear
    // ones is the count accepted.
    // It starts from the few that wait, not from every title.
    let waiting = format!(
        "FROM (SELECT entity_id FROM entity_metadata
            WHERE match_state='needs_review' AND dismissed_fingerprint IS NULL OFFSET 0) m
        CROSS JOIN LATERAL (SELECT id,parent_id,kind,display_title FROM entities
            WHERE id=m.entity_id AND library_id=$1 AND available OFFSET 0) e
        WHERE ($2::text IS NULL OR e.kind=$2) AND ($3::uuid[] IS NULL OR e.id=ANY($3))
          AND ($4::uuid IS NULL OR e.id>$4) AND ({}) IS NULL",
        settles("e.id", "e.parent_id", "e.kind", "true")
    );
    // Compiling these statements takes longer than running them.
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL jit=off").execute(&mut *tx).await?;
    let items: Vec<(Uuid, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT e.id,e.kind,e.display_title {waiting} ORDER BY e.id LIMIT $5"
    )))
    .bind(id)
    .bind(&input.kind)
    .bind(&input.ids)
    .bind(input.after)
    .bind(size)
    .fetch_all(&mut *tx)
    .await?;
    let next = items.last().map(|item| item.0);
    let remaining: i64 = match next {
        Some(last) => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) {waiting}")))
                .bind(id)
                .bind(&input.kind)
                .bind(&input.ids)
                .bind(last)
                .fetch_one(&mut *tx)
                .await?
        }
        None => 0,
    };
    tx.commit().await?;

    let titles: Vec<_> = items.iter().map(|item| item.2.clone()).collect();
    let waiting = wanted_all(&pool, items).await?;
    let found = gather(&pool, &waiting, until).await?;

    let mut report = Approval {
        dry_run: input.dry_run,
        undo: batch,
        accepted: Vec::new(),
        skipped: Vec::new(),
        remaining,
        next: next.filter(|_| remaining > 0),
    };
    for (((item, wanted), found), title) in waiting.iter().zip(&found).zip(titles) {
        let item = *item;
        let outcome = match only(wanted, found) {
            Err(reason) => Err(reason),
            Ok((hit, judged)) => {
                let mut changed = false;
                if let Some(batch) = batch {
                    let choice = hit.candidate.or(hit.id).ok_or_else(invalid)?;
                    let mut tx = pool.begin().await?;
                    undo::remember(&mut tx, batch, Some(actor.0.user), item, choice).await?;
                    if select_in(&mut tx, &item.to_string(), choice).await? {
                        audit(&mut tx, &actor, "metadata.selected", item).await?;
                        tx.commit().await?;
                    } else {
                        changed = true;
                    }
                }
                if changed {
                    Err("review_changed")
                } else {
                    let (candidate, artists) = named(hit);
                    let artists = if artists.is_empty() {
                        hit.id
                            .and_then(cache::record)
                            .flatten()
                            .map_or_else(Vec::new, |d| d.artists.clone())
                    } else {
                        artists
                    };
                    Ok((
                        candidate,
                        judged.year,
                        (!artists.is_empty()).then(|| artists.join(", ")),
                    ))
                }
            }
        };
        match outcome {
            Ok((candidate, candidate_year, candidate_artist)) => report.accepted.push(Accepted {
                id: item,
                title,
                artist: wanted.artist.clone(),
                year: wanted.year,
                candidate,
                candidate_year,
                candidate_artist,
            }),
            Err(reason) => report.skipped.push(Skipped {
                id: item,
                title,
                reason: reason.into(),
            }),
        }
    }
    Ok(Json(report))
}
