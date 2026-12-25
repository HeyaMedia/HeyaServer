//! What a file's title says where its number is wrong. A file without an
//! episode ID that has the title of one episode of its series is that episode.
//! So is a file whose ID and title both contradict the record it sits on.
use super::{Binding, Link, Result, Stated, Tx, Uuid, identity, spelled};
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet};

#[derive(sqlx::FromRow)]
struct Episode {
    id: Uuid,
    title: String,
    shown: String,
    current: Option<Uuid>,
    /// Matched without a person, and nothing pending.
    automatic: bool,
    /// One file with one episode, and no hand edit.
    free: bool,
    /// The TVDB ID that its sidecar states.
    stated: Option<String>,
}

/// What the files and the records of a series say about each other.
#[derive(Default)]
pub(crate) struct Proof {
    /// Title and stated TVDB ID of the files that state one.
    files: BTreeMap<Uuid, (String, String)>,
    /// Title and TVDB ID of the records.
    records: BTreeMap<Uuid, (String, String)>,
    /// The files that name each record, by its ID or its title.
    claims: BTreeMap<Uuid, BTreeSet<Uuid>>,
}

impl Proof {
    /// True when the file's ID and title both speak against the record.
    fn contradicts(&self, file: Uuid, record: Uuid) -> bool {
        let (Some((title, stated)), Some((name, tvdb))) =
            (self.files.get(&file), self.records.get(&record))
        else {
            return false;
        };
        stated != tvdb && !generic(&spelled(title)) && !agree(title, name)
    }

    /// Two contradictions can still be two wordings of one episode. A third
    /// proof is needed: another file names the record.
    pub(crate) fn refuses(&self, file: Uuid, record: Uuid) -> bool {
        self.contradicts(file, record)
            && self
                .claims
                .get(&record)
                .is_some_and(|files| files.iter().any(|&other| other != file))
    }
}

/// A title without what only one side writes.
fn loose(title: &str) -> String {
    let title = spelled(&title.replace('×', " x "));
    let mut words: Vec<_> = title.split(' ').collect();
    if let [.., "part", number] = words[..] {
        let number = match number {
            "one" | "i" => "1",
            "two" | "ii" => "2",
            number => number,
        };
        words.truncate(words.len() - 2);
        words.push(number);
    }
    words.retain(|word| !matches!(*word, "x" | "the" | "a" | "an"));
    words.concat()
}

/// True for two spellings of one title, or a title within the other.
fn agree(a: &str, b: &str) -> bool {
    let (a, b) = (loose(a), loose(b));
    if a == b || (a.len().min(b.len()) >= 6 && (a.contains(&b) || b.contains(&a))) {
        return true;
    }
    let (a, b): (Vec<_>, Vec<_>) = (a.chars().collect(), b.chars().collect());
    // The longest common subsequence, one row at a time.
    let mut row = vec![0usize; b.len() + 1];
    for x in &a {
        let mut before = 0;
        for (i, y) in b.iter().enumerate() {
            let above = row[i + 1];
            row[i + 1] = if x == y {
                before + 1
            } else {
                above.max(row[i])
            };
            before = above;
        }
    }
    200 * row[b.len()] >= 85 * (a.len() + b.len())
}

/// A title that many episodes can have.
fn generic(title: &str) -> bool {
    matches!(
        title,
        "" | "pilot"
            | "finale"
            | "season finale"
            | "series finale"
            | "premiere"
            | "season premiere"
            | "special"
            | "untitled"
            | "tba"
    ) || title.chars().all(|c| c.is_ascii_digit() || c == ' ')
        || ["episode", "part", "pt", "chapter", "ep"]
            .iter()
            .filter_map(|word| title.strip_prefix(word))
            .map(str::trim_start)
            .any(|rest| {
                rest.chars().all(|c| c.is_ascii_digit()) || matches!(rest, "one" | "two" | "three")
            })
}

/// The title without its part number, and the number.
fn part(title: &str) -> Option<(&str, u32)> {
    let (base, number) = title.rsplit_once(' ')?;
    Some((base, number.parse().ok()?))
}

/// A season on its own does not know what other files claim. It gives no record
/// that another episode holds to a file which states another TVDB ID and has
/// another title, or a match by number would undo the release of that file.
pub(crate) async fn keep_apart(
    pool: &PgPool,
    bindings: &mut Vec<Binding>,
    links: &[Link],
) -> Result<()> {
    let (files, records): (Vec<_>, Vec<_>) =
        bindings.iter().map(|b| (b.local_id, b.entity_id)).unzip();
    let taken: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT x.id,x.record,d.value FROM unnest($1::uuid[],$2::uuid[]) x(id,record)
         JOIN entities e ON e.id=x.id AND e.kind='episode'
         JOIN entity_files a ON a.entity_id=e.id
         JOIN library_files n ON n.primary_file_id=a.file_id AND n.class='sidecar'
         JOIN library_files_details d ON d.file_id=n.id AND d.ordinal=0 AND d.key='nfo_tvdb'
         WHERE EXISTS (SELECT FROM entity_metadata m
             JOIN entities o ON o.id=m.entity_id AND o.available AND o.library_id=e.library_id
             WHERE m.provider_entity_key=x.record AND m.entity_id<>e.id)",
    )
    .bind(files)
    .bind(records)
    .fetch_all(pool)
    .await?;
    bindings.retain(|binding| {
        !taken.iter().any(|(file, record, stated)| {
            (*file, *record) == (binding.local_id, binding.entity_id)
                && !generic(&spelled(&binding.title))
                && links
                    .iter()
                    .filter(|link| link.entity_id == Some(*record))
                    .all(|link| {
                        link.external_ids.get("tvdb") != Some(stated)
                            && std::iter::once(&link.title)
                                .chain(link.titles.values())
                                .all(|name| !agree(&binding.title, name))
                    })
        })
    });
    Ok(())
}

/// Add to `stated` the files that their titles move, and release those that
/// sit on another file's episode. A file moves to an episode that another one
/// holds only if that one leaves in the same step, so a chain or a ring moves
/// as a whole or not at all.
pub(super) async fn extend(
    tx: &mut Tx<'_>,
    series: Uuid,
    language: &str,
    links: &[Link],
    stated: &mut Stated,
) -> Result<()> {
    let mut records = BTreeMap::<String, BTreeSet<Uuid>>::new();
    let mut proof = Proof::default();
    for link in links.iter().filter(|link| link.relation == "placement") {
        let Some(id) = link.entity_id.filter(|id| !id.is_nil()) else {
            continue;
        };
        records.entry(spelled(&link.title)).or_default().insert(id);
        if let Some(tvdb) = identity(link) {
            proof
                .records
                .insert(id, (link.title.clone(), tvdb.to_owned()));
        }
    }
    if records.is_empty() {
        return Ok(());
    }
    let episodes: Vec<Episode> = sqlx::query_as(
        "SELECT e.id,e.title,e.display_title AS shown,m.provider_entity_key AS current,
                m.entity_id IS NULL OR (m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
                  AND m.refresh_request_key IS NULL AND m.season_order IS NULL
                  AND (m.match_state='ready' OR (m.match_state='no_match'
                    AND m.provider_entity_key IS NULL AND m.last_error IS NULL))) AS automatic,
                pm.season_order IS NULL AND pm.review_choice_key IS NULL
                  AND pm.dismissed_fingerprint IS NULL
                  AND pm.last_error IS DISTINCT FROM 'binding_conflict'
                  AND NOT EXISTS (SELECT FROM entity_overrides o WHERE o.entity_id=e.id)
                  AND (SELECT count(*)=1 AND bool_and(f.status='ok' AND NOT f.rescan_needed
                             AND NOT f.inspection_pending
                             AND NOT EXISTS (SELECT FROM entity_files o WHERE o.file_id=f.id
                                 AND o.entity_id<>e.id))
                       FROM entity_files a JOIN library_files f ON f.id=a.file_id
                         AND f.class='primary' WHERE a.entity_id=e.id) AS free,
                (SELECT d.value FROM entity_files a
                   JOIN library_files n ON n.primary_file_id=a.file_id AND n.class='sidecar'
                   JOIN library_files_details d ON d.file_id=n.id AND d.ordinal=0
                     AND d.key='nfo_tvdb'
                   WHERE a.entity_id=e.id LIMIT 1) AS stated

         FROM entities p JOIN entities e ON e.parent_id=p.id AND e.available AND e.kind='episode'
         LEFT JOIN entity_metadata pm ON pm.entity_id=p.id
         LEFT JOIN entity_metadata m ON m.entity_id=e.id
         WHERE p.parent_id=$1 AND p.available",
    )
    .bind(series)
    .fetch_all(&mut **tx)
    .await?;
    let named: BTreeSet<Uuid> = stated.bindings.iter().map(|b| b.entity_id).collect();
    let by_id: BTreeSet<Uuid> = stated
        .bindings
        .iter()
        .map(|b| b.local_id)
        .chain(stated.released.iter().copied())
        .collect();
    let titles: Vec<String> = episodes.iter().map(|e| spelled(&e.title)).collect();
    for (episode, title) in episodes.iter().zip(&titles) {
        if let Some(tvdb) = &episode.stated {
            proof
                .files
                .insert(episode.id, (episode.title.clone(), tvdb.clone()));
        }
        let by_title = records.get(title).filter(|_| !generic(title));
        for (&record, (name, tvdb)) in &proof.records {
            if episode.stated.as_ref() == Some(tvdb)
                || by_title.is_some_and(|found| found.contains(&record))
                || (episode.current == Some(record)
                    && !generic(title)
                    && agree(&episode.title, name))
            {
                proof.claims.entry(record).or_default().insert(episode.id);
            }
        }
    }
    for binding in &stated.bindings {
        proof
            .claims
            .entry(binding.entity_id)
            .or_default()
            .insert(binding.local_id);
    }
    let mut moves = BTreeMap::<Uuid, (Uuid, &str)>::new();
    let mut wrong = BTreeSet::new();
    for (episode, title) in episodes.iter().zip(&titles) {
        if !(episode.free && episode.automatic)
            || by_id.contains(&episode.id)
            || generic(title)
            || spelled(&episode.shown) == *title
        {
            continue;
        }
        // A file with an ID takes part only when its record is wrong for both.
        if episode.stated.is_some()
            && !episode
                .current
                .is_some_and(|record| proof.contradicts(episode.id, record))
        {
            continue;
        }
        if episode
            .current
            .is_some_and(|record| proof.refuses(episode.id, record))
        {
            wrong.insert(episode.id);
        }
        let Some((Some(target), None)) = records.get(title).map(|found| {
            let mut found = found.iter().copied();
            (found.next(), found.next())
        }) else {
            continue;
        };
        // A neighbour with another number of the same title shows that the
        // files count the parts in their own way.
        let counted_otherwise = part(title).is_some_and(|(base, number)| {
            titles
                .iter()
                .filter_map(|other| part(other))
                .any(|(other, n)| other == base && n != number)
        });
        if episode.current == Some(target) || named.contains(&target) || counted_otherwise {
            continue;
        }
        moves.insert(episode.id, (target, &episode.title));
    }
    // Two files with one title do not say which of them it is.
    let mut uses = BTreeMap::<Uuid, usize>::new();
    for (target, _) in moves.values() {
        *uses.entry(*target).or_default() += 1;
    }
    moves.retain(|_, (target, _)| uses[target] == 1);
    let holders: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT m.entity_id,m.provider_entity_key FROM entity_metadata m
         CROSS JOIN LATERAL (SELECT FROM entities e WHERE e.id=m.entity_id AND e.available
             AND e.library_id=(SELECT library_id FROM entities WHERE id=$1) OFFSET 0) e
         WHERE m.provider_entity_key=ANY($2)",
    )
    .bind(series)
    .bind(moves.values().map(|m| m.0).collect::<Vec<_>>())
    .fetch_all(&mut **tx)
    .await?;
    loop {
        let stays: Vec<Uuid> = moves
            .iter()
            .filter(|(id, (target, _))| {
                holders.iter().any(|(holder, held)| {
                    held == target
                        && holder != *id
                        && !moves.contains_key(holder)
                        && !by_id.contains(holder)
                        && !wrong.contains(holder)
                })
            })
            .map(|(id, _)| *id)
            .collect();
        if stays.is_empty() {
            break;
        }
        for id in stays {
            moves.remove(&id);
        }
    }
    stated
        .released
        .extend(wrong.into_iter().filter(|id| !moves.contains_key(id)));
    stated.bindings.extend(
        moves
            .into_iter()
            .map(|(local_id, (entity_id, title))| Binding {
                local_id,
                title: title.to_owned(),
                entity_id,
                language: language.to_owned(),
                confirms_artist: false,
                preview: Vec::new(),
            }),
    );
    stated.proof = proof;
    Ok(())
}
