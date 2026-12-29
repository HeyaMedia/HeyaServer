//! Settle a song from the track list of its matched album, when its tags name
//! no recording. A lookup leaves such a song in review when MusicBrainz lists
//! it several times, and the album says which of those it can be.
//!
//! - One candidate of the lookup is on the list, and its length agrees.
//! - Several are, and agree in length. A file that says explicit or clean gets
//!   the recording of that kind. Otherwise it gets the one on the most
//!   editions. In a tie, entries with the same notes on separate editions are
//!   one song. Any other tie stays for the user.
//! - No candidate of the lookup answers, or it had none, and one recording on
//!   the list has the song's title and length. Where no edition gives a
//!   length, the title alone must name one recording.
//! - The list holds nothing of it, and one candidate of the song's artist has
//!   its title and length. That is the song on another release.
//!
//! A new song is compared before its lookup. The other songs are compared by a
//! pass beside the metadata consumer, once for each state of the song and its
//! album. `recording_choice` on a song says which rule chose its recording.
//! The same pass runs [`tagged`] over the songs matched by a tagged ID.

pub(super) mod tagged;
mod translated;

use super::{
    PROVIDER_ORDINAL, evidence, hierarchy, snapshots, storefront,
    work::{self, ACTIVE_LIBRARIES},
};
use anyhow::Result;
use futures_util::StreamExt;
use heya_metadata_client::api::versions::{
    Agreement, LISTED_MS, Rule, SAME_CUT_MS, Word, agreement as compared, only_edit_differs,
    only_fit, same_cut, same_names, spelled, words,
};
use heya_metadata_client::{
    Client, Error, Read, Uuid,
    api::{Claims, Detail, Hit, Link},
};
use sqlx::{PgPool, postgres::PgAdvisoryLock};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    time::{Duration, Instant},
};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

/// The detail that says which rule chose a song's recording.
pub(super) use ::server::metadata::snapshots::CHOICE;
/// The detail that says why the album's list did not settle a song.
const REASON: &str = "album_list_reason";
/// Songs of an edition that say which album it is, when all are there.
const WHOLE: usize = 5;
const PAUSE: Duration = Duration::from_secs(60);
/// The rest after a run that left nothing. Each run reads every match, so an idle
/// server does not do it each minute.
const IDLE: Duration = Duration::from_secs(300);
const SOON: Duration = Duration::from_secs(5);
/// The longest wait of a song or album that gives no answer.
const LONGEST: Duration = Duration::from_secs(3_600);
/// What one run may spend, so that the service has room for matching.
const BUDGET: Duration = Duration::from_secs(10);
/// What one run may spend on each of the two passes that look through the whole
/// library: shared recordings, and titles in another script.
const WHOLE_LIBRARY: Duration = Duration::from_secs(30);
/// Albums compared side by side.
const ALBUMS: usize = 16;
fn plain(text: &str) -> String {
    text.nfkd()
        .filter(|c| !is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase()
}

/// A title without the featured artists, which tags and records put
/// differently.
fn unfeatured(title: &str) -> String {
    let mut text = plain(title).replace('[', "(").replace(']', ")");
    let named = |rest: &str| {
        ["feat", "ft", "featuring"].iter().any(|word| {
            rest.strip_prefix(word)
                .is_some_and(|rest| rest.starts_with(['.', ' ']))
        })
    };
    let mut from = 0;
    while let Some(open) = text[from..].find('(').map(|at| at + from) {
        if !named(&text[open + 1..]) {
            from = open + 1;
            continue;
        }
        let mut depth = 0;
        let close = text[open..].char_indices().find_map(|(at, c)| {
            depth += i32::from(c == '(') - i32::from(c == ')');
            (depth == 0).then_some(open + at + 1)
        });
        text.replace_range(open..close.unwrap_or(text.len()), " ");
        from = open;
    }
    // Unbracketed, "ft" without its dot can be feet.
    let credited = |rest: &str| {
        ["feat ", "feat.", "ft.", "featuring "]
            .iter()
            .any(|mark| rest.starts_with(mark))
    };
    while let Some(at) = text
        .match_indices(' ')
        .find_map(|(at, _)| credited(&text[at + 1..]).then_some(at))
    {
        let rest = &text[at + 1..];
        let end = [rest.find('('), rest.find(" - ")]
            .into_iter()
            .flatten()
            .min()
            .map_or(text.len(), |end| at + 1 + end);
        text.replace_range(at..end, "");
    }
    text
}

fn letters(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).collect()
}

/// The title to compare, and whether it named the original mix, which many
/// stores leave out.
pub(super) fn key(title: &str) -> (String, bool) {
    let mut text = unfeatured(title);
    let mut original = false;
    for mark in ["(original mix)", "- original mix"] {
        original |= text.contains(mark);
        text = text.replace(mark, " ");
    }
    (letters(&text), original)
}

/// The title of any version of the song.
fn base(title: &str) -> String {
    let text = unfeatured(title);
    let bare = text.split(" - ").next().unwrap_or(&text);
    let bare = letters(bare.split('(').next().unwrap_or_default());
    if bare.is_empty() {
        letters(&text)
    } else {
        bare
    }
}

fn versions(title: &str) -> BTreeSet<Word> {
    let mut found = words(&unfeatured(title));
    // Accent folding takes the voicing marks of kana along.
    if title
        .chars()
        .any(|c| ('\u{30a1}'..='\u{30fa}').contains(&c))
    {
        found.extend(words(title));
    }
    found
}

#[derive(sqlx::FromRow)]
struct Song {
    id: Uuid,
    album: Uuid,
    title: String,
    album_title: String,
    duration_ms: Option<i64>,
    disc: Option<i32>,
    number: Option<i32>,
}

impl Song {
    /// The songs of one album with one statement, placed files left out.
    async fn of_album(pool: &PgPool, album: Uuid) -> sqlx::Result<Vec<Self>> {
        sqlx::query_as(
            "SELECT t.id,t.parent_id AS album,t.title,al.title AS album_title,
                    t.duration_ms::bigint AS duration_ms,
                    tr.disc_number AS disc,tr.track_number AS number
             FROM entities t JOIN entity_specs tr ON tr.kind='track' AND tr.id=t.id
             JOIN entities al ON al.id=t.parent_id
             WHERE t.parent_id=$1 AND t.available AND NOT EXISTS (SELECT FROM entity_files x
                 JOIN file_details d ON d.file_id=x.file_id AND d.key='assigned'
                 WHERE x.entity_id=t.id)
             ORDER BY t.id",
        )
        .bind(album)
        .fetch_all(pool)
        .await
    }

    async fn read(pool: &PgPool, id: Uuid) -> sqlx::Result<Option<Self>> {
        // A file that an administrator placed keeps its own decision.
        sqlx::query_as(
            "SELECT t.id,t.parent_id AS album,t.title,al.title AS album_title,
                    t.duration_ms::bigint AS duration_ms,
                    tr.disc_number AS disc,tr.track_number AS number
             FROM entities t JOIN entity_specs tr ON tr.kind='track' AND tr.id=t.id
             JOIN entities al ON al.id=t.parent_id
             WHERE t.id=$1 AND t.available AND NOT EXISTS (SELECT FROM entity_files x
                 JOIN file_details d ON d.file_id=x.file_id AND d.key='assigned'
                 WHERE x.entity_id=t.id)",
        )
        .bind(id)
        .fetch_optional(pool)
        .await
    }

    fn fits(&self, link: &Link, near: bool) -> bool {
        self.duration_ms
            .zip(link.duration_ms)
            .is_some_and(|(a, b)| {
                // Far off, both titles have to say the same about the version.
                same_cut(a, b)
                    || !near
                        && only_fit(a, b)
                        && spelled(&unfeatured(&self.title)) == spelled(&unfeatured(&link.title))
            })
    }

    /// Whether a title names no one and nothing that ours lacks, or ours it.
    fn names_agree(&self, title: &str) -> bool {
        same_names(
            &unfeatured(&self.title),
            &unfeatured(title),
            &plain(&self.album_title),
        )
    }

    /// The version words of a title. One that the album's own title holds
    /// tells no versions apart.
    fn versions(&self, title: &str) -> BTreeSet<Word> {
        let album = versions(&self.album_title);
        let mut words = versions(title);
        words.retain(|word| !album.contains(word));
        words
    }
}

/// The titles and lengths of an album's songs, to compare with its editions.
pub(super) async fn songs(pool: &PgPool, album: Uuid) -> sqlx::Result<Vec<(String, i64)>> {
    let songs: Vec<(String, Option<i64>)> = sqlx::query_as(
        "SELECT title,duration_ms::bigint FROM entities
         WHERE parent_id=$1 AND kind='track' AND available",
    )
    .bind(album)
    .fetch_all(pool)
    .await?;
    Ok(songs
        .into_iter()
        .map(|(title, length)| (key(&title).0, length.unwrap_or_default()))
        .collect())
}

/// How well an edition fits the files: how many songs it has at their length,
/// how many by title alone, and then the fewest others.
pub(super) fn agreement(songs: &[(String, i64)], list: &[Link]) -> (usize, usize, isize) {
    let mut listed: HashMap<String, Vec<i64>> = HashMap::new();
    let mut tracks = 0;
    for (_, link) in recordings(list) {
        tracks += 1;
        let titles: BTreeSet<_> = std::iter::once(&link.title)
            .chain(link.titles.values())
            .map(|title| key(title).0)
            .collect();
        for title in titles {
            let lengths = listed.entry(title).or_default();
            lengths.push(link.duration_ms.unwrap_or_default());
        }
    }
    let found: Vec<_> = songs
        .iter()
        .filter_map(|(title, length)| Some((*length, listed.get(title)?)))
        .collect();
    let close = found
        .iter()
        .filter(|(length, lengths)| lengths.iter().any(|l| same_cut(*l, *length)))
        .count();
    (close, found.len(), -tracks)
}

/// The recordings of a track list.
pub(super) fn recordings(links: &[Link]) -> impl Iterator<Item = (Uuid, &Link)> {
    links.iter().filter_map(|link| {
        let recording = matches!(link.relation.as_str(), "track" | "store_track")
            && link.target.as_ref()?.kind == "recording";
        Some((link.entity_id.filter(|id| recording && !id.is_nil())?, link))
    })
}

/// The one recording on the list with the song's title and length. A store's
/// copies count only when MusicBrainz lists no such recording.
fn titled(song: &Song, links: &[Link]) -> Option<Uuid> {
    titled_within(song, links, true)
        .or_else(|| titled_within(song, links, false))
        .or_else(|| unmeasured(song, links))
}

/// The only recording on the list with the song's title, when no edition says
/// how long it is.
fn unmeasured(song: &Song, links: &[Link]) -> Option<Uuid> {
    let wanted = key(&song.title);
    if wanted.0.is_empty() {
        return None;
    }
    let mut only = None;
    for (id, link) in recordings(links) {
        let mut titles = std::iter::once(&link.title).chain(link.titles.values());
        if !titles.any(|title| key(title) == wanted) {
            continue;
        }
        if link.duration_ms.is_some_and(|ms| ms > 0) || only.is_some_and(|other| other != id) {
            return None;
        }
        only = Some(id);
    }
    only
}

fn titled_within(song: &Song, links: &[Link], near: bool) -> Option<Uuid> {
    let (wanted, original) = key(&song.title);
    if wanted.is_empty() {
        return None;
    }
    for relation in ["track", "store_track"] {
        let mut found = BTreeSet::new();
        let mut dropped = false;
        for (id, link) in recordings(links) {
            if link.relation != relation || !song.fits(link, near) {
                continue;
            }
            for title in std::iter::once(&link.title).chain(link.titles.values()) {
                let (other, mix) = key(title);
                if other == wanted {
                    found.insert(id);
                    dropped |= mix != original;
                }
            }
        }
        let mut found = found.into_iter();
        let Some(id) = found.next() else {
            continue;
        };
        // A store's copy of the same song is not another version of it.
        let length = recordings(links)
            .find(|(other, _)| *other == id)
            .and_then(|(_, link)| link.duration_ms);
        let copy = |link: &Link| {
            link.relation == "store_track"
                && key(&link.title).0 == wanted
                && length
                    .zip(link.duration_ms)
                    .is_some_and(|(a, b)| same_cut(a, b))
        };
        // "(Original Mix)" is the bare title only when no other version of
        // the song has this length.
        let other = dropped
            && recordings(links).any(|(other, link)| {
                other != id
                    && song.fits(link, near)
                    && !copy(link)
                    && base(&link.title) == base(&song.title)
            });
        return (found.next().is_none() && !other).then_some(id);
    }
    None
}

/// The candidates of the lookup that the list holds, at the song's length.
#[derive(Debug)]
enum Offer {
    Nothing,
    /// The list holds no candidate.
    Unlisted,
    /// The list holds no other candidate.
    Only(Uuid),
    /// One entry, whose record has to say the version that the list leaves out.
    Noted(Uuid),
    Several(Vec<Uuid>),
}

fn offered(song: &Song, candidates: &[Hit], links: &[Link]) -> Offer {
    match offered_within(song, candidates, links, true) {
        // Several with other lengths say nothing about ours.
        Offer::Nothing => match offered_within(song, candidates, links, false) {
            Offer::Several(_) => Offer::Nothing,
            offer => offer,
        },
        offer => offer,
    }
}

fn offered_within(song: &Song, candidates: &[Hit], links: &[Link], near: bool) -> Offer {
    let is = |hit: &Hit, id: Uuid, link: &Link| {
        let Some(target) = link.target.as_ref() else {
            return false;
        };
        hit.id == Some(id)
            || hit.musicbrainz.is_some_and(|mbid| {
                target.scheme == "musicbrainz" && target.value == mbid.to_string()
            })
            || hit.store.as_ref().is_some_and(|store| {
                (target.scheme == store.provider && target.value == store.id)
                    || link.external_ids.get(&store.provider) == Some(&store.id)
            })
    };
    let mut on = BTreeSet::new();
    let mut fitting = BTreeSet::new();
    let mut short = BTreeSet::new();
    let mut unsaid = BTreeSet::new();
    let ours = song.versions(&song.title);
    for (id, link) in recordings(links) {
        if candidates.iter().any(|hit| is(hit, id, link)) {
            on.insert(id);
            let theirs = song.versions(&link.title);
            let agreed = if song.names_agree(&link.title) {
                compared(&ours, &theirs)
            } else {
                Agreement::Other
            };
            if agreed != Agreement::Same
                && theirs.is_subset(&ours)
                && song.names_agree(&link.title)
                && song.fits(link, true)
            {
                unsaid.insert(id);
            }
            match agreed {
                Agreement::Same if song.fits(link, near) => {
                    fitting.insert(id);
                }
                Agreement::IfAlone if song.fits(link, true) => {
                    short.insert(id);
                }
                _ => {}
            }
        }
    }
    // A title that leaves out "radio" or "edit" is that cut when the list
    // holds no other version of the song at this length.
    if fitting.is_empty()
        && short.len() == 1
        && recordings(links).all(|(id, link)| {
            short.contains(&id) || !song.fits(link, true) || base(&link.title) != base(&song.title)
        })
    {
        fitting = short;
    }
    // "Akustik" in the file's title can stand in the record's note alone.
    if fitting.is_empty()
        && unsaid.len() == 1
        && recordings(links).all(|(id, link)| {
            unsaid.contains(&id) || !song.fits(link, true) || base(&link.title) != base(&song.title)
        })
        && let Some(id) = unsaid.pop_first()
    {
        return Offer::Noted(id);
    }
    match (on.len(), fitting.len()) {
        (0, _) => Offer::Unlisted,
        (1, 1) => fitting.pop_first().map_or(Offer::Nothing, Offer::Only),
        (_, 2..) => Offer::Several(fitting.into_iter().collect()),
        _ => Offer::Nothing,
    }
}

/// Whether a text says explicit or clean, in words of its own.
fn advised(text: &str) -> (bool, bool) {
    let text = plain(text);
    let mut words = text.split(|c: char| !c.is_alphanumeric());
    words
        .by_ref()
        .fold((false, false), |(explicit, clean), word| {
            (explicit || word == "explicit", clean || word == "clean")
        })
}

/// The bracketed parts of a title or file name.
fn bracketed(text: &str) -> String {
    text.split(['(', '['])
        .skip(1)
        .filter_map(|part| Some(&part[..part.find([')', ']'])?]))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether the song's files say that it is explicit or clean. None when they
/// say nothing, or both.
async fn advisory(pool: &PgPool, song: &Song) -> sqlx::Result<Option<bool>> {
    let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT f.path,d.key,d.value FROM entity_files x
         JOIN library_files f ON f.id=x.file_id
         LEFT JOIN file_details d ON d.file_id=f.id AND d.key IN
             ('probe_music_tag_itunesadvisory','probe_music_tag_advisory','probe_music_tag_rating')
         WHERE x.entity_id=$1",
    )
    .bind(song.id)
    .fetch_all(pool)
    .await?;
    let (mut explicit, mut clean) = advised(&bracketed(&song.title));
    for (path, key, value) in rows {
        let name = path.rsplit('/').next().unwrap_or(&path);
        let (mut says_explicit, mut says_clean) = advised(&bracketed(name));
        if let (Some(key), Some(value)) = (key, value) {
            let (tag_explicit, tag_clean) = advised(&value);
            // iTunes writes 1 or 4 for explicit and 2 for clean.
            let itunes = key == "probe_music_tag_itunesadvisory";
            says_explicit |= tag_explicit || itunes && matches!(value.trim(), "1" | "4");
            says_clean |= tag_clean || itunes && value.trim() == "2";
        }
        explicit |= says_explicit;
        clean |= says_clean;
    }
    Ok((explicit != clean).then_some(explicit))
}

/// A recording that the service has read: what it says about its version.
struct Version {
    id: Uuid,
    note: String,
}

/// None while the recording is not read yet.
async fn version(client: &Client, id: Uuid, language: Option<&str>) -> Option<Version> {
    let Ok(Read::Found { value, .. }) = client.record(id, language, None).await else {
        return None;
    };
    let note = match value.record.detail {
        Detail::Recording(recording) => recording.disambiguation.unwrap_or_default(),
        _ => String::new(),
    };
    Some(Version {
        id,
        note: format!("{note} ({})", value.record.title),
    })
}

/// The recording of the file's kind, or else the one on the most editions.
fn chosen(
    found: &[Version],
    explicit: Option<bool>,
    editions: &[Vec<Link>],
) -> Option<(Uuid, &'static str)> {
    let mut left: Vec<&Version> = found.iter().collect();
    if let Some(explicit) = explicit {
        // Records of the file's kind, or else those not of the other kind.
        let says = |version: &Version, explicit: bool| {
            let said = advised(&version.note);
            if explicit { said.0 } else { said.1 }
        };
        if left.iter().any(|v| says(v, explicit)) {
            left.retain(|v| says(v, explicit));
        } else if left.iter().any(|v| says(v, !explicit)) {
            left.retain(|v| !says(v, !explicit));
        }
        if let [only] = left.as_slice()
            && found.len() > 1
        {
            return Some((only.id, "advisory"));
        }
    }
    let mut counts: Vec<(usize, Uuid)> = left
        .iter()
        .map(|version| {
            let held = editions
                .iter()
                .filter(|list| recordings(list).any(|(id, _)| id == version.id))
                .count();
            (held, version.id)
        })
        .collect();
    counts.sort_by_key(|count| std::cmp::Reverse(count.0));
    match counts.as_slice() {
        [(_, id)] => Some((*id, "most_editions")),
        [(most, id), (next, _), ..] if most > next => Some((*id, "most_editions")),
        // The same song entered again for another edition. When one edition
        // holds two of them, or their notes differ, they are not the same.
        [_, _, ..] => {
            let same = left.windows(2).all(|pair| {
                advised(&pair[0].note) == advised(&pair[1].note)
                    && compared(&versions(&pair[0].note), &versions(&pair[1].note))
                        == Agreement::Same
            });
            let apart = editions.iter().all(|list| {
                let held: BTreeSet<Uuid> = recordings(list)
                    .map(|(id, _)| id)
                    .filter(|id| left.iter().any(|version| version.id == *id))
                    .collect();
                held.len() <= 1
            });
            let first = left.iter().map(|version| version.id).min();
            first.filter(|_| same && apart).map(|id| (id, "same_song"))
        }
        [] => None,
    }
}

/// Record which rule chose the song's recording. The row can still wait for
/// the record to be published.
pub(super) async fn mark(pool: &PgPool, song: Uuid, id: Uuid, rule: &str) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
         SELECT 'detail',entity_id,$3,0,$4 FROM entity_metadata
         WHERE entity_id=$1 AND (provider_entity_key=$2 OR refresh_request_key IS NOT NULL)
         ON CONFLICT(entity_id,key,ordinal) WHERE field_type='detail' DO UPDATE SET value=excluded.value",
    )
    .bind(song)
    .bind(id)
    .bind(CHOICE)
    .bind(rule)
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether the song's tags give a recording code that the list contradicts.
fn contradicts(ids: &Claims, id: Uuid, links: &[Link]) -> bool {
    let Some(code) = ids.get("isrc") else {
        return false;
    };
    let code = code.replace(['-', ' '], "");
    let listed: Vec<&String> = recordings(links)
        .filter(|(other, _)| *other == id)
        .filter_map(|(_, link)| link.external_ids.get("isrc"))
        .collect();
    !listed.is_empty()
        && !listed.iter().any(|codes| {
            codes
                .split([',', ';'])
                .any(|other| other.replace(['-', ' '], "").eq_ignore_ascii_case(&code))
        })
}

/// Whether the list bears out the album: a tag names its record, or half of
/// its songs are on it. An album that only its name chose can be another one.
async fn borne_out(
    pool: &PgPool,
    album: Uuid,
    links: &[Link],
    editions: &[Vec<Link>],
) -> sqlx::Result<bool> {
    let tagged: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM entity_fields WHERE field_type='detail' AND entity_id=$1 AND ordinal<$2
             AND key IN ('musicbrainz','musicbrainz_release','apple','deezer')
             -- A store's number in the form of an ID says nothing.
             AND value !~ '^(.)\\1{7}-')",
    )
    .bind(album)
    .bind(PROVIDER_ORDINAL)
    .fetch_one(pool)
    .await?;
    if tagged {
        return Ok(true);
    }
    let songs: Vec<(String, Option<Uuid>)> = sqlx::query_as(
        "SELECT t.title,m.provider_entity_key FROM entities t
         LEFT JOIN entity_metadata m ON m.entity_id=t.id
         WHERE t.parent_id=$1 AND t.kind='track' AND t.available",
    )
    .bind(album)
    .fetch_all(pool)
    .await?;
    let titles: BTreeSet<String> = recordings(links).map(|(_, l)| base(&l.title)).collect();
    let held: BTreeSet<Uuid> = recordings(links).map(|(id, _)| id).collect();
    let agree = songs
        .iter()
        .filter(|(title, id)| {
            titles.contains(&base(title)) || id.is_some_and(|id| held.contains(&id))
        })
        .count();
    if agree * 2 >= songs.len() {
        return Ok(true);
    }
    // A folder can hold more albums than the one it is named after. Then the
    // files hold every song of some edition.
    let ours: BTreeSet<String> = songs.iter().map(|(title, _)| key(title).0).collect();
    Ok(editions.iter().any(|list| {
        let mut tracks = 0;
        recordings(list).all(|(_, link)| {
            tracks += 1;
            std::iter::once(&link.title)
                .chain(link.titles.values())
                .any(|title| ours.contains(&key(title).0))
        }) && tracks >= WHOLE
    }))
}

/// Whether a song in another place on the album is already this recording. A
/// second file of the same title and length is a copy, and can be it too.
async fn taken(pool: &PgPool, song: &Song, id: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM entities t JOIN entity_specs tr ON tr.kind='track' AND tr.id=t.id
             JOIN entity_metadata m ON m.entity_id=t.id AND m.provider_entity_key=$3
             WHERE t.parent_id=$1 AND t.id<>$2 AND t.available
               AND (tr.disc_number,tr.track_number) IS DISTINCT FROM ($4,$5)
               AND NOT (lower(t.title)=lower($6) AND abs(t.duration_ms-$7) IS NOT NULL
                   AND abs(t.duration_ms-$7)<=$8))",
    )
    .bind(song.album)
    .bind(song.id)
    .bind(id)
    .bind(song.disc)
    .bind(song.number)
    .bind(&song.title)
    .bind(song.duration_ms)
    .bind(SAME_CUT_MS as i64)
    .fetch_one(pool)
    .await
}

/// The recording of a new song that needs no lookup.
pub(super) async fn unasked(
    pool: &PgPool,
    song: Uuid,
    links: &[Link],
    editions: &[Vec<Link>],
) -> Result<Option<Uuid>> {
    let Some(song) = Song::read(pool, song).await? else {
        return Ok(None);
    };
    let Some(id) = titled(&song, links) else {
        return Ok(None);
    };
    if !borne_out(pool, song.album, links, editions).await? || taken(pool, &song, id).await? {
        return Ok(None);
    }
    tracing::info!(target: "heya::metadata::listed", song=%song.title, recording=%id, "on its album's list by title and length");
    Ok(Some(id))
}

/// A song in review or without a match, under a matched album.
#[derive(sqlx::FromRow)]
struct Waiting {
    song: Uuid,
    version: String,
    state: String,
    receipt: Option<Uuid>,
    album: Uuid,
    record: Uuid,
    document: String,
    release: Option<String>,
}

#[derive(Default)]
struct Pass {
    /// Songs compared, as their row and album record were then.
    seen: HashMap<Uuid, (String, Uuid)>,
    /// Matched songs whose tagged ID is checked, likewise.
    checked: HashMap<Uuid, (String, Option<Uuid>)>,
    /// The checks of earlier runs of the server are read.
    loaded: bool,
    /// The songs that the tagged ID check reads.
    matched: tagged::Rows,
    /// Songs and albums that gave no answer: not before when, and the pause
    /// that led there. Others get their turn meanwhile.
    later: HashMap<Uuid, (Instant, Duration)>,
    cache: hierarchy::EditionCache,
    /// The albums and shared recordings that the two other passes still do.
    titles: translated::Open,
    shared: super::song_version::crossed::Open,
}

impl Pass {
    fn waits(&self, id: Uuid, now: Instant) -> bool {
        self.later.get(&id).is_some_and(|(until, _)| *until > now)
    }

    fn put_off(&mut self, id: Uuid) {
        let pause = self
            .later
            .get(&id)
            .map_or(PAUSE, |(_, pause)| (*pause * 2).min(LONGEST));
        self.later.insert(id, (Instant::now() + pause, pause));
    }
}

/// An answer that settling a song needs is missing. Ask again later.
/// The one candidate of our artist with the song's title and length. The song
/// did not refuse it before.
async fn alone(
    pool: &PgPool,
    song: &Song,
    artist: Option<&str>,
    candidates: &[Hit],
) -> sqlx::Result<Option<Uuid>> {
    let wanted = key(&song.title);
    let Some((artist, ours)) = artist.zip(song.duration_ms.filter(|ms| *ms > 0)) else {
        return Ok(None);
    };
    let refused: Vec<String> = sqlx::query_scalar(
        "SELECT lower(value) FROM entity_fields
         WHERE field_type='detail' AND entity_id=$1 AND key='musicbrainz_rejected'",
    )
    .bind(song.id)
    .fetch_all(pool)
    .await?;
    let fitting: BTreeSet<Uuid> = candidates
        .iter()
        .filter(|hit| {
            hit.kind == "recording"
                && !wanted.0.is_empty()
                && key(&hit.title) == wanted
                && hit
                    .artist
                    .as_deref()
                    .is_some_and(|credit| evidence::leads(artist, credit))
                && hit.duration_ms.is_some_and(|theirs| same_cut(ours, theirs))
        })
        .filter_map(|hit| hit.id)
        .collect();
    let mut fitting = fitting.into_iter();
    let one = fitting.next().filter(|_| fitting.next().is_none());
    Ok(one.filter(|id| !refused.contains(&id.to_string())))
}

const UNREAD: &str = "unread";

/// The batches of the choices by place and by the other list rules, so that
/// each can be taken back by itself.
const OWN_PLACE: Uuid = Uuid::from_u128(0x01a2_b000_0000_7000_8000_0000_5afe_0004);
const BY_LIST: Uuid = Uuid::from_u128(0x01a2_b000_0000_7000_8000_0000_5afe_0005);

/// The entry at the song's own disc and place, when its plain title is ours, its
/// length is within `LISTED_MS` and neither side names a version or a person
/// that the other lacks. "Radio" and "edit" may be left out. Every edition that
/// has such an entry must have the same one.
fn own_place(song: &Song, editions: &[Vec<Link>]) -> Option<Uuid> {
    let number = song.number?;
    let ours = song.duration_ms.filter(|ms| *ms > 0)?;
    let found: BTreeSet<Uuid> = editions
        .iter()
        .flat_map(|list| recordings(list))
        .filter(|(_, link)| {
            link.relation == "track"
                && link.medium.unwrap_or(1) == song.disc.unwrap_or(1)
                && link.position == Some(number)
                && base(&link.title) == base(&song.title)
                && link
                    .duration_ms
                    .is_some_and(|ms| ours.abs_diff(ms) <= LISTED_MS)
                && only_edit_differs(&song.versions(&song.title), &song.versions(&link.title))
                && song.names_agree(&link.title)
        })
        .map(|(id, _)| id)
        .collect();
    let [id] = found.into_iter().collect::<Vec<_>>()[..] else {
        return None;
    };
    Some(id)
}

/// Compare one song, and bind it. Returns why it stays as it is, if it does.
async fn settle(
    pool: &PgPool,
    client: &Client,
    cache: &mut hierarchy::EditionCache,
    waiting: &Waiting,
    editions: &[Vec<Link>],
    links: &[Link],
    claimed: Claims,
) -> Result<&'static str> {
    let Some(song) = Song::read(pool, waiting.song).await? else {
        return Ok("gone or placed by hand");
    };
    let job = match work::Job::find(pool, song.id).await {
        Ok(job) => job,
        Err(sqlx::Error::RowNotFound) => return Ok("changed"),
        Err(error) => return Err(error.into()),
    };
    if job.match_state != waiting.state || job.review_choice_key.is_some() {
        return Ok("changed");
    }
    let Some(mut wanted) = evidence::load_with(
        &mut *pool.acquire().await?,
        job.id,
        job.language.as_deref(),
        Some(claimed),
    )
    .await?
    else {
        return Ok("no evidence");
    };
    if wanted.kind != "recording" {
        return Ok("tagged");
    }
    // A tagged recording has its own rule, unless MusicBrainz merged it away.
    // The service does not know such an ID, so it says nothing any more.
    if let Some(id) = wanted.ids.get("musicbrainz") {
        let Ok(id) = id.parse::<Uuid>() else {
            return Ok("tagged");
        };
        match client.record(id, None, None).await {
            Err(Error::Service {
                status: 404 | 410, ..
            }) => {
                wanted.ids.remove("musicbrainz");
            }
            Ok(_) => return Ok("tagged"),
            Err(error) => {
                let error = anyhow::Error::from(error);
                if work::away(&error) {
                    return Err(error);
                }
                tracing::debug!(target: "heya::metadata::listed", %error, "could not look for a tagged recording");
                return Ok(UNREAD);
            }
        }
    }
    let candidates = match waiting.receipt {
        Some(receipt) if job.match_state == "needs_review" => {
            match super::acoustid::answer(pool, client, receipt).await {
                Ok(result) if result.request_id == receipt => result.candidates,
                // Without the candidates it is not known what was offered.
                Ok(_)
                | Err(Error::Service {
                    status: 404 | 410, ..
                }) => return Ok("suggestions expired"),
                Err(error) => {
                    let error = anyhow::Error::from(error);
                    if work::away(&error) {
                        return Err(error);
                    }
                    tracing::warn!(target: "heya::metadata::listed", %error, "could not read a song's candidates");
                    return Ok(UNREAD);
                }
            }
        }
        _ if job.match_state == "needs_review" => return Ok("suggestions expired"),
        _ => Vec::new(),
    };
    let language = heya_metadata_client::api::locale(job.language.as_deref());
    let offer = match offered(&song, &candidates, links) {
        Offer::Nothing | Offer::Unlisted => {
            titled(&song, links).map_or(Offer::Nothing, Offer::Only)
        }
        offer => offer,
    };
    // Off the list, the one candidate of our artist with the title and length
    // is the song on another release.
    let (offer, elsewhere) = match offer {
        Offer::Nothing | Offer::Unlisted => {
            let artist = wanted.hints.as_ref().and_then(|h| h.artist.as_deref());
            match alone(pool, &song, artist, &candidates).await? {
                Some(id) => (Offer::Only(id), true),
                None => (Offer::Nothing, false),
            }
        }
        offer => (offer, false),
    };
    let (offer, placed) = match offer {
        Offer::Nothing | Offer::Unlisted => match own_place(&song, editions) {
            Some(id) => (Offer::Only(id), true),
            None => (Offer::Nothing, false),
        },
        offer => (offer, false),
    };
    let ids = match &offer {
        Offer::Nothing | Offer::Unlisted => return Ok("not on the list at this length"),
        Offer::Only(id) | Offer::Noted(id) => std::slice::from_ref(id),
        Offer::Several(ids) => ids.as_slice(),
    };
    if !elsewhere && !borne_out(pool, song.album, links, editions).await? {
        return Ok("album not borne out");
    }
    // Publishing an unread record would leave the song to wait for it.
    let mut found = Vec::new();
    for &id in ids {
        let Some(read) = version(client, id, language).await else {
            return Ok(UNREAD);
        };
        // A note that the file does not share, such as "clean", is read by
        // the advisory rule; "live" or "instrumental" rules it out. The only
        // entry on the album's own list is ours, whatever its note.
        let ours = song.versions(&song.title);
        let said = song.versions(&read.note);
        if placed {
            // The record's note can name a version that the list leaves out.
            if only_edit_differs(&ours, &said) || said.is_subset(&ours) {
                found.push(read);
            }
        } else if matches!(offer, Offer::Noted(_)) {
            if compared(&ours, &said) == Agreement::Same {
                found.push(read);
            }
        } else if (ids.len() == 1 && !elsewhere)
            || said.difference(&ours).all(|word| {
                word.rule() == Rule::Prefer || word.rule() == Rule::Cut && ids.len() == 1
            })
        {
            found.push(read);
        }
    }
    let choice = match offer {
        Offer::Several(_) => chosen(&found, advisory(pool, &song).await?, editions),
        _ => {
            let rule = if placed {
                "own_place"
            } else if elsewhere {
                "only_candidate"
            } else {
                "album_track"
            };
            found.first().map(|read| (read.id, rule))
        }
    };
    let Some((id, rule)) = choice else {
        return Ok(if found.is_empty() {
            "another version"
        } else {
            "several fit"
        });
    };
    if contradicts(&wanted.ids, id, links)
        || taken(pool, &song, id).await?
        || tagged::rejected(pool, &[song.id], links)
            .await?
            .get(&song.id)
            .is_some_and(|refused| refused.contains(&id))
    {
        return Ok("refused or taken");
    }
    // The list chose the record, so a store ID of another release is no claim.
    wanted.ids.clear();
    let batch = if rule == "own_place" {
        OWN_PLACE
    } else {
        BY_LIST
    };
    let mut tx = pool.begin().await?;
    crate::http::admin::undo::remember_rule(&mut tx, batch, song.id, id)
        .await
        .map_err(|_| anyhow::anyhow!("could not keep the old match"))?;
    tx.commit().await?;
    snapshots::initial(pool, client, &job, id, &wanted, cache).await?;
    mark(pool, song.id, id, rule).await?;
    tracing::info!(target: "heya::metadata::listed", song=%song.title, recording=%id, rule, "settled a song under its album");
    Ok("matched")
}

/// Keep why the album's list did not settle a song, for the review screen.
async fn keep_reason(pool: &PgPool, song: Uuid, reason: &str) -> sqlx::Result<()> {
    if matches!(reason, "matched" | "changed" | "gone or placed by hand") {
        sqlx::query(
            "DELETE FROM entity_fields WHERE field_type='detail' AND entity_id=$1 AND key=$2",
        )
        .bind(song)
        .bind(REASON)
        .execute(pool)
        .await?;
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO entity_fields AS d(field_type,entity_id,key,ordinal,value) VALUES('detail',$1,$2,0,$3)
         ON CONFLICT(entity_id,key,ordinal) WHERE field_type='detail' DO UPDATE SET value=excluded.value
         WHERE d.value<>excluded.value",
    )
    .bind(song)
    .bind(REASON)
    .bind(reason)
    .execute(pool)
    .await?;
    Ok(())
}

/// Compare the songs of one album with its track lists.
async fn compare(
    pool: &PgPool,
    client: &Client,
    cache: &mut hierarchy::EditionCache,
    album: &[Waiting],
    claims: &HashMap<Uuid, Claims>,
) -> Result<Vec<Result<&'static str>>> {
    let first = &album[0];
    let editions = hierarchy::track_list(
        pool,
        client,
        first.album,
        &first.document,
        first.release.as_deref(),
    )
    .await?;
    let links: Vec<Link> = editions.concat();
    let mut outcomes = Vec::with_capacity(album.len());
    for song in album {
        let claimed = claims.get(&song.song).cloned().unwrap_or_default();
        outcomes.push(settle(pool, client, cache, song, &editions, &links, claimed).await);
    }
    Ok(outcomes)
}

/// False when some songs are left for the next run.
async fn pass(pool: &PgPool, client: &Client, state: &mut Pass) -> Result<bool> {
    // Only one server process does this at a time.
    let lock = PgAdvisoryLock::new("heya:metadata:listed");
    let Some(_guard) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok(true);
    };
    let repaired = tagged::repair(pool, client, state, Instant::now() + BUDGET).await?;
    let sql = format!(
        "SELECT t.id AS song,m.xmin::text AS version,m.match_state AS state,
                m.lookup_request_key AS receipt,t.parent_id AS album,
                am.provider_entity_key AS record,am.document_key AS document,
                (SELECT d.value FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=t.parent_id
                     AND d.key='musicbrainz_release' AND d.ordinal<$1
                     ORDER BY d.ordinal LIMIT 1) AS release
         FROM {ACTIVE_LIBRARIES}
         JOIN entities t ON t.library_id=l.id AND t.kind='track' AND t.available
         JOIN entity_metadata m ON m.entity_id=t.id
           AND m.match_state IN ('needs_review','no_match') AND m.provider_entity_key IS NULL
           AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
         JOIN entity_metadata am ON am.entity_id=t.parent_id AND am.match_state='ready'
           AND am.document_key IS NOT NULL
         WHERE l.kind='music'
         ORDER BY min((m.match_state<>'needs_review')::int) OVER (PARTITION BY t.parent_id),
                  t.parent_id,t.id"
    );
    let waiting: Vec<Waiting> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(PROVIDER_ORDINAL)
        .fetch_all(pool)
        .await?;
    let now = Instant::now();
    let new: Vec<Waiting> = waiting
        .into_iter()
        .filter(|w| state.seen.get(&w.song) != Some(&(w.version.clone(), w.record)))
        .filter(|w| !state.waits(w.song, now) && !state.waits(w.album, now))
        .collect();
    // The store IDs of the files, for all songs with one statement.
    let ids: Vec<Uuid> = new.iter().map(|waiting| waiting.song).collect();
    let claims = storefront::song_claims(pool, &ids).await?;
    let claims = &claims;
    let until = Instant::now() + BUDGET;
    let mut finished = true;
    let mut outcomes: BTreeMap<&str, usize> = BTreeMap::new();
    let albums: Vec<Vec<Waiting>> = {
        let mut albums: Vec<Vec<Waiting>> = Vec::new();
        for song in new {
            match albums.last_mut().filter(|a| a[0].album == song.album) {
                Some(album) => album.push(song),
                None => albums.push(vec![song]),
            }
        }
        albums
    };
    // Albums side by side share their requests. The songs of one album follow
    // each other, because two cannot take the same recording.
    let cache = &state.cache;
    let runs = albums.into_iter().map(|album| async move {
        if Instant::now() > until {
            return None;
        }
        let result = compare(pool, client, &mut cache.fork(), &album, claims).await;
        Some((album, result))
    });
    let compared: Vec<_> = futures_util::stream::iter(runs)
        .buffer_unordered(ALBUMS)
        .collect()
        .await;
    for run in compared {
        let Some((album, result)) = run else {
            finished = false;
            continue;
        };
        let songs = match result {
            Ok(songs) => songs,
            Err(error) if work::away(&error) => return Err(error),
            Err(error) => {
                tracing::debug!(target: "heya::metadata::listed", %error, album=%album[0].album, "could not read a track list");
                state.put_off(album[0].album);
                continue;
            }
        };
        state.later.remove(&album[0].album);
        for (song, outcome) in album.into_iter().zip(songs) {
            match outcome {
                Ok(UNREAD) => {
                    *outcomes.entry(UNREAD).or_default() += 1;
                    state.put_off(song.song);
                }
                Ok(outcome) => {
                    *outcomes.entry(outcome).or_default() += 1;
                    keep_reason(pool, song.song, outcome).await?;
                    state.later.remove(&song.song);
                    state.seen.insert(song.song, (song.version, song.record));
                }
                Err(error) if work::away(&error) => return Err(error),
                Err(error) => {
                    tracing::warn!(target: "heya::metadata::listed", %error, song=%song.song, "could not compare a song");
                    state.put_off(song.song);
                }
            }
        }
    }
    if !outcomes.is_empty() {
        tracing::info!(target: "heya::metadata::listed", ?outcomes, "compared songs with their albums' lists");
    }
    Ok(repaired && finished)
}

/// Run for as long as the metadata consumer runs.
pub(super) async fn run(pool: &PgPool, client: &Client) {
    let mut state = Pass::default();
    loop {
        let found: Result<bool> = async {
            let done = pass(pool, client, &mut state).await?;
            // Each has its own time, the short list first.
            let moved = super::song_version::crossed::pass(
                pool,
                client,
                &mut state.cache.fork(),
                &mut state.shared,
                Instant::now() + WHOLE_LIBRARY,
            )
            .await?;
            let titled = translated::pass(
                pool,
                client,
                &mut state.cache.fork(),
                &mut state.titles,
                Instant::now() + WHOLE_LIBRARY,
            )
            .await?;
            Ok(done && titled && moved)
        }
        .await;
        let pause = match found {
            Ok(true) => IDLE,
            Ok(false) => SOON,
            Err(error) => {
                tracing::warn!(target: "heya::metadata::listed", %error, "could not compare songs with their albums");
                PAUSE
            }
        };
        tokio::time::sleep(pause).await;
    }
}
