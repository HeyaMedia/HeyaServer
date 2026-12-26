//! One artist name that credits several artists, such as "A & B" or "A feat. B".
//!
//! `metadata::joint_artists` decides that a credit names separate artists and
//! records the parts as contributor rows. A later scan reads those rows, so the
//! decision holds. The album keeps its catalog key: only its artist changes.

use std::collections::{BTreeSet, HashMap};

use anyhow::Result;
use sqlx::PgConnection;
use uuid::Uuid;

use super::plan::{Layout, Plan, artist_key};

/// Contributor labels that record a split. Joining the rows of one label gives
/// the printed credit again.
const ALBUM: &str = "joint_album_artist";
const TRACK: &str = "joint_artist";

/// Text that can stand between two artists. "AC/DC" and "W&W" have no spaces.
pub(super) const SEPARATORS: [&str; 11] = [
    " & ",
    " / ",
    ", ",
    " feat. ",
    " feat ",
    " ft. ",
    " ft ",
    " featuring ",
    " x ",
    " vs. ",
    " vs ",
];

/// Words that join artists but also stand inside many names, so the text alone
/// never cuts at them. Tags or a matched credit must name both sides.
const WORDS: [&str; 5] = [" and ", " with ", " presents ", " pres. ", " pres "];

/// One artist of a credit, as printed, and the text that follows the name.
#[derive(Clone)]
pub(crate) struct Credited {
    pub name: String,
    pub join: String,
    pub mbid: Option<Uuid>,
}

#[derive(Clone)]
pub(super) struct Part {
    pub credited: Credited,
    /// The catalog key and title of the artist, which can exist already.
    pub key: String,
    pub title: String,
    /// The artist exists and has a MusicBrainz ID.
    pub identified: bool,
}

/// Recorded splits by folded credit.
pub(super) type Splits = HashMap<String, Vec<Part>>;

fn fold(name: &str) -> String {
    name.trim().to_lowercase()
}

/// A name for comparison: "A & B" and "A and B" are printed for each other.
pub(crate) fn alike(name: &str) -> String {
    fold(name).replace(" & ", " and ")
}

/// The credit can name several artists.
pub(crate) fn is_joint(credit: &str) -> bool {
    !separators(credit, true).is_empty()
}

/// The credit is this name, or begins with it and then names others.
pub(super) fn leads(credit: &str, name: &str) -> bool {
    let (credit, name) = (alike(credit), alike(name));
    !name.is_empty()
        && credit.strip_prefix(&name).is_some_and(|rest| {
            rest.is_empty()
                || rest.starts_with(" and ")
                || SEPARATORS
                    .iter()
                    .any(|separator| rest.starts_with(separator))
        })
}

/// The separators of a credit as byte ranges.
fn separators(credit: &str, words: bool) -> Vec<(usize, usize)> {
    let words = if words { &WORDS[..] } else { &[] };
    let lower = credit.to_ascii_lowercase();
    let mut found = Vec::new();
    let mut at = 0;
    while at < lower.len() {
        let here = SEPARATORS.iter().chain(words).find(|s| {
            lower.as_bytes()[at..].starts_with(s.as_bytes()) && credit.is_char_boundary(at)
        });
        match here {
            Some(separator) => {
                found.push((at, at + separator.len()));
                at += separator.len();
            }
            None => at += 1,
        }
    }
    found
}

/// The credit cut at every separator that is not a word of its own.
pub(crate) fn pieces(credit: &str) -> Vec<Credited> {
    let mut result = Vec::new();
    let mut start = 0;
    let cuts = separators(credit, false);
    for (from, to) in cuts.into_iter().chain([(credit.len(), credit.len())]) {
        let name = credit[start..from].trim();
        if name.is_empty() {
            return Vec::new();
        }
        result.push(Credited {
            name: name.to_owned(),
            join: credit[from..to].to_owned(),
            mbid: None,
        });
        start = to;
    }
    result
}

/// The credit as these artists and nothing else, in the printed order. A name
/// that contains a separator stays whole.
pub(crate) fn arrange(credit: &str, names: &[(String, Option<Uuid>)]) -> Option<Vec<Credited>> {
    if names.len() < 2 {
        return None;
    }
    let cuts = separators(credit, true);
    let mut left: Vec<_> = names.iter().collect();
    // "A B" must not lose to "A".
    left.sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
    let mut result = Vec::new();
    let mut at = 0;
    loop {
        let (index, end, cut) = left.iter().enumerate().find_map(|(index, (name, _))| {
            cuts.iter()
                .map(|&(from, to)| (from, Some(to)))
                .chain([(credit.len(), None)])
                .find(|&(from, _)| from >= at && alike(&credit[at..from]) == alike(name))
                .map(|(from, to)| (index, from, to))
        })?;
        let (_, mbid) = left.remove(index);
        result.push(Credited {
            name: credit[at..end].trim().to_owned(),
            join: cut.map_or_else(String::new, |to| credit[end..to].to_owned()),
            mbid: *mbid,
        });
        match cut {
            Some(to) => at = to,
            None => return left.is_empty().then_some(result),
        }
    }
}

/// The recorded splits of these credits in one library.
pub(super) async fn load(
    conn: &mut PgConnection,
    library: Uuid,
    credits: &BTreeSet<String>,
) -> Result<Splits> {
    let mut splits = Splits::new();
    // The first artist of a split credit is the text before one separator.
    let first: Vec<String> = credits
        .iter()
        .flat_map(|credit| {
            separators(credit, true)
                .into_iter()
                .map(|(from, _)| fold(&credit[..from]))
        })
        .collect();
    if first.is_empty() {
        return Ok(splits);
    }
    let rows: Vec<(Uuid, String, String, String, Option<Uuid>)> = sqlx::query_as(
        "WITH found AS (
             SELECT DISTINCT c.entity_id,c.label FROM music_contributors c
             JOIN entities e ON e.id=c.entity_id AND e.library_id=$1
             WHERE c.role='performer' AND lower(btrim(c.name))=ANY($2)
               AND c.source='local' AND c.label=ANY($3)
         )
         SELECT c.entity_id,c.label,c.name,coalesce(c.join_phrase,''),c.musicbrainz_key
         FROM music_contributors c JOIN found f USING(entity_id,label)
         WHERE c.source='local' ORDER BY c.entity_id,c.label,c.ordinal",
    )
    .bind(library)
    .bind(first)
    .bind([ALBUM, TRACK])
    .fetch_all(&mut *conn)
    .await?;
    for group in rows.chunk_by(|a, b| (a.0, &a.1) == (b.0, &b.1)) {
        let credit = fold(
            &group
                .iter()
                .map(|row| format!("{}{}", row.2, row.3))
                .collect::<String>(),
        );
        // One artist can stand for a credit whose guests are unknown. The
        // join phrase then holds them.
        if group.len() < 2 && group[0].3.is_empty()
            || !credits.contains(&credit)
            || splits.contains_key(&credit)
        {
            continue;
        }
        let mut parts = Vec::new();
        for row in group {
            // A part goes to the artist with its ID. Without one it goes to
            // the artist that keeps the name, never to one split off it.
            let named = artist_key(&row.2);
            let existing: Option<(String, String, bool)> = sqlx::query_as(
                "SELECT e.entity_key,e.title,EXISTS (SELECT FROM entities_details d
                         WHERE d.entity_id=e.id AND d.key='musicbrainz')
                 FROM entities e
                 WHERE e.library_id=$1 AND e.kind='artist' AND (e.entity_key=$2
                     OR lower(btrim(e.title))=$3 AND EXISTS (SELECT FROM entities_details d
                         WHERE d.entity_id=e.id AND d.key='musicbrainz' AND lower(d.value)=$4))
                 ORDER BY EXISTS (SELECT FROM entities_details d WHERE d.entity_id=e.id
                         AND d.key='musicbrainz' AND lower(d.value)=$4) DESC,
                     e.available DESC,e.id LIMIT 1",
            )
            .bind(library)
            .bind(&named)
            .bind(fold(&row.2))
            .bind(row.4.map(|id| id.to_string()))
            .fetch_optional(&mut *conn)
            .await?;
            let (key, title, identified) =
                existing.unwrap_or_else(|| (named, row.2.trim().to_owned(), false));
            parts.push(Part {
                credited: Credited {
                    name: row.2.clone(),
                    join: row.3.clone(),
                    mbid: row.4,
                },
                key,
                title,
                identified,
            });
        }
        splits.insert(credit, parts);
    }
    Ok(splits)
}

/// The artists that carry a split credit as their whole name.
pub(super) async fn combined(
    conn: &mut PgConnection,
    library: Uuid,
    splits: &Splits,
) -> Result<Vec<Uuid>> {
    if splits.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_scalar(
        "SELECT id FROM entities
         WHERE library_id=$1 AND kind='artist' AND lower(btrim(title))=ANY($2)",
    )
    .bind(library)
    .bind(splits.keys().cloned().collect::<Vec<_>>())
    .fetch_all(conn)
    .await?)
}

/// Record a new split on the albums and songs of the combined artist. The next
/// publication of their files reads it and writes the final rows.
pub(super) async fn record(
    conn: &mut PgConnection,
    artist: Uuid,
    parts: &[Credited],
) -> Result<()> {
    let entities: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT id,true FROM music_albums WHERE primary_artist_id=$1
         UNION ALL
         SELECT c.entity_id,false FROM music_credits c
         JOIN music_tracks t ON t.id=c.entity_id WHERE c.artist_id=$1",
    )
    .bind(artist)
    .fetch_all(&mut *conn)
    .await?;
    for (entity, album) in entities {
        write(conn, entity, if album { ALBUM } else { TRACK }, parts).await?;
    }
    Ok(())
}

/// The songs of a library that show this credit as a recorded split.
pub(crate) async fn credited_songs(
    conn: &mut PgConnection,
    library: Uuid,
    credit: &str,
) -> Result<Vec<Uuid>> {
    let credit = fold(credit);
    let first: Vec<String> = separators(&credit, true)
        .into_iter()
        .map(|(from, _)| fold(&credit[..from]))
        .collect();
    Ok(sqlx::query_scalar(
        "WITH found AS (
             SELECT DISTINCT c.entity_id FROM music_contributors c
             JOIN entities e ON e.id=c.entity_id AND e.library_id=$1 AND e.kind='track'
             WHERE c.role='performer' AND lower(btrim(c.name))=ANY($2)
               AND c.source='local' AND c.label=$3
         )
         SELECT c.entity_id FROM music_contributors c JOIN found f USING(entity_id)
         WHERE c.source='local' AND c.label=$3 GROUP BY c.entity_id
         HAVING lower(btrim(string_agg(c.name||coalesce(c.join_phrase,''),'' ORDER BY c.ordinal)))=$4",
    )
    .bind(library)
    .bind(first)
    .bind(TRACK)
    .bind(credit)
    .fetch_all(conn)
    .await?)
}

/// Record another split of a credit on the songs that show it.
pub(super) async fn replace(
    conn: &mut PgConnection,
    songs: &[Uuid],
    parts: &[Credited],
) -> Result<()> {
    sqlx::query(
        "DELETE FROM music_contributors WHERE entity_id=ANY($1) AND source='local' AND label=$2",
    )
    .bind(songs)
    .bind(TRACK)
    .execute(&mut *conn)
    .await?;
    for &song in songs {
        write(conn, song, TRACK, parts).await?;
    }
    Ok(())
}

async fn write(
    conn: &mut PgConnection,
    entity: Uuid,
    label: &str,
    parts: &[Credited],
) -> Result<()> {
    for (ordinal, part) in parts.iter().enumerate() {
        // Above the ordinals that file tags use.
        sqlx::query(
            "INSERT INTO music_contributors
                 (entity_id,source,ordinal,role,label,name,join_phrase,musicbrainz_key)
             VALUES ($1,'local',$2,'performer',$3,$4,$5,$6)
             ON CONFLICT(entity_id,source,ordinal) DO NOTHING",
        )
        .bind(entity)
        .bind(1_000_000 + ordinal as i32)
        .bind(label)
        .bind(&part.name)
        .bind(&part.join)
        .bind(part.mbid)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Row {
    role: String,
    label: String,
    name: String,
    join_phrase: Option<String>,
    instrument: Option<String>,
    artist_id: Option<Uuid>,
    musicbrainz_key: Option<Uuid>,
}

/// Give each artist of a split credit its own contributor row, after the file
/// tags wrote theirs, and remove the combined artist when nothing uses it.
pub(super) async fn finish(
    conn: &mut PgConnection,
    plan: &Plan,
    ids: &HashMap<String, Uuid>,
    combined: &[Uuid],
) -> Result<()> {
    if plan.1.is_empty() {
        return Ok(());
    }
    let mut changed = Vec::new();
    for (key, item) in &plan.0 {
        let album = item.album_credit.as_ref().and_then(|c| plan.1.get(c));
        let track = item.track_credit.as_ref().and_then(|c| plan.1.get(c));
        if album.is_none() && track.is_none() {
            continue;
        }
        let entity = ids[key];
        changed.push(entity);
        // The whole credit and each part replace what the tags wrote.
        let replaced: BTreeSet<String> = [&item.album_credit, &item.track_credit]
            .into_iter()
            .flatten()
            .filter(|credit| plan.1.contains_key(*credit))
            .flat_map(|credit| {
                plan.1[credit]
                    .iter()
                    .map(|part| fold(&part.credited.name))
                    .chain([credit.clone()])
            })
            .collect();
        let saved: Vec<Row> = sqlx::query_as(
            "SELECT role,label,name,join_phrase,instrument,artist_id,musicbrainz_key
             FROM music_contributors WHERE entity_id=$1 AND source='local' ORDER BY ordinal",
        )
        .bind(entity)
        .fetch_all(&mut *conn)
        .await?;
        let row = |part: &Part, label: &str, join: String| Row {
            role: "performer".into(),
            label: label.into(),
            name: part.credited.name.clone(),
            join_phrase: Some(join),
            instrument: None,
            artist_id: ids.get(&part.key).copied(),
            musicbrainz_key: part.credited.mbid,
        };
        let mut rows = Vec::new();
        let (main, label) = match item.layout {
            Layout::Album => (album, ALBUM),
            _ => (track, TRACK),
        };
        for part in main.into_iter().flatten() {
            rows.push(row(part, label, part.credited.join.clone()));
        }
        // A song of a shared album shows on the page of each album artist.
        if matches!(item.layout, Layout::Track { .. }) {
            for part in album.into_iter().flatten() {
                let name = fold(&part.credited.name);
                if !rows.iter().any(|r| fold(&r.name) == name) {
                    rows.push(row(part, "album_artist", String::new()));
                }
            }
        }
        rows.extend(
            saved
                .into_iter()
                .filter(|r| r.role != "performer" || !replaced.contains(&fold(&r.name))),
        );
        sqlx::query("DELETE FROM music_contributors WHERE entity_id=$1 AND source='local'")
            .bind(entity)
            .execute(&mut *conn)
            .await?;
        for (ordinal, row) in rows.into_iter().enumerate() {
            sqlx::query(
                "INSERT INTO music_contributors
                     (entity_id,source,ordinal,role,label,name,join_phrase,instrument,artist_id,musicbrainz_key)
                 VALUES ($1,'local',$2,$3,$4,$5,$6,$7,
                     (SELECT a.id FROM music_artists a WHERE a.id=$8 AND NOT EXISTS (
                         SELECT FROM entities_details d WHERE d.entity_id=a.id
                           AND d.key='musicbrainz' AND lower(d.value)<>$9::uuid::text)),$9)",
            )
            .bind(entity)
            .bind(ordinal as i32)
            .bind(row.role)
            .bind(row.label)
            .bind(row.name)
            .bind(row.join_phrase)
            .bind(row.instrument)
            .bind(row.artist_id)
            .bind(row.musicbrainz_key)
            .execute(&mut *conn)
            .await?;
        }
    }
    sqlx::query("DELETE FROM music_credits WHERE entity_id=ANY($1) AND artist_id=ANY($2)")
        .bind(changed)
        .bind(combined)
        .execute(&mut *conn)
        .await?;
    // Keep an artist that still has albums, songs or anything an account saved.
    sqlx::query(
        "DELETE FROM entities e WHERE e.id=ANY($1) AND e.kind='artist'
           AND NOT EXISTS (SELECT FROM entities c WHERE c.parent_id=e.id)
           AND NOT EXISTS (SELECT FROM music_credits c WHERE c.artist_id=e.id)
           AND NOT EXISTS (SELECT FROM music_contributors c WHERE c.artist_id=e.id)
           AND NOT EXISTS (SELECT FROM list_items i WHERE i.entity_id=e.id)
           AND NOT EXISTS (SELECT FROM entity_overrides o WHERE o.entity_id=e.id)
           AND NOT EXISTS (SELECT FROM entity_progress p WHERE p.entity_id=e.id)
           AND NOT EXISTS (SELECT FROM play_events p WHERE p.entity_id=e.id)",
    )
    .bind(combined)
    .execute(conn)
    .await?;
    Ok(())
}
