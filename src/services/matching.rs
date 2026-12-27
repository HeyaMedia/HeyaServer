//! Which title here an entry of another service stands for.
//!
//! 1. The path: the same ending, the same size and a title that the account may
//!    see. That is the same file.
//! 2. An outside ID.
//! 3. Title, artist or show, and length. One fit is found, several are unsure.
//!
//! Only titles that the account may see take part. A closed title counts as
//! missing.
use std::collections::{HashMap, HashSet};

use chrono::DateTime;
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use super::plex::Entry;
use crate::scrobble::history::{Catalog, Heard, plain};

const MAX_CANDIDATES: usize = 5;
/// The most folders of a path that are tried.
const MAX_ENDINGS: usize = 12;
/// How many values one statement takes.
const BATCH: usize = 2_000;

/// The account sees the title `e`. `$1` is the account.
macro_rules! visible {
    () => {
        " JOIN library_access g ON g.library_id=e.library_id AND g.account_id=$1
          JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
          WHERE e.available
            AND coalesce(e.min_age,(SELECT age_unrated($1)))<=(SELECT age_ceiling($1))"
    };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum Proof {
    Path,
    Id,
    Text,
    Hand,
}

impl Proof {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Id => "id",
            Self::Text => "text",
            Self::Hand => "hand",
        }
    }

    pub(crate) fn parse(name: &str) -> Option<Self> {
        [Self::Path, Self::Id, Self::Text, Self::Hand]
            .into_iter()
            .find(|proof| proof.name() == name)
    }
}

#[derive(Clone, Default, Debug)]
pub(crate) enum Match {
    Found(Uuid, Proof),
    Unsure(Vec<Uuid>),
    #[default]
    Missing,
}

/// A folder of a library that the other side knows under another name.
#[derive(Clone, Hash, PartialEq, Eq, Debug)]
pub(crate) struct Root {
    pub(crate) remote_root: String,
    pub(crate) library_path_id: Uuid,
}

/// A path match that shows how the other side names a folder.
pub(crate) struct Seen {
    pub(crate) root: Root,
    /// The path there and the path below the folder here.
    pub(crate) example: (String, String),
}

#[derive(Serialize, JsonSchema, Clone, sqlx::FromRow)]
#[schemars(rename = "ImportTitle")]
pub(crate) struct Title {
    pub(crate) id: Uuid,
    pub(crate) title: String,
    pub(crate) artist: String,
    pub(crate) album: String,
    pub(crate) year: Option<i32>,
    pub(crate) duration_ms: Option<i64>,
    #[serde(skip)]
    #[sqlx(default)]
    pub(crate) kind: String,
}

/// The titles among `ids` that the account may see.
pub(crate) async fn titles(
    pool: &PgPool,
    account: Uuid,
    ids: &[Uuid],
) -> sqlx::Result<HashMap<Uuid, Title>> {
    let rows: Vec<Title> = sqlx::query_as(concat!(
        "SELECT e.id,e.display_title AS title,
            coalesce(artist.display_title,show.display_title,'') AS artist,
            coalesce(parent.display_title,'') AS album,
            e.year,e.duration_ms,e.kind
         FROM entities e
         LEFT JOIN entities parent ON parent.id=e.parent_id
         LEFT JOIN entities artist ON artist.id=parent.parent_id AND e.kind='track'
         LEFT JOIN entities show ON show.id=parent.parent_id AND e.kind='episode'",
        visible!(),
        " AND e.id=ANY($2) AND e.kind IN ('track','movie','episode')"
    ))
    .bind(account)
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|title| (title.id, title)).collect())
}

/// The endings of a path, the longest first, and what stands before each.
fn endings(path: &str) -> Vec<(String, &str)> {
    let cuts: Vec<usize> = path
        .char_indices()
        .filter(|(_, c)| matches!(c, '/' | '\\'))
        .map(|(at, _)| at)
        .collect();
    let first = cuts.len().saturating_sub(MAX_ENDINGS);
    cuts[first..]
        .iter()
        .map(|&at| (path[at + 1..].replace('\\', "/"), &path[..at]))
        .filter(|(ending, _)| !ending.is_empty())
        .collect()
}

#[derive(sqlx::FromRow)]
struct FileRow {
    number: i32,
    library_path_id: Uuid,
    size_bytes: i64,
    entity: Uuid,
    kind: String,
    episode_number: Option<i32>,
}

struct Ending<'a> {
    entry: usize,
    text: String,
    root: &'a str,
    /// A folder that was entered by hand limits the library.
    library_path: Option<Uuid>,
}

/// The files of the library under the endings of the entries' paths.
async fn by_path(
    pool: &PgPool,
    account: Uuid,
    entries: &[Entry],
    roots: &[Root],
    matches: &mut [Match],
    seen: &mut Vec<Seen>,
) -> sqlx::Result<()> {
    let mut wanted = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let Some(path) = entry.path.as_deref() else {
            continue;
        };
        for root in roots {
            // The top of a disk is stored as `/`.
            let folder = root.remote_root.trim_end_matches(['/', '\\']);
            if let Some(rest) = path
                .strip_prefix(folder)
                .and_then(|rest| rest.strip_prefix(['/', '\\']))
            {
                wanted.push(Ending {
                    entry: index,
                    text: rest.replace('\\', "/"),
                    root: &path[..folder.len()],
                    library_path: Some(root.library_path_id),
                });
            }
        }
        for (text, root) in endings(path) {
            // A scan keeps the name as the disk gives it, composed or not.
            let composed: String = text.nfc().collect();
            let decomposed: String = text.nfd().collect();
            let mut forms = vec![text];
            for form in [composed, decomposed] {
                if !forms.contains(&form) {
                    forms.push(form);
                }
            }
            for text in forms {
                wanted.push(Ending {
                    entry: index,
                    text,
                    root,
                    library_path: None,
                });
            }
        }
    }
    // The best ending of each entry: of the same size, then entered by hand,
    // then the longest.
    type Rank = (bool, bool, usize);
    let mut best: HashMap<usize, (Rank, Vec<(FileRow, usize)>)> = HashMap::new();
    for (start, batch) in wanted.chunks(BATCH).enumerate() {
        let numbers: Vec<i32> = (0..batch.len() as i32).collect();
        let texts: Vec<&str> = batch.iter().map(|ending| ending.text.as_str()).collect();
        let paths: Vec<Option<Uuid>> = batch.iter().map(|ending| ending.library_path).collect();
        let rows: Vec<FileRow> = sqlx::query_as(concat!(
            "SELECT w.number,f.library_path_id,f.size_bytes,e.id AS entity,e.kind,
                t.episode_number
             FROM unnest($2::int[],$3::text[],$4::uuid[]) w(number,path,root)
             JOIN library_paths p ON w.root IS NULL OR p.id=w.root
             JOIN library_files f ON f.library_path_id=p.id AND f.path=w.path
                AND f.status<>'missing'
             JOIN entity_files m ON m.file_id=f.id
             JOIN entities e ON e.id=m.entity_id
             LEFT JOIN tv_episodes t ON t.id=e.id",
            visible!()
        ))
        .bind(account)
        .bind(&numbers)
        .bind(&texts)
        .bind(&paths)
        .fetch_all(pool)
        .await?;
        for row in rows {
            let at = start * BATCH + row.number as usize;
            let ending = &wanted[at];
            let entry = &entries[ending.entry];
            let same_kind = row.kind == entry.kind;
            if !same_kind {
                continue;
            }
            let rank = (
                entry.size_bytes == Some(row.size_bytes),
                ending.library_path.is_some(),
                ending.text.matches('/').count(),
            );
            let slot = best.entry(ending.entry).or_insert((rank, Vec::new()));
            if rank > slot.0 {
                *slot = (rank, Vec::new());
            }
            if rank == slot.0 {
                slot.1.push((row, at));
            }
        }
    }
    for (index, ((same_size, _, _), mut rows)) in best {
        let entry = &entries[index];
        // One file may hold two episodes.
        if rows
            .iter()
            .any(|(row, _)| row.episode_number == entry.episode_number)
        {
            rows.retain(|(row, _)| row.episode_number == entry.episode_number);
        }
        rows.sort_by_key(|(row, _)| row.entity);
        rows.dedup_by_key(|(row, _)| row.entity);
        // A playlist file tells no size. Its folder and file name are enough.
        let told_enough =
            entry.size_bytes.is_none() && rows.len() == 1 && wanted[rows[0].1].text.contains('/');
        if !same_size && !told_enough {
            matches[index] = Match::Unsure(
                rows.iter()
                    .take(MAX_CANDIDATES)
                    .map(|(row, _)| row.entity)
                    .collect(),
            );
            continue;
        }
        let (row, at) = &rows[0];
        matches[index] = Match::Found(row.entity, Proof::Path);
        let ending = &wanted[*at];
        if let Some(path) = entry.path.as_deref() {
            seen.push(Seen {
                root: Root {
                    remote_root: ending.root.to_owned(),
                    library_path_id: row.library_path_id,
                },
                example: (path.to_owned(), ending.text.clone()),
            });
        }
    }
    Ok(())
}

/// The titles that carry one of these values under `key`.
async fn by_detail(
    pool: &PgPool,
    account: Uuid,
    kind: &str,
    key: &str,
    values: &[String],
) -> sqlx::Result<HashMap<String, Vec<Uuid>>> {
    if values.is_empty() {
        return Ok(HashMap::new());
    }
    // Each key has its own partial index, so the key is part of the statement.
    let (column, filter) = match key {
        "musicbrainz" => ("lower(d.value)", "d.key='musicbrainz'"),
        "imdb" => ("d.value", "d.key='imdb' AND octet_length(d.value)<=2500"),
        "tmdb" => ("d.value", "d.key='tmdb' AND octet_length(d.value)<=2500"),
        _ => ("d.value", "d.key='tvdb' AND octet_length(d.value)<=2500"),
    };
    let rows: Vec<(String, Uuid)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {column},e.id FROM entities_details d JOIN entities e ON e.id=d.entity_id{}
           AND {filter} AND {column}=ANY($2) AND e.kind=$3 ORDER BY e.id",
        visible!()
    )))
    .bind(account)
    .bind(values)
    .bind(kind)
    .fetch_all(pool)
    .await?;
    let mut found: HashMap<String, Vec<Uuid>> = HashMap::new();
    for (value, id) in rows {
        found.entry(value).or_default().push(id);
    }
    Ok(found)
}

async fn by_id(
    pool: &PgPool,
    account: Uuid,
    entries: &[Entry],
    matches: &mut [Match],
) -> sqlx::Result<()> {
    for (kind, key) in [
        ("track", "musicbrainz"),
        ("movie", "imdb"),
        ("movie", "tmdb"),
        ("movie", "tvdb"),
        ("episode", "imdb"),
        ("episode", "tvdb"),
    ] {
        let value = |entry: &Entry| match key {
            "musicbrainz" => entry.mbid.map(|id| id.to_string()),
            "imdb" => entry.imdb.clone(),
            "tmdb" => entry.tmdb.clone(),
            _ => entry.tvdb.clone(),
        };
        let open: Vec<usize> = (0..entries.len())
            .filter(|&at| entries[at].kind == kind && matches!(matches[at], Match::Missing))
            .collect();
        let values: Vec<String> = open.iter().filter_map(|&at| value(&entries[at])).collect();
        let found = by_detail(pool, account, kind, key, &values).await?;
        if found.is_empty() {
            continue;
        }
        let ids: Vec<Uuid> = found.values().flatten().copied().collect();
        let known = titles(pool, account, &ids).await?;
        for at in open {
            let entry = &entries[at];
            let Some(ids) = value(entry).and_then(|value| found.get(&value)) else {
                continue;
            };
            // One recording on several albums is one song: the album named
            // there goes first.
            let album = plain(&entry.album);
            let pick = ids.iter().min_by_key(|id| {
                let title = known.get(id);
                (
                    title.is_none_or(|title| plain(&title.album) != album),
                    apart(entry.duration_ms, title.and_then(|title| title.duration_ms)),
                    **id,
                )
            });
            if let Some(&id) = pick {
                matches[at] = Match::Found(id, Proof::Id);
            }
        }
    }
    Ok(())
}

fn apart(first: Option<i64>, second: Option<i64>) -> i64 {
    match (first, second) {
        (Some(first), Some(second)) => (first - second).abs(),
        _ => i64::MAX,
    }
}

/// One fit is found. Several are unsure, unless one alone has the album.
fn judge(entry: &Entry, mut ids: Vec<Uuid>, known: &HashMap<Uuid, Title>) -> Match {
    let mut held = HashSet::new();
    ids.retain(|id| known.contains_key(id) && held.insert(*id));
    let album = plain(&entry.album);
    let same: Vec<Uuid> = ids
        .iter()
        .filter(|id| !album.is_empty() && plain(&known[id].album) == album)
        .copied()
        .collect();
    match (ids.as_slice(), same.as_slice()) {
        ([], _) => Match::Missing,
        ([one], _) | (_, [one]) => Match::Found(*one, Proof::Text),
        _ => {
            ids.truncate(MAX_CANDIDATES);
            Match::Unsure(ids)
        }
    }
}

/// What a shop or a video adds to the title of the same recording.
const SAME_RECORDING: &[&str] = &[
    "remaster",
    "album version",
    "original mix",
    "official",
    "lyric",
    "visuali",
];
/// Another recording, whatever else is said of it.
const OTHER_RECORDING: &[&str] = &[
    "live",
    "remix",
    "acoustic",
    "demo",
    "karaoke",
    "cover",
    "instrumental",
];

/// The title without its last addition, if that names the same recording.
fn without_addition(title: &str) -> Option<&str> {
    let title = title.trim_end();
    let at = match title.chars().last()? {
        ')' => title.rfind('('),
        ']' => title.rfind('['),
        _ => title.rfind(" - "),
    }
    .filter(|&at| at > 0)?;
    let added = title[at..].to_lowercase();
    let says = |words: &[&str]| words.iter().any(|word| added.contains(word));
    (says(SAME_RECORDING) && !says(OTHER_RECORDING)).then(|| title[..at].trim_end())
}

/// The other ways to name a song: without additions to its title, and by the
/// first of its artists.
fn other_names<'a>(artist: &'a str, title: &'a str) -> Vec<(&'a str, &'a str)> {
    let mut titles = vec![title];
    while let Some(shorter) = titles.last().and_then(|title| without_addition(title)) {
        titles.push(shorter);
    }
    let first = [", ", ";", " & ", " x "]
        .iter()
        .filter_map(|mark| artist.find(mark))
        .min()
        .map(|at| artist[..at].trim());
    [Some(artist), first]
        .into_iter()
        .flatten()
        .filter(|artist| !artist.is_empty())
        .flat_map(|artist| titles.iter().map(move |title| (artist, *title)))
        .skip(1)
        .collect()
}

async fn by_text(
    pool: &PgPool,
    account: Uuid,
    entries: &[Entry],
    matches: &mut [Match],
    catalog: &mut Option<Catalog>,
) -> sqlx::Result<()> {
    let open = |matches: &[Match], kind: &str| -> Vec<usize> {
        (0..entries.len())
            .filter(|&at| entries[at].kind == kind && matches!(matches[at], Match::Missing))
            .collect()
    };
    let songs = open(matches, "track");
    if !songs.is_empty() {
        if catalog.is_none() {
            tracing::info!("reading the songs to match by name");
            *catalog = Some(Catalog::read(pool, account).await?);
        }
        let Some(catalog) = catalog.as_ref() else {
            return Ok(());
        };
        let fits: Vec<(usize, Vec<Uuid>)> = songs
            .into_iter()
            .map(|at| {
                let entry = &entries[at];
                let find = |artist: &str, title: &str| {
                    catalog.find(&Heard {
                        at: DateTime::default(),
                        artist: artist.to_owned(),
                        title: title.to_owned(),
                        album: None,
                        recording: None,
                        duration_ms: entry.duration_ms,
                    })
                };
                let mut found = find(&entry.artist, &entry.title);
                // A shop names a song in its own way. A file has the names of
                // its tags.
                if found.is_empty() && entry.path.is_none() {
                    found = other_names(&entry.artist, &entry.title)
                        .iter()
                        .map(|(artist, title)| find(artist, title))
                        .find(|found| !found.is_empty())
                        .unwrap_or_default();
                }
                (at, found.into_iter().map(|(id, _)| id).take(50).collect())
            })
            .collect();
        let ids: Vec<Uuid> = fits.iter().flat_map(|(_, ids)| ids).copied().collect();
        let known = titles(pool, account, &ids).await?;
        for (at, ids) in fits {
            matches[at] = judge(&entries[at], ids, &known);
        }
    }
    let films = open(matches, "movie");
    if !films.is_empty() {
        let names: Vec<String> = films
            .iter()
            .map(|&at| entries[at].title.to_lowercase())
            .collect();
        let rows: Vec<(String, Uuid)> = sqlx::query_as(concat!(
            "SELECT lower(e.display_title),e.id FROM entities e",
            visible!(),
            " AND e.kind='movie' AND lower(e.display_title)=ANY($2) ORDER BY e.id"
        ))
        .bind(account)
        .bind(&names)
        .fetch_all(pool)
        .await?;
        let ids: Vec<Uuid> = rows.iter().map(|row| row.1).collect();
        let known = titles(pool, account, &ids).await?;
        for (at, name) in films.into_iter().zip(names) {
            let entry = &entries[at];
            let ids = rows
                .iter()
                .filter(|row| row.0 == name)
                .map(|row| row.1)
                // Films of one name differ in length far more than cuts do.
                .filter(|id| {
                    let length = known.get(id).and_then(|title| title.duration_ms);
                    entry.duration_ms.zip(length).is_none_or(|(there, here)| {
                        (there - here).abs() <= (there / 20).max(60_000)
                    })
                })
                .collect();
            matches[at] = judge(entry, ids, &known);
        }
    }
    let episodes = open(matches, "episode");
    if !episodes.is_empty() {
        let shows: Vec<String> = episodes
            .iter()
            .map(|&at| entries[at].artist.to_lowercase())
            .collect();
        let rows: Vec<(String, i32, i32, Uuid)> = sqlx::query_as(concat!(
            "SELECT lower(show.display_title),s.season_number,t.episode_number,e.id
             FROM entities e JOIN tv_episodes t ON t.id=e.id
             JOIN tv_seasons s ON s.id=e.parent_id
             JOIN entities season ON season.id=e.parent_id
             JOIN entities show ON show.id=season.parent_id",
            visible!(),
            " AND lower(show.display_title)=ANY($2) ORDER BY e.id"
        ))
        .bind(account)
        .bind(&shows)
        .fetch_all(pool)
        .await?;
        let ids: Vec<Uuid> = rows.iter().map(|row| row.3).collect();
        let known = titles(pool, account, &ids).await?;
        for (at, show) in episodes.into_iter().zip(shows) {
            let entry = &entries[at];
            let ids = rows
                .iter()
                .filter(|row| {
                    row.0 == show
                        && Some(row.1) == entry.season_number
                        && Some(row.2) == entry.episode_number
                })
                .map(|row| row.3)
                .collect();
            matches[at] = judge(entry, ids, &known);
        }
    }
    Ok(())
}

/// The title here for every entry, and the folders that the paths showed.
pub(crate) async fn find(
    pool: &PgPool,
    account: Uuid,
    entries: &[Entry],
    roots: &[Root],
) -> sqlx::Result<(Vec<Match>, Vec<Seen>)> {
    find_with(pool, account, entries, roots, &mut None).await
}

/// As `find`, with the songs of the account read once for several calls. They
/// are read at the first entry that only its names can place.
pub(crate) async fn find_with(
    pool: &PgPool,
    account: Uuid,
    entries: &[Entry],
    roots: &[Root],
    catalog: &mut Option<Catalog>,
) -> sqlx::Result<(Vec<Match>, Vec<Seen>)> {
    let mut matches = vec![Match::Missing; entries.len()];
    let mut seen = Vec::new();
    by_path(pool, account, entries, roots, &mut matches, &mut seen).await?;
    by_id(pool, account, entries, &mut matches).await?;
    by_text(pool, account, entries, &mut matches, catalog).await?;
    Ok((matches, seen))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tries_the_longest_ending_first() {
        assert_eq!(
            endings("/data/music/Artist/01.flac"),
            [
                ("data/music/Artist/01.flac".to_owned(), ""),
                ("music/Artist/01.flac".to_owned(), "/data"),
                ("Artist/01.flac".to_owned(), "/data/music"),
                ("01.flac".to_owned(), "/data/music/Artist"),
            ]
        );
        assert_eq!(
            endings(r"D:\Films\One.mkv")[0],
            ("Films/One.mkv".to_owned(), "D:")
        );
    }

    #[test]
    fn looks_for_the_other_names_of_a_recording() {
        assert_eq!(
            other_names("First, Second", "Song (Official Video) - 2011 Remaster"),
            [
                ("First, Second", "Song (Official Video)"),
                ("First, Second", "Song"),
                ("First", "Song (Official Video) - 2011 Remaster"),
                ("First", "Song (Official Video)"),
                ("First", "Song"),
            ]
        );
        for other in [
            "Song - Live",
            "Song (Live) [Official Live Video]",
            "Song (Remix)",
        ] {
            assert!(other_names("First", other).is_empty(), "{other}");
        }
    }

    #[test]
    fn one_fit_is_found_and_several_are_unsure() {
        let title = |number: u128, album: &str| {
            let id = Uuid::from_u128(number);
            let title = Title {
                id,
                title: "Song".into(),
                artist: "Artist".into(),
                album: album.into(),
                year: None,
                duration_ms: None,
                kind: "track".into(),
            };
            (id, title)
        };
        let known = HashMap::from([title(1, "First"), title(2, "Second")]);
        let [one, two] = [Uuid::from_u128(1), Uuid::from_u128(2)];
        let entry = |album: &str| Entry {
            album: album.into(),
            ..Entry::default()
        };
        assert!(matches!(
            judge(&entry("Second"), vec![one, two], &known),
            Match::Found(id, Proof::Text) if id == two
        ));
        assert!(matches!(
            judge(&entry("Third"), vec![one, two], &known),
            Match::Unsure(ids) if ids == [one, two]
        ));
        // A title that the account may not see is not known here.
        assert!(matches!(
            judge(&entry(""), vec![Uuid::from_u128(3)], &known),
            Match::Missing
        ));
    }
}
