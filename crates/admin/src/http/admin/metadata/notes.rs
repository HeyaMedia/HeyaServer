//! The note that the scanner leaves on a file whose NFO says something else
//! than its name. An ID that agrees with the record answers it.

use std::collections::BTreeMap;

use sqlx::types::Json as Facts;

use super::*;
use crate::library::{Kind, assigned::parsed};

/// The noted files of `$files`, what their NFOs name, and whether each of them
/// agrees with the item. `$items` limits the items as `link.entity_id`.
macro_rules! judged {
    ($files:literal, $items:literal) => {
        concat!(
            "noted AS MATERIALIZED (
                SELECT link.entity_id, f.id AS file_id, f.library_path_id, f.last_error AS issue, f.content_stamp
                FROM (", $files, " OFFSET 0) f
                JOIN entity_files link ON link.file_id = f.id
                WHERE ", $items, "
            ), told AS MATERIALIZED (
                SELECT n.entity_id, n.file_id, s.id AS nfo, s.kind,
                       CASE WHEN s.kind IN ('movie', 'episodedetails') THEN e.id
                            WHEN s.kind IN ('season', 'album') THEN p.id ELSE p.parent_id END AS target,
                       CASE WHEN s.kind = 'episodedetails' THEN n.file_id END AS shared
                FROM noted n JOIN entities e ON e.id = n.entity_id
                LEFT JOIN entities p ON p.id = e.parent_id
                JOIN file_companions c ON c.file_id = n.file_id
                    AND (c.path ILIKE '%.nfo' OR c.path ILIKE '%.plexmatch')
                CROSS JOIN LATERAL (
                    SELECT s.id, k.value AS kind FROM library_files s
                    JOIN file_details k ON k.file_id = s.id AND k.key = 'nfo_kind' AND k.ordinal = 0
                    WHERE s.library_path_id = n.library_path_id AND s.path = c.path AND s.status <> 'missing'
                    OFFSET 0) s
                WHERE s.kind IN ('movie', 'tvshow', 'season', 'episodedetails', 'album', 'artist')
            ), judged AS MATERIALIZED (
                -- A series or an album is judged once, not for each of its files.
                SELECT t.*, coalesce((
                    -- One provider that names the same title is enough. Others
                    -- have doubles and renumbered episodes. The NFO of a file
                    -- with several episodes names the first.
                    SELECT bool_or(r.value = d.value) FROM file_details d
                    JOIN entity_fields r ON r.field_type='detail' AND r.ordinal >= 10000
                        AND r.entity_id IN (SELECT t.target UNION ALL
                            SELECT o.entity_id FROM entity_files o WHERE o.file_id = t.shared)
                        AND r.key = CASE WHEN d.key LIKE 'nfo_musicbrainz%' THEN 'musicbrainz'
                                         ELSE substr(d.key, 5) END
                    WHERE d.file_id = t.nfo AND d.key IN ('nfo_imdb', 'nfo_tmdb', 'nfo_tvdb', 'nfo_tvmaze',
                        'nfo_anidb', 'nfo_musicbrainz_release_group', 'nfo_musicbrainz_artist')
                ), CASE
                    -- Without an ID to compare, the numbers or the ID in the
                    -- path must be the same.
                    WHEN t.kind = 'episodedetails' THEN EXISTS (
                        SELECT FROM entity_files o JOIN entity_specs ep ON ep.kind='episode' AND ep.id = o.entity_id
                        JOIN entities e ON e.id = ep.id JOIN entity_specs s ON s.kind='season' AND s.id = e.parent_id
                        JOIN file_details en ON en.file_id = t.nfo AND en.key = 'nfo_episode'
                            AND en.ordinal = 0 AND en.value = ep.episode_number::text
                        JOIN file_details sn ON sn.file_id = t.nfo AND sn.key = 'nfo_season'
                            AND sn.ordinal = 0 AND sn.value = s.season_number::text
                        WHERE o.file_id = t.shared)
                    WHEN t.kind = 'season' THEN NOT EXISTS (
                        SELECT FROM file_details sn JOIN entity_specs s ON s.kind='season' AND s.id = t.target
                        WHERE sn.file_id = t.nfo AND sn.key = 'nfo_season' AND sn.ordinal = 0
                          AND sn.value <> s.season_number::text)
                    WHEN t.kind IN ('movie', 'tvshow') THEN EXISTS (
                        SELECT FROM entity_fields o JOIN entity_fields r
                            ON r.field_type='detail' AND r.entity_id = o.entity_id AND r.key = o.key AND r.ordinal >= 10000 AND r.value = o.value
                        WHERE o.field_type='detail' AND o.entity_id = t.target AND o.ordinal < 10000
                          AND o.key IN ('imdb', 'tmdb', 'tvdb', 'tvmaze', 'anidb'))
                END, false) AS agrees
                FROM (SELECT DISTINCT nfo, kind, target, shared FROM told) t
            )"
        )
    };
}

macro_rules! issues {
    ($items:literal) => {
        concat!(
            ", ",
            judged!(
                "SELECT id, library_path_id, last_error, content_stamp FROM library_files
                 WHERE library_id=coalesce($1,(SELECT library_id FROM entities WHERE id=$2))
                   AND status <> 'missing'
                   AND last_error IN ('sidecar_conflict', 'sidecar_unverified', 'invalid_sidecar')",
                $items
            ),
            ", settled AS (
                SELECT t.entity_id, t.file_id FROM told t
                JOIN judged j ON j.nfo = t.nfo AND j.target IS NOT DISTINCT FROM t.target
                    AND j.shared IS NOT DISTINCT FROM t.shared
                GROUP BY 1, 2
                -- An episode that is identified answers a season that another
                -- list counts on from the series before.
                HAVING coalesce(bool_and(j.agrees) FILTER (WHERE t.kind <> 'season'), true)
                   AND (coalesce(bool_and(j.agrees) FILTER (WHERE t.kind = 'season'), true)
                        OR coalesce(bool_or(j.agrees) FILTER (WHERE t.kind = 'episodedetails'), false))
            ), review_issues AS MATERIALIZED (
                SELECT DISTINCT ON (n.entity_id) n.entity_id, n.issue, n.content_stamp FROM noted n
                WHERE (n.entity_id, n.file_id) NOT IN (SELECT entity_id, file_id FROM settled)
                ORDER BY n.entity_id, n.issue, n.file_id
            )"
        )
    };
}

/// `review_issues` for a library, or for the item `$2`: the notes that no ID
/// answers.
pub(super) const ISSUES: &str = issues!("($2::uuid IS NULL OR link.entity_id = $2)");
/// The same for the items of `front`.
pub(super) const FRONT_ISSUES: &str = issues!("link.entity_id = ANY(ARRAY(SELECT id FROM front))");
/// The same for the items `$3` of a page.
pub(super) const PAGE_ISSUES: &str = issues!("link.entity_id = ANY($3::uuid[])");

const AGAINST: &str = concat!(
    "WITH ",
    judged!(
        "SELECT f.id, f.library_path_id, f.last_error, f.content_stamp FROM library_files f
         WHERE f.id IN (SELECT file_id FROM entity_files WHERE entity_id = ANY($1))
           AND f.status <> 'missing' AND f.last_error IN ('sidecar_conflict', 'sidecar_unverified')",
        "link.entity_id = ANY($1)"
    ),
    ", against AS (
        SELECT DISTINCT ON (t.entity_id) t.* FROM told t
        JOIN judged j ON j.nfo = t.nfo AND j.target IS NOT DISTINCT FROM t.target
            AND j.shared IS NOT DISTINCT FROM t.shared
        WHERE NOT j.agrees AND t.target IS NOT NULL
        ORDER BY t.entity_id, array_position(
            ARRAY['movie', 'album', 'artist', 'tvshow', 'episodedetails', 'season'], t.kind), t.nfo
    )
    SELECT a.entity_id AS id, a.kind AS about, l.kind AS library_kind, f.path, e.title,
           coalesce(e.display_title, e.title) AS shown, e.year,
           coalesce(s.season_number, ps.season_number) AS season, ep.episode_number AS episode,
           (SELECT coalesce(jsonb_object_agg(substr(d.key, 5), d.value), '{}') FROM file_details d
            WHERE d.file_id = a.nfo AND d.ordinal = 0 AND d.key IN ('nfo_title', 'nfo_year', 'nfo_season',
                'nfo_episode', 'nfo_imdb', 'nfo_tmdb', 'nfo_tvdb', 'nfo_tvmaze', 'nfo_anidb',
                'nfo_musicbrainz_release_group', 'nfo_musicbrainz_artist')) AS nfo,
           (SELECT coalesce(jsonb_object_agg(d.key, d.value), '{}') FROM entity_fields d
            WHERE d.field_type='detail' AND d.entity_id = e.id AND d.ordinal < 10000 AND d.key IN
                ('imdb', 'tmdb', 'tvdb', 'tvmaze', 'anidb', 'musicbrainz')) AS local,
           (SELECT coalesce(jsonb_object_agg(d.key, d.value), '{}') FROM entity_fields d
            WHERE d.field_type='detail' AND d.entity_id = e.id AND d.ordinal >= 10000 AND d.key IN
                ('imdb', 'tmdb', 'tvdb', 'tvmaze', 'anidb', 'musicbrainz')) AS record
    FROM against a JOIN library_files f ON f.id = a.file_id JOIN libraries l ON l.id = f.library_id
    JOIN entities e ON e.id = a.target
    LEFT JOIN entity_specs s ON s.kind='season' AND s.id = e.id LEFT JOIN entity_specs ps ON ps.kind='season' AND ps.id = e.parent_id
    LEFT JOIN entity_specs ep ON ep.kind='episode' AND ep.id = e.id"
);

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum NoteSource {
    File,
    Folder,
    Nfo,
    Tags,
    Heya,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
struct StatedId {
    /// imdb, tmdb, tvdb, tvmaze, anidb or musicbrainz.
    scheme: String,
    value: String,
}

#[derive(Serialize, JsonSchema)]
struct NoteSide {
    from: NoteSource,
    title: Option<String>,
    year: Option<i32>,
    season: Option<i32>,
    episode: Option<i32>,
    ids: Vec<StatedId>,
}

/// What the places that disagree say. Heya's own side comes last.
#[derive(Serialize, JsonSchema)]
pub(super) struct NoteConflict {
    /// What the sides name: movie, series, season, episode, album or artist.
    /// A song waits for its album or artist.
    about: String,
    sides: Vec<NoteSide>,
}

type Values = BTreeMap<String, String>;

#[derive(sqlx::FromRow)]
struct Against {
    id: Uuid,
    about: String,
    library_kind: Kind,
    path: String,
    title: String,
    shown: String,
    year: Option<i32>,
    season: Option<i32>,
    episode: Option<i32>,
    nfo: Facts<Values>,
    local: Facts<Values>,
    record: Facts<Values>,
}

fn ids(values: &Values) -> Vec<StatedId> {
    values
        .iter()
        .filter_map(|(key, value)| {
            let scheme = match key.as_str() {
                "musicbrainz_release_group" | "musicbrainz_artist" => "musicbrainz",
                key @ ("imdb" | "tmdb" | "tvdb" | "tvmaze" | "anidb" | "musicbrainz") => key,
                _ => return None,
            };
            Some(StatedId {
                scheme: scheme.to_owned(),
                value: value.clone(),
            })
        })
        .collect()
}

/// The IDs that a file or folder name holds, as in `{imdb-tt0133093}`.
fn written(name: &str, local: &Values) -> Vec<StatedId> {
    let name = name.to_ascii_lowercase();
    let mut found = ids(local);
    found.retain(|id| {
        name.match_indices(&id.scheme).any(|(at, _)| {
            let rest = &name[at + id.scheme.len()..];
            let rest = rest.strip_prefix("id").unwrap_or(rest);
            rest.strip_prefix(['-', '=', ':', ' '])
                .and_then(|rest| rest.strip_prefix(&id.value.to_ascii_lowercase()))
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric()))
        })
    });
    found
}

/// `Title (2001) {imdb-tt1}` is a title and a year.
fn dated(folder: &str) -> (String, Option<i32>) {
    let name = folder.split(['{', '[']).next().unwrap_or(folder).trim();
    let year = name
        .strip_suffix(')')
        .and_then(|name| name.rsplit_once(" ("))
        .and_then(|(title, year)| {
            let year = year.parse().ok().filter(|_| year.len() == 4)?;
            Some((title.trim().to_owned(), Some(year)))
        });
    year.unwrap_or_else(|| (name.to_owned(), None))
}

impl Against {
    fn conflict(self) -> NoteConflict {
        let numbered = matches!(self.about.as_str(), "season" | "episodedetails");
        let single = self.about == "episodedetails";
        let mut sides = Vec::new();
        let (folders, file) = self.path.rsplit_once('/').unwrap_or(("", &self.path));
        if self.library_kind == Kind::Music {
            sides.push(NoteSide {
                from: NoteSource::Tags,
                title: Some(self.title.clone()),
                year: self.year,
                season: None,
                episode: None,
                ids: ids(&self.local),
            });
        } else {
            let name = parsed(self.library_kind, &self.path);
            sides.push(NoteSide {
                from: NoteSource::File,
                // The name of an episode or season says which series it is in.
                title: name.title.filter(|_| !numbered),
                year: name.year.filter(|_| !numbered),
                season: name.season.filter(|_| numbered),
                episode: name.episodes.first().copied().filter(|_| single),
                ids: written(file, &self.local),
            });
        }
        let folder = match self.about.as_str() {
            "movie" | "album" => folders.rsplit('/').next(),
            "tvshow" | "artist" => folders.split('/').next(),
            _ => None,
        };
        if let Some(folder) = folder.filter(|folder| !folder.is_empty()) {
            let (title, year) = dated(folder);
            let ids = written(folder, &self.local);
            let first = &sides[0];
            // The file often only repeats its folder.
            if !ids.is_empty() || first.title.as_ref() != Some(&title) || first.year != year {
                sides.push(NoteSide {
                    from: NoteSource::Folder,
                    title: Some(title),
                    year,
                    season: None,
                    episode: None,
                    ids,
                });
            }
        }
        let number = |key: &str| self.nfo.get(key).and_then(|value| value.parse().ok());
        sides.push(NoteSide {
            from: NoteSource::Nfo,
            title: self.nfo.get("title").cloned(),
            year: number("year"),
            season: number("season").filter(|_| numbered),
            episode: number("episode").filter(|_| single),
            ids: ids(&self.nfo),
        });
        sides.push(NoteSide {
            from: NoteSource::Heya,
            title: Some(self.shown),
            year: self.year,
            season: self.season.filter(|_| numbered),
            episode: self.episode.filter(|_| single),
            ids: ids(&self.record),
        });
        NoteConflict {
            about: match self.about.as_str() {
                "tvshow" => "series".into(),
                "episodedetails" => "episode".into(),
                _ => self.about,
            },
            sides,
        }
    }
}

/// Add both sides to the rows that wait because of a note.
pub(super) async fn describe(pool: &PgPool, rows: &mut [ReviewRow]) -> Result<()> {
    let noted: Vec<_> = rows
        .iter()
        .filter(|row| {
            matches!(
                row.reason.as_str(),
                "sidecar_conflict" | "sidecar_unverified"
            )
        })
        .map(|row| row.id)
        .collect();
    if noted.is_empty() {
        return Ok(());
    }
    let found: Vec<Against> = sqlx::query_as(AGAINST).bind(noted).fetch_all(pool).await?;
    let mut found: std::collections::HashMap<_, _> = found
        .into_iter()
        .map(|item| (item.id, item.conflict()))
        .collect();
    for row in rows {
        row.conflict = found.remove(&row.id);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_gives_its_title_year_and_ids() {
        assert_eq!(
            dated("2012 (2009) {imdb-tt1190080}"),
            ("2012".to_owned(), Some(2009))
        );
        assert_eq!(
            dated("Blade Runner 2099"),
            ("Blade Runner 2099".into(), None)
        );
        assert_eq!(dated("Kronos (Italian dance project)").1, None);
        let local = Values::from([
            ("imdb".to_owned(), "tt1190080".to_owned()),
            ("tmdb".to_owned(), "14161".to_owned()),
        ]);
        let found = written("2012 (2009) {imdb-tt1190080} [x265].mkv", &local);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].value, "tt1190080");
        assert!(written("2012 {imdb-tt11900801}", &local).is_empty());
        assert_eq!(written("2012 [tmdbid=14161]", &local).len(), 1);
    }
}
