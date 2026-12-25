//! Names of people in the credits that file tags give.
//!
//! One tag entry often names several people, such as "A, B" or "A/B", and a
//! person can stand once with a MusicBrainz ID and once by name only. The scan
//! tidies the credits of the songs it publishes, and `heya library credit-names`
//! runs the same rule over the credits saved before. The tags stay as they are
//! in the file details.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::Write,
    path::PathBuf,
};

use anyhow::{Context, Result};
use chrono::Utc;
use serde::Serialize;
use sqlx::{PgConnection, PgPool};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use uuid::Uuid;

use super::joint::SEPARATORS;

/// A tag also writes these without spaces.
const BARE: [&str; 2] = ["/", ";"];
/// A part of a name, not a person of its own.
const SUFFIXES: [&str; 8] = ["jr", "sr", "ii", "iii", "iv", "phd", "md", "esq"];
/// A word that starts this many known names is a first name.
const FIRST_NAME: usize = 5;
/// Above these ordinals stand the parts of split artists.
const SPLIT_ARTISTS: i32 = 1_000_000;

fn fold(name: &str) -> String {
    name.trim().to_lowercase()
}

/// A name without case and accents.
fn plain(name: &str) -> String {
    name.trim()
        .nfd()
        .filter(|&c| !is_combining_mark(c))
        .flat_map(char::to_lowercase)
        .collect()
}

/// The names that the library knows, folded.
#[derive(Default)]
pub(crate) struct Known {
    /// Names that are one, whatever they contain.
    whole: HashSet<String>,
    /// Names with a MusicBrainz ID.
    identified: HashSet<String>,
    artists: HashSet<String>,
    first: HashMap<String, usize>,
}

impl Known {
    /// One row for each name, whether an artist entry has it, and a
    /// MusicBrainz ID that stands beside it.
    fn new(rows: impl IntoIterator<Item = (String, bool, Option<Uuid>)>) -> Self {
        let mut names: HashMap<String, (bool, HashSet<Uuid>)> = HashMap::new();
        for (name, artist, id) in rows {
            let entry = names.entry(name).or_default();
            entry.0 |= artist;
            entry.1.extend(id);
        }
        let mut known = Self::default();
        for (name, (artist, ids)) in &names {
            // A name that names others is one only as an artist of its own:
            // with an ID that none of its parts has.
            let parts: Vec<String> = cut(name)
                .0
                .iter()
                .map(|part| fold(part))
                .filter(|part| !part.is_empty() && !suffix(part))
                .collect();
            if parts.len() > 1 {
                let of_a_part = |id: &Uuid| {
                    parts
                        .iter()
                        .any(|part| names.get(part).is_some_and(|(_, ids)| ids.contains(id)))
                };
                if ids.iter().all(of_a_part) {
                    continue;
                }
            }
            if *artist {
                known.artists.insert(name.clone());
            }
            if !ids.is_empty() {
                known.identified.insert(name.clone());
                let mut words = name.split_whitespace();
                if let (Some(first), Some(_)) = (words.next(), words.next()) {
                    *known.first.entry(first.to_owned()).or_default() += 1;
                }
            }
            known.whole.insert(name.clone());
        }
        known
    }

    pub(crate) async fn load(conn: &mut PgConnection) -> Result<Self> {
        let rows: Vec<(String, bool, Option<Uuid>)> = sqlx::query_as(
            "SELECT lower(btrim(name)),false,musicbrainz_key
             FROM music_contributors
             WHERE musicbrainz_key IS NOT NULL OR artist_id IS NOT NULL
             UNION
             SELECT lower(btrim(e.title)),true,
                 m.provider_entity_key
             FROM entities e LEFT JOIN entity_metadata m ON m.entity_id=e.id
             WHERE e.kind='artist' AND e.available",
        )
        .fetch_all(conn)
        .await?;
        Ok(Self::new(rows))
    }
}

fn suffix(name: &str) -> bool {
    SUFFIXES.contains(&fold(name).trim_end_matches('.'))
}

/// The names between the separators, and what stands between each two.
fn cut(entry: &str) -> (Vec<&str>, Vec<&str>) {
    let lower = entry.to_ascii_lowercase();
    let (mut pieces, mut between) = (Vec::new(), Vec::new());
    let (mut start, mut at) = (0, 0);
    while at < lower.len() {
        let found = SEPARATORS.iter().chain(&BARE).find(|s| {
            entry.is_char_boundary(at) && lower.as_bytes()[at..].starts_with(s.as_bytes())
        });
        match found {
            Some(separator) => {
                pieces.push(&entry[start..at]);
                between.push(&entry[at..at + separator.len()]);
                at += separator.len();
                start = at;
            }
            None => at += 1,
        }
    }
    pieces.push(&entry[start..]);
    (pieces, between)
}

struct Piece {
    name: String,
    /// What must be known for the entry to be cut: the name, or the halves of
    /// a pair that stays one.
    halves: Vec<String>,
    /// What stands before it, without spaces, and as it is written.
    before: String,
    written: String,
}

/// The people that one entry names, if it names others than itself.
pub(crate) fn people(entry: &str, known: &Known) -> Option<Vec<String>> {
    if known.whole.contains(&fold(entry)) {
        return None;
    }
    let (texts, between) = cut(entry);
    if texts.len() < 2 {
        return None;
    }
    // The longest run that is a known name stays one.
    let mut pieces: Vec<Piece> = Vec::new();
    let mut i = 0;
    while i < texts.len() {
        let mut j = texts.len();
        let name = loop {
            let mut run = texts[i].to_owned();
            for k in i..j - 1 {
                run.push_str(between[k]);
                run.push_str(texts[k + 1]);
            }
            // A name whose parts the entry also gives alone is a list.
            let listed = |part: &str| {
                texts
                    .iter()
                    .enumerate()
                    .any(|(at, text)| (at < i || at >= j) && fold(text) == fold(part))
            };
            let listed = || cut(&run).0.iter().all(|part| listed(part));
            if j == i + 1 || known.whole.contains(&fold(&run)) && !listed() {
                break run.trim().to_owned();
            }
            j -= 1;
        };
        let written = if i == 0 { "" } else { between[i - 1] }.to_owned();
        let before = written.trim().to_lowercase();
        i = j;
        if name.is_empty() {
            continue;
        }
        match pieces.last_mut() {
            Some(last) if suffix(&name) => {
                last.name = format!("{}{written}{name}", last.name);
            }
            _ => pieces.push(Piece {
                halves: vec![name.clone()],
                name,
                before,
                written,
            }),
        }
    }
    // With two commas or more, "&" ends the list.
    let list = pieces.iter().filter(|p| p.before == ",").count() > 1;
    // Bands and duos stay one, unless the entry also names a half alone.
    let mut n = 1;
    while n < pieces.len() {
        let (left, right) = (fold(&pieces[n - 1].name), fold(&pieces[n].name));
        let sign = pieces[n].before.clone();
        let alone = |name: &str| {
            pieces
                .iter()
                .enumerate()
                .any(|(at, p)| at != n && at != n - 1 && fold(&p.name) == name)
        };
        let band = sign == "&"
            && ["the ", "his ", "her "]
                .iter()
                .any(|w| right.starts_with(w))
            && !alone(&right);
        let word = |name: &str| !name.contains(' ');
        // Three or more with these signs are a list, not a duo.
        let joins = |at: usize| {
            pieces
                .get(at)
                .is_some_and(|p| matches!(p.before.as_str(), "&" | "x"))
        };
        let pair = joins(n)
            && !(list && sign == "&")
            && !joins(n - 1)
            && !joins(n + 1)
            && (left == right || word(&left) && word(&right) && !alone(&left) && !alone(&right));
        if band || pair {
            let next = pieces.remove(n);
            let last = &mut pieces[n - 1];
            last.name = format!("{}{}{}", last.name, next.written, next.name);
            last.halves.extend(next.halves);
        } else {
            n += 1;
        }
    }
    let is_known = |name: &String| {
        let name = fold(name);
        known.identified.contains(&name)
            || name
                .split_once(", ")
                .is_some_and(|(first, _)| known.identified.contains(first))
    };
    if !pieces.iter().all(|p| p.halves.iter().all(is_known)) {
        return None;
    }
    // "Davis, Miles" is one person.
    if let [a, b] = &pieces[..]
        && b.before == ","
    {
        if known
            .whole
            .contains(&format!("{} {}", fold(&b.name), fold(&a.name)))
        {
            return None;
        }
        let first_name = |name: &str| {
            let name = fold(name);
            !name.contains(' ')
                && !known.artists.contains(&name)
                && known.first.get(&name).is_some_and(|&n| n >= FIRST_NAME)
        };
        if first_name(&a.name) || first_name(&b.name) {
            return None;
        }
    }
    let mut names: Vec<String> = Vec::new();
    for piece in pieces {
        match names.iter_mut().find(|n| plain(n) == plain(&piece.name)) {
            // The spelling of an artist wins.
            Some(kept) => {
                if !known.artists.contains(&fold(kept))
                    && known.artists.contains(&fold(&piece.name))
                {
                    *kept = piece.name;
                }
            }
            None => names.push(piece.name),
        }
    }
    (names != [entry.trim()]).then_some(names)
}

/// One credit that a tag gave.
#[derive(Clone, Serialize, sqlx::FromRow)]
pub(crate) struct Row {
    pub entity_id: Uuid,
    pub ordinal: i32,
    pub role: String,
    pub label: String,
    pub name: String,
    pub join_phrase: Option<String>,
    pub instrument: Option<String>,
    pub artist_id: Option<Uuid>,
    pub musicbrainz_key: Option<Uuid>,
}

impl Row {
    /// A name alone, which the rules may change.
    fn loose(&self) -> bool {
        self.artist_id.is_none() && self.musicbrainz_key.is_none() && self.ordinal < SPLIT_ARTISTS
    }
}

#[derive(Default)]
pub(crate) struct Tidied {
    /// Entries that now name other people than before, with those names.
    pub split: Vec<(String, Vec<String>)>,
    /// Credits that took the ID of their person.
    pub joined: usize,
    /// The credits of each changed song as they were.
    pub before: Vec<Row>,
}

/// Split the entries that name several people, and give a name the ID of the
/// person it means: the only one of that name, with the same role on the same
/// song or album. `known` is read once, when the first entry asks for it.
pub(crate) async fn tidy(
    conn: &mut PgConnection,
    entities: &[Uuid],
    known: &mut Option<Known>,
) -> Result<Tidied> {
    let mut done = Tidied::default();
    let saved: Vec<Row> = sqlx::query_as(
        "SELECT entity_id,ordinal,role,label,name,join_phrase,instrument,artist_id,
             musicbrainz_key
         FROM music_contributors WHERE entity_id=ANY($1) AND source='local'
         ORDER BY entity_id,ordinal",
    )
    .bind(entities)
    .fetch_all(&mut *conn)
    .await?;
    if !saved.iter().any(Row::loose) {
        return Ok(done);
    }
    let mut songs: Vec<(Vec<Row>, Vec<Row>)> = Vec::new();
    for old in saved.chunk_by(|a, b| a.entity_id == b.entity_id) {
        let mut new: Vec<Row> = Vec::new();
        for row in old {
            let joined = row.loose() && !cut(&row.name).1.is_empty();
            if joined && known.is_none() {
                *known = Some(Known::load(conn).await?);
            }
            let names = known
                .as_ref()
                .filter(|_| joined)
                .and_then(|known| people(&row.name, known));
            let Some(names) = names else {
                new.push(row.clone());
                continue;
            };
            done.split.push((row.name.clone(), names.clone()));
            for name in names {
                // The song may credit this person already.
                let listed = old
                    .iter()
                    .chain(&new)
                    .any(|r| r.role == row.role && plain(&r.name) == plain(&name));
                if !listed {
                    new.push(Row {
                        name,
                        ..row.clone()
                    });
                }
            }
        }
        songs.push((old.to_vec(), new));
    }

    let loose: Vec<String> = songs
        .iter()
        .flat_map(|(_, new)| new)
        .filter(|row| row.loose())
        .map(|row| fold(&row.name))
        .collect();
    let identities: HashMap<String, Uuid> = sqlx::query_as::<_, (String, Uuid)>(
        "SELECT lower(btrim(name)),min(musicbrainz_key::text)::uuid
         FROM music_contributors
         WHERE role=ANY(ARRAY['performer','featured','composer','lyricist','conductor',
               'orchestra','ensemble','producer','engineer','mixer','remixer','arranger','other'])
           AND lower(btrim(name))=ANY($1) AND musicbrainz_key IS NOT NULL
         GROUP BY 1 HAVING count(DISTINCT musicbrainz_key)=1",
    )
    .bind(&loose)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    if !identities.is_empty() {
        // Where each of these people stands: on which album or song, as what.
        let found: Vec<(Uuid, String, Uuid)> = sqlx::query_as(
            "WITH albums AS (
                 SELECT coalesce(parent_id,id) AS id FROM entities WHERE id=ANY($1)
             )
             SELECT DISTINCT a.id,c.role,c.musicbrainz_key FROM albums a
             JOIN entities e ON e.id=a.id OR e.parent_id=a.id
             JOIN music_contributors c ON c.entity_id=e.id
             WHERE c.musicbrainz_key=ANY($2)",
        )
        .bind(entities)
        .bind(identities.values().copied().collect::<Vec<_>>())
        .fetch_all(&mut *conn)
        .await?;
        let found: HashSet<_> = found.into_iter().collect();
        let albums: HashMap<Uuid, Uuid> = sqlx::query_as::<_, (Uuid, Uuid)>(
            "SELECT id,coalesce(parent_id,id) FROM entities WHERE id=ANY($1)",
        )
        .bind(entities)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect();
        for row in songs.iter_mut().flat_map(|(_, new)| new) {
            if row.loose()
                && let Some(&id) = identities.get(&fold(&row.name))
                && let Some(&album) = albums.get(&row.entity_id)
                && found.contains(&(album, row.role.clone(), id))
            {
                row.musicbrainz_key = Some(id);
                done.joined += 1;
            }
        }
    }

    for (old, new) in songs {
        let same = old.len() == new.len()
            && old
                .iter()
                .zip(&new)
                .all(|(a, b)| a.name == b.name && a.musicbrainz_key == b.musicbrainz_key);
        if same {
            continue;
        }
        let entity = old[0].entity_id;
        sqlx::query(
            "DELETE FROM music_contributors
             WHERE entity_id=$1 AND source='local' AND ordinal<$2",
        )
        .bind(entity)
        .bind(SPLIT_ARTISTS)
        .execute(&mut *conn)
        .await?;
        for (ordinal, row) in new.iter().filter(|r| r.ordinal < SPLIT_ARTISTS).enumerate() {
            sqlx::query(
                "INSERT INTO music_contributors(entity_id,source,ordinal,role,label,name,
                     join_phrase,instrument,artist_id,musicbrainz_key)
                 VALUES($1,'local',$2,$3,$4,$5,$6,$7,$8,$9)",
            )
            .bind(entity)
            .bind(ordinal as i32)
            .bind(&row.role)
            .bind(&row.label)
            .bind(&row.name)
            .bind(&row.join_phrase)
            .bind(&row.instrument)
            .bind(row.artist_id)
            .bind(row.musicbrainz_key)
            .execute(&mut *conn)
            .await?;
        }
        done.before.extend(old);
    }
    Ok(done)
}

/// Run the rules over the credits saved before. Without `apply`, only say what
/// they would change.
/// The changed credits go to a file first, one JSON row in each line.
pub(crate) async fn run(pool: &PgPool, apply: bool) -> Result<()> {
    let songs: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT entity_id FROM music_contributors
         WHERE source='local' AND artist_id IS NULL AND musicbrainz_key IS NULL
           AND ordinal<$1 ORDER BY 1",
    )
    .bind(SPLIT_ARTISTS)
    .fetch_all(pool)
    .await?;
    let mut file = match apply {
        true => {
            let home = std::env::var("HOME").context("HOME is not set")?;
            let dir = PathBuf::from(home).join(".cache/heya/import");
            std::fs::create_dir_all(&dir)?;
            let name = format!("credit-names-{}.jsonl", Utc::now().format("%Y%m%d-%H%M%S"));
            let path = dir.join(name);
            println!("The changed credits are kept in {}", path.display());
            Some(std::fs::File::create_new(path)?)
        }
        false => None,
    };
    let mut known = None;
    let (mut split, mut joined, mut changed) = (0, 0, 0);
    let mut cuts = BTreeMap::new();
    for batch in songs.chunks(500) {
        let mut tx = pool.begin().await?;
        let done = tidy(&mut tx, batch, &mut known).await?;
        split += done.split.len();
        cuts.extend(done.split);
        joined += done.joined;
        changed += done
            .before
            .iter()
            .map(|r| r.entity_id)
            .collect::<HashSet<_>>()
            .len();
        match &mut file {
            Some(file) => {
                for row in &done.before {
                    writeln!(file, "{}", serde_json::to_string(row)?)?;
                }
                file.sync_data()?;
                tx.commit().await?;
            }
            None => tx.rollback().await?,
        }
    }
    if !apply {
        for (entry, names) in &cuts {
            println!("{entry}\t->\t{}", names.join("\t+\t"));
        }
    }
    println!(
        "{} {split} entries split, {joined} names joined to their person, {changed} songs changed",
        if apply { "Written:" } else { "Would write:" }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known() -> Known {
        let identified = [
            "don schlitz",
            "marc acardipane",
            "the stunned guys",
            "cliff richard",
            "the shadows",
            "pulse",
            "sphere",
            "york",
            "dan",
            "kyle",
            "devin",
            "miles davis",
            "miles",
            "davis",
            "harry connick",
            "rebelion",
            "rebelión",
            "bing crosby",
            "his orchestra",
            "alex",
            "steve lacy",
            "fousheé",
            "nosferatu",
            "endymion",
            "cosmic gate",
            "arnej",
            "nghtmre",
            "dillon francis",
            "marshmello",
            "halsey",
            "jacques lu cont",
            "jack antonoff",
            "frank dukes",
            "malay",
            "lorde",
            "kurt hugo schneider",
            "the chain gang of 1974",
        ];
        let artists = [
            "tyler, the creator",
            "pharrell williams",
            "earth, wind & fire",
            "rebelion",
            "endymion & nosferatu",
            "cosmic gate & arnej",
            "nghtmre & dillon francis",
            "sultan & ned shepard",
        ];
        let id = |n: usize| Uuid::from_u128(n as u128 + 1);
        let mut rows: Vec<_> = identified
            .iter()
            .chain(&artists)
            .enumerate()
            .map(|(n, name)| (name.to_string(), n >= identified.len(), Some(id(n))))
            .collect();
        // A tag text that was given the ID of one of its people, and an entry
        // of the library without an ID.
        let marshmello = identified.iter().position(|n| *n == "marshmello").unwrap();
        rows.push(("marshmello, halsey".into(), false, Some(id(marshmello))));
        rows.push(("marshmello, halsey".into(), true, None));
        Known::new(rows)
    }

    fn split(entry: &str) -> Option<Vec<String>> {
        people(entry, &known())
    }

    #[test]
    fn lists_of_known_people_are_cut() {
        assert_eq!(
            split("Steve Lacy, Fousheé, Fousheé").unwrap(),
            ["Steve Lacy", "Fousheé"]
        );
        assert_eq!(split("Don Schlitz/Don Schlitz").unwrap(), ["Don Schlitz"]);
        assert_eq!(
            split("Tyler, The Creator, Pharrell Williams").unwrap(),
            ["Tyler, The Creator", "Pharrell Williams"]
        );
        assert_eq!(
            split("Marc Acardipane, Marc Acardipane & The Stunned Guys, The Stunned Guys").unwrap(),
            ["Marc Acardipane", "The Stunned Guys"]
        );
        assert_eq!(
            split("Harry Connick, Jr., Don Schlitz").unwrap(),
            ["Harry Connick, Jr.", "Don Schlitz"]
        );
        assert_eq!(split("Rebelion, RebelióN").unwrap(), ["Rebelion"]);
        assert_eq!(split("York & Dan & Kyle").unwrap(), ["York", "Dan", "Kyle"]);
        for (entry, names) in [
            (
                "Nosferatu, Endymion, Endymion & Nosferatu",
                &["Nosferatu", "Endymion"][..],
            ),
            (
                "Cosmic Gate, Cosmic Gate & Arnej, Arnej",
                &["Cosmic Gate", "Arnej"],
            ),
            (
                "NGHTMRE & Dillon Francis, NGHTMRE, Dillon Francis",
                &["NGHTMRE", "Dillon Francis"],
            ),
            (
                "Marshmello, Halsey, Jacques Lu Cont",
                &["Marshmello", "Halsey", "Jacques Lu Cont"],
            ),
            (
                "Jack Antonoff, Frank Dukes, Malay & Lorde",
                &["Jack Antonoff", "Frank Dukes", "Malay", "Lorde"],
            ),
            (
                "Dillon Francis, Sultan & Ned Shepard, The Chain Gang Of 1974",
                &[
                    "Dillon Francis",
                    "Sultan & Ned Shepard",
                    "The Chain Gang Of 1974",
                ],
            ),
        ] {
            assert_eq!(split(entry).unwrap(), names, "{entry}");
        }
        assert_eq!(
            split("Don Schlitz, Kyle X Alex").unwrap(),
            ["Don Schlitz", "Kyle X Alex"]
        );
    }

    #[test]
    fn one_name_stays_whole() {
        for entry in [
            "Cliff Richard & The Shadows",
            "Bing Crosby & His Orchestra",
            "Pulse & Sphere",
            "Kyle & Devin",
            "Kurt Hugo Schneider & Malay, Kyle & Nobody",
            "York & Dan",
            "Kyle X Alex",
            "Alex & Alex",
            "Davis, Miles",
            "Harry Connick, Jr.",
            "Earth, Wind & Fire",
            "Tyler, The Creator",
            "Don Schlitz, Nobody Known",
            "AC/DC",
        ] {
            assert_eq!(split(entry), None, "{entry}");
        }
    }
}
