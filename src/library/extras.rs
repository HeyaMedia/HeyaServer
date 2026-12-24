//! Trailers and other extra videos of a movie or series.
//!
//! The server stores no link between an extra and its item. It reads the link from the
//! paths of the current files, so it cannot outlive a move or a removal. An extra never
//! has an `entity_files` row, so it is never a version, a part or a watched file.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use super::inventory;

/// The variant order is the list order.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExtraType {
    Trailer,
    Featurette,
    BehindTheScenes,
    DeletedScene,
    Interview,
    Scene,
    Short,
    Opening,
    Ending,
    Other,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Extra {
    /// The file to request a playback ticket for.
    pub(crate) id: Uuid,
    #[serde(rename = "type")]
    kind: ExtraType,
    /// Read from the filename.
    title: String,
    /// Set when the file is in a season folder of a series.
    #[serde(skip_serializing_if = "Option::is_none")]
    season: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<i64>,
    size_bytes: i64,
    extension: String,
    /// A frame of the video, as an artwork path. Null until the server has
    /// made it: reading the item asks for it, so read the item again.
    pub(crate) picture: Option<String>,
}

impl Extra {
    /// The file and length of a trailer.
    pub(crate) fn trailer(&self) -> Option<(Uuid, Option<i64>)> {
        matches!(self.kind, ExtraType::Trailer).then_some((self.id, self.duration_ms))
    }
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    path: String,
    extra: bool,
    playable: bool,
    size_bytes: i64,
    duration_ms: Option<i64>,
    /// The movie or series that a primary file plays.
    owner: Option<Uuid>,
}

/// List the extras of one movie or series. `season` limits a series to one season folder.
/// The caller must first check that the account can read `item` in `library`.
pub(crate) async fn list(
    pool: &PgPool,
    library: Uuid,
    item: Uuid,
    series: bool,
    season: Option<i32>,
) -> sqlx::Result<Vec<Extra>> {
    let sources: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT f.library_path_id,f.path FROM entity_files ef
         JOIN library_files f ON f.id=ef.file_id AND f.class='primary' AND f.status<>'missing'
         WHERE ef.library_id=$2 AND ef.entity_id IN (
             SELECT $1::uuid
             UNION ALL
             SELECT e.id FROM entities s JOIN entities e ON e.parent_id=s.id WHERE s.parent_id=$1)",
    )
    .bind(item)
    .bind(library)
    .fetch_all(pool)
    .await?;
    let folders: BTreeSet<(Uuid, &str)> = sources
        .iter()
        .map(|(root, path)| (*root, item_folder(path, series)))
        .collect();
    let mut found = Vec::new();
    for (root, folder) in folders {
        // A library root can hold the whole library. Read only its extras and the
        // videos that can sit beside them.
        let prefix = if folder.is_empty() {
            "%".to_owned()
        } else {
            format!(
                "{}/%",
                folder
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            )
        };
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT f.id,f.path,f.class='extra' AS extra,
                    f.status='ok' AND NOT f.rescan_needed AS playable,f.size_bytes,f.duration_ms,
                    coalesce(parent.parent_id,e.id) AS owner
             FROM library_files f
             LEFT JOIN entity_files ef ON ef.file_id=f.id AND f.class='primary'
             LEFT JOIN entities e ON e.id=ef.entity_id
             LEFT JOIN entities parent ON parent.id=e.parent_id
             WHERE f.library_path_id=$1 AND f.status<>'missing' AND f.class IN ('primary','extra')
               AND f.path LIKE $2
               AND ($3 OR f.class='extra'
                    OR f.path ~* '^((season|series|specials|s)[^/]*/)?[^/]+$')",
        )
        .bind(root)
        .bind(prefix)
        .bind(!folder.is_empty())
        .fetch_all(pool)
        .await?;
        found.extend(belonging(&rows, folder, item, series, season));
    }
    found.sort_by(|a: &Extra, b| {
        (a.kind, a.season, &a.title, a.id).cmp(&(b.kind, b.season, &b.title, b.id))
    });
    Ok(found)
}

// An extra belongs to the nearest folder above it that holds videos. In a folder
// that several items share, only a matching filename assigns it.
fn belonging(
    rows: &[Row],
    folder: &str,
    item: Uuid,
    series: bool,
    season: Option<i32>,
) -> Vec<Extra> {
    let mut holders: BTreeMap<&str, Vec<(&str, Uuid)>> = BTreeMap::new();
    for row in rows.iter().filter(|row| !row.extra) {
        if let Some(owner) = row.owner {
            holders
                .entry(item_folder(&row.path, series))
                .or_default()
                .push((stem(&row.path), owner));
        }
    }
    let Some(videos) = holders.get(folder) else {
        return Vec::new();
    };
    let shared = videos.iter().any(|(_, owner)| *owner != item);
    let names: Vec<(String, Uuid)> = videos
        .iter()
        .flat_map(|&(stem, owner)| {
            let full = stem.to_lowercase();
            let titled = through_year(&full).map(str::to_owned);
            [Some(full), titled]
                .into_iter()
                .flatten()
                .map(move |name| (name, owner))
        })
        .collect();
    rows.iter()
        .filter(|row| row.extra && row.playable)
        .filter_map(|row| {
            let (mut dir, number) = extra_folder(&row.path, series);
            // Only extras placed at the library root belong to videos at the root.
            if folder.is_empty() && !dir.is_empty() {
                return None;
            }
            while !holders.contains_key(dir) && !dir.is_empty() {
                dir = parent(dir);
            }
            if dir != folder || (season.is_some() && number != season) {
                return None;
            }
            let asset = inventory::extra(Path::new(&row.path))?;
            let stem = stem(&row.path);
            // A generic folder such as `Extras` leaves the type to the filename.
            let (name, suffix) = match type_suffix(stem) {
                Some((name, suffix)) => (name, Some(suffix)),
                None => (stem, None),
            };
            let kind = match (extra_type(asset)?, suffix.and_then(extra_type)) {
                (ExtraType::Other, Some(kind)) => kind,
                (kind, _) => kind,
            };
            let lower = name.to_lowercase();
            // At the root of a movie library, unrelated movies can sit elsewhere.
            let named = shared || (folder.is_empty() && !series);
            if named && matched(&names, &lower) != Some(item) {
                return None;
            }
            Some(Extra {
                id: row.id,
                kind,
                title: title(name),
                season: number,
                duration_ms: row.duration_ms,
                size_bytes: row.size_bytes,
                picture: None,
                extension: row
                    .path
                    .rsplit_once('.')
                    .map(|(_, ext)| ext.to_lowercase())
                    .unwrap_or_default(),
            })
        })
        .collect()
}

// The longest video name that starts the extra's name. A tie between items matches none.
fn matched(names: &[(String, Uuid)], extra: &str) -> Option<Uuid> {
    let starts = |name: &str| {
        extra.strip_prefix(name).is_some_and(|rest| {
            rest.chars()
                .next()
                .is_none_or(|next| !next.is_alphanumeric())
        })
    };
    let longest = names
        .iter()
        .filter(|(name, _)| starts(name))
        .map(|(name, _)| name.len())
        .max()?;
    let mut owners = names
        .iter()
        .filter(|(name, _)| name.len() == longest && starts(name))
        .map(|(_, owner)| *owner);
    let first = owners.next()?;
    owners.all(|owner| owner == first).then_some(first)
}

// `movie (1999) - 1080p` also answers to `movie (1999)`.
fn through_year(name: &str) -> Option<&str> {
    name.match_indices('(').rev().find_map(|(at, _)| {
        let year = name.get(at + 1..at + 5)?;
        (year.bytes().all(|b| b.is_ascii_digit()) && name.get(at + 5..at + 6) == Some(")"))
            .then(|| &name[..at + 6])
    })
}

fn extra_type(asset: &str) -> Option<ExtraType> {
    Some(match asset {
        "trailer" => ExtraType::Trailer,
        "featurette" => ExtraType::Featurette,
        "behindthescenes" => ExtraType::BehindTheScenes,
        "deleted" => ExtraType::DeletedScene,
        "interview" => ExtraType::Interview,
        "scene" => ExtraType::Scene,
        "short" => ExtraType::Short,
        "opening" => ExtraType::Opening,
        "ending" => ExtraType::Ending,
        "other" => ExtraType::Other,
        // A sample is a cut of the video itself, not an extra to watch.
        _ => return None,
    })
}

fn type_suffix(stem: &str) -> Option<(&str, &'static str)> {
    let (name, suffix) = stem.rsplit_once('-')?;
    [
        "trailer",
        "deleted",
        "featurette",
        "behindthescenes",
        "interview",
        "other",
        "short",
        "scene",
    ]
    .into_iter()
    .find(|known| suffix.eq_ignore_ascii_case(known))
    .map(|known| (name, known))
}

fn title(name: &str) -> String {
    // Dots separate words only in names that have no spaces.
    let dotted = !name.contains(' ');
    let spaced = name.replace(|c| c == '_' || (dotted && c == '.'), " ");
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn stem(path: &str) -> &str {
    let name = path.rsplit_once('/').map_or(path, |(_, name)| name);
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

fn season_folder(name: &str) -> Option<i32> {
    let name = name.to_ascii_lowercase();
    if name == "specials" {
        return Some(0);
    }
    let number = ["season", "series", "s"]
        .into_iter()
        .find_map(|prefix| name.strip_prefix(prefix))?
        .trim_start_matches([' ', '.', '_', '-']);
    ((1..=4).contains(&number.len()) && number.bytes().all(|b| b.is_ascii_digit()))
        .then(|| number.parse().ok())
        .flatten()
}

// The part of a directory above the first component that `stops` accepts.
fn above(dir: &str, stops: impl Fn(&str) -> bool) -> &str {
    let mut start = 0_usize;
    for part in dir.split('/') {
        if stops(part) {
            return &dir[..start.saturating_sub(1)];
        }
        start += part.len() + 1;
    }
    dir
}

// The folder of the movie or series that a primary file is in.
fn item_folder(path: &str, series: bool) -> &str {
    above(parent(path), |part| series && season_folder(part).is_some())
}

// The folder that an extra was put in for, and its season folder.
fn extra_folder(path: &str, series: bool) -> (&str, Option<i32>) {
    let dir = parent(path);
    let season = series
        .then(|| dir.split('/').find_map(season_folder))
        .flatten();
    let folder = above(dir, |part| {
        inventory::extras_folder(part).is_some() || (series && season_folder(part).is_some())
    });
    (folder, season)
}
