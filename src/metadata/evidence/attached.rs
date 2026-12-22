//! Secondary evidence for roots with no scanner IDs. Never replace a supplied ID.
use super::{Claims, PgConnection, Uuid};

fn comparable(s: &str) -> String {
    s.replace('&', " and ")
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Consult only companions actually attached to a live episode. Require one
/// directory and agreement between both sidecars on both show identifiers.
pub(super) async fn series(
    conn: &mut PgConnection,
    id: Uuid,
    local: &str,
    year: i32,
) -> sqlx::Result<Option<(String, i32, Claims)>> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "WITH companions AS MATERIALIZED (
            SELECT DISTINCT f.library_path_id,d.value path FROM entities season
            JOIN entities ep ON ep.parent_id=season.id AND ep.available
            JOIN entity_files ef ON ef.entity_id=ep.id
            JOIN library_files f ON f.id=ef.file_id AND f.status='ok' AND NOT f.rescan_needed
            JOIN library_files_details d ON d.file_id=f.id AND d.key='companion_path'
            WHERE season.parent_id=$1 AND season.available
              AND (d.value LIKE '%/tvshow.nfo' OR d.value LIKE '%/.plexmatch')
            LIMIT 3
         ) SELECT c.path,d.key,d.value FROM companions c
           JOIN library_files n ON n.library_path_id=c.library_path_id AND n.path=c.path
             AND n.status='ok' AND n.class='sidecar' AND NOT n.rescan_needed AND NOT n.inspection_pending
           JOIN library_files_details d ON d.file_id=n.id AND d.ordinal=0
           WHERE (SELECT count(*) FROM companions)=2
             AND d.key IN ('nfo_imdb','nfo_tvdb','nfo_tmdb','nfo_kind','nfo_title','nfo_year')",
    )
    .bind(id)
    .fetch_all(conn)
    .await?;
    let (mut nfo, mut plex) = (Claims::new(), Claims::new());
    let mut folder = None;
    for (path, key, value) in rows {
        let Some((dir, file)) = path.rsplit_once('/') else {
            return Ok(None);
        };
        if folder.as_deref().is_some_and(|old| old != dir) {
            return Ok(None);
        }
        folder = Some(dir.to_string());
        let target = if file == "tvshow.nfo" {
            &mut nfo
        } else {
            &mut plex
        };
        target.insert(key.trim_start_matches("nfo_").to_owned(), value);
    }
    let (Some(name), Some(alias), Some(first), Some(directory)) = (
        nfo.get("title"),
        plex.get("title"),
        nfo.get("year").and_then(|y| y.parse::<i32>().ok()),
        folder,
    ) else {
        return Ok(None);
    };
    if nfo.get("kind").map(String::as_str) != Some("tvshow")
        || plex.get("kind").map(String::as_str) != Some("tvshow")
        || ["imdb", "tvdb"]
            .iter()
            .any(|&k| !nfo.contains_key(k) || nfo.get(k) != plex.get(k))
        || plex.get("tmdb").is_some_and(|v| nfo.get("tmdb") != Some(v))
        || name.len() > 256
        || name.chars().any(char::is_control)
    {
        return Ok(None);
    }
    let clean = |s: &str| comparable(s.strip_suffix(&format!(" ({year})")).unwrap_or(s));
    let key = clean(local);
    let dir = directory.rsplit('/').next().unwrap_or_default();
    // A year can be a literal part of the title, as in Blade Runner 2099.
    let title_year = comparable(dir) == comparable(name) && dir == format!("{local} {year}");
    // A stylized single I in the middle of a word may be written as 1.
    // Never collapse a numbered sequel or discard a year.
    let stylized = clean(name);
    let spelling = stylized.match_indices('1').count() == 1
        && stylized.split_once('1').is_some_and(|(before, after)| {
            before.ends_with(char::is_alphabetic)
                && after.starts_with(char::is_alphabetic)
                && format!("{before}i{after}") == key
        });
    let related = spelling
        || stylized == key
        || name
            .split_once(':')
            .is_some_and(|(short, _)| clean(short) == key)
        || ["Star Wars ", "Marvel's ", "DC's "].iter().any(|prefix| {
            local
                .strip_prefix(prefix)
                .is_some_and(|rest| comparable(rest) == stylized)
        });
    if key.len() < 4
        || clean(alias) != stylized
        || (!title_year && (clean(dir) != key || !related || first.abs_diff(year) > 1))
    {
        return Ok(None);
    }
    let name = name.clone();
    nfo.retain(|k, _| matches!(k.as_str(), "imdb" | "tvdb" | "tmdb"));
    Ok(Some((name, first, nfo)))
}

/// A compilation's album artist is not evidence about the performer. Require
/// one unambiguous performer MBID and an exact credit in the scanned tags.
pub(crate) async fn performer(pool: &sqlx::PgPool, id: Uuid) -> sqlx::Result<Option<Uuid>> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT DISTINCT a.title,artist.value,mb.value FROM music_credits c
         JOIN entities a ON a.id=c.artist_id AND a.available
         JOIN entities t ON t.id=c.entity_id AND t.kind='track' AND t.available AND t.library_id=a.library_id
         JOIN entity_files ef ON ef.entity_id=t.id
         JOIN library_files f ON f.id=ef.file_id AND f.status='ok' AND NOT f.rescan_needed
         JOIN library_files_details artist ON artist.file_id=f.id AND artist.key='probe_music_tag_artist'
         JOIN library_files_details mb ON mb.file_id=f.id AND mb.key='probe_music_tag_musicbrainz_artistid'
         WHERE c.artist_id=$1 AND c.role='performer'
           -- A tag that proved wrong says nothing.
           AND NOT EXISTS (SELECT FROM entities_details r WHERE r.entity_id=a.id
               AND r.key='musicbrainz_rejected' AND r.value=lower(mb.value))
         LIMIT 2",
    ).bind(id).fetch_all(pool).await?;
    let [(artist, tag, raw)] = rows.as_slice() else {
        return Ok(None);
    };
    if artist.trim().to_lowercase() != tag.trim().to_lowercase() {
        return Ok(None);
    }
    Ok(super::tag_mbid(raw))
}
