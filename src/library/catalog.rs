//! Publish parsed inventory facts as the library's local catalog.

mod aired;
mod albums;
mod artist_join;
mod credit_names;
mod joint;
mod namesakes;
mod order;
mod owners;
mod performers;
mod plan;
mod project;
mod song_join;
mod spellings;
mod store;
pub use store::date_titles;

pub use aired::{UNMATCHED, retry as retry_aired};
pub use artist_join::run as join_artist_entries;
pub use credit_names::{run as tidy_credit_names, tidy as tidy_credits};
pub use joint::{Credited, alike, arrange, credited_songs, is_joint, pieces};
pub use order::{absolute_only, place_episodes};
pub use owners::mend as mend_album_artists;
pub use performers::{Artists, Performed, Performer, perform};
pub use plan::{artist_key, namesake_key};
pub use project::tidy_artists;
pub use song_join::run as join_songs;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Result, ensure};
use sqlx::{Acquire, PgConnection};
use uuid::Uuid;

use crate::keys::{Key, ParsedValue, Scope};

use super::{Kind, inventory, parse::Entry};
use plan::Plan;

const BATCH_SIZE: usize = 500;

/// Which planned items get a metadata lookup.
#[derive(Clone, Copy, PartialEq)]
enum Enrich {
    Off,
    On,
    /// Only items without one. A split moves matched albums and songs, which
    /// keep their records.
    New,
}

type SourceSet = BTreeSet<Uuid>;

#[derive(sqlx::FromRow)]
struct Previous {
    file_id: Uuid,
    id: Uuid,
    kind: String,
    number: Option<i32>,
}

async fn metadata_enabled(conn: &mut PgConnection, library_id: Uuid) -> Result<bool> {
    let value: Option<String> = sqlx::query_scalar(
        "SELECT value FROM libraries_config
         WHERE library_id=$1 AND library_path_id IS NULL AND key='metadata_lookups'",
    )
    .bind(library_id)
    .fetch_optional(conn)
    .await?;
    let key = Key::lookup(Scope::Library, "metadata_lookups")?;
    Ok(matches!(
        key.parse(value.as_deref().unwrap_or("false"))?.parsed(),
        ParsedValue::Bool(true)
    ))
}

/// Apply changed inspections within the caller's inventory transaction. `None`
/// clears that file's links. Missing files keep their links so they can return
/// with their original progress and edition preferences.
pub async fn apply_entries(
    conn: &mut PgConnection,
    library_id: Uuid,
    entries: &[(Uuid, Option<Entry>)],
) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let mut tx = conn.begin().await?;
    let kind = super::lock_live(&mut tx, library_id).await?;
    let enrich = if metadata_enabled(&mut tx, library_id).await? {
        Enrich::On
    } else {
        Enrich::Off
    };
    let (placed, unmatched) = aired::place(&mut tx, library_id, entries).await?;
    let entries: BTreeMap<_, _> = entries
        .iter()
        .map(|(id, entry)| match placed.get(id) {
            Some(placed) => (*id, placed.as_ref()),
            None => (*id, entry.as_ref()),
        })
        .collect();
    let entries: Vec<_> = entries.into_iter().collect();
    publish(&mut tx, library_id, kind, &entries, enrich).await?;
    if !unmatched.is_empty() {
        sqlx::query("UPDATE library_files SET last_error=$2 WHERE id=ANY($1)")
            .bind(&unmatched)
            .bind(UNMATCHED)
            .execute(&mut *tx)
            .await?;
    }
    let files: Vec<_> = entries.iter().map(|(id, _)| *id).collect();
    super::assigned::clear_name_errors(&mut tx, &files).await?;
    tx.commit().await?;
    Ok(())
}

/// Move the albums and songs of one combined artist to the artists that its
/// name credits. The entries come from the saved file facts.
pub(super) async fn split_artist(
    conn: &mut PgConnection,
    library_id: Uuid,
    artist: Uuid,
    parts: &[Credited],
    entries: &[(Uuid, Option<Entry>)],
) -> Result<()> {
    let mut tx = conn.begin().await?;
    let kind = super::lock_live(&mut tx, library_id).await?;
    let enrich = if metadata_enabled(&mut tx, library_id).await? {
        Enrich::New
    } else {
        Enrich::Off
    };
    joint::record(&mut tx, artist, parts).await?;
    let entries: Vec<_> = entries
        .iter()
        .map(|(id, entry)| (*id, entry.as_ref()))
        .collect();
    publish(&mut tx, library_id, kind, &entries, enrich).await?;
    tx.commit().await?;
    Ok(())
}

/// Record another split of a credit on the songs that show it, and publish them.
pub(super) async fn split_again(
    conn: &mut PgConnection,
    library_id: Uuid,
    songs: &[Uuid],
    parts: &[Credited],
    entries: &[(Uuid, Option<Entry>)],
) -> Result<()> {
    let mut tx = conn.begin().await?;
    joint::replace(&mut tx, songs, parts).await?;
    republish(&mut tx, library_id, entries).await?;
    tx.commit().await?;
    Ok(())
}

/// Publish the files of albums that move to another artist, from their saved
/// facts.
pub(super) async fn republish(
    conn: &mut PgConnection,
    library_id: Uuid,
    entries: &[(Uuid, Option<Entry>)],
) -> Result<()> {
    let mut tx = conn.begin().await?;
    let kind = super::lock_live(&mut tx, library_id).await?;
    let enrich = if metadata_enabled(&mut tx, library_id).await? {
        Enrich::New
    } else {
        Enrich::Off
    };
    let entries: Vec<_> = entries
        .iter()
        .map(|(id, entry)| (*id, entry.as_ref()))
        .collect();
    publish(&mut tx, library_id, kind, &entries, enrich).await?;
    tx.commit().await?;
    Ok(())
}

/// The key of the series that the entry of a video file belongs to.
pub(super) fn series_key(kind: Kind, entry: &Entry) -> String {
    plan::series_key(matches!(kind, Kind::Anime), entry)
}

/// Publish in batches. The files of a joined folder album stay in one batch,
/// so that its songs keep their IDs when they move.
async fn publish(
    conn: &mut PgConnection,
    library_id: Uuid,
    kind: Kind,
    entries: &[(Uuid, Option<&Entry>)],
    enrich: Enrich,
) -> Result<()> {
    let mut joined = albums::Joined::default();
    let mut namesakes = HashMap::new();
    let settled;
    let mut entries: BTreeMap<Uuid, Option<&Entry>> = entries.iter().copied().collect();
    if matches!(kind, Kind::Music) {
        let given: Vec<_> = entries.iter().map(|(id, entry)| (*id, *entry)).collect();
        let owners = owners::settle(conn, library_id, &given).await?;
        settled = owners.entries(conn, &given).await?;
        entries.extend(settled.iter().map(|(id, entry)| (*id, Some(entry))));
        let entries: Vec<_> = entries.iter().map(|(id, entry)| (*id, *entry)).collect();
        joined = albums::join(conn, library_id, &entries, &owners).await?;
        let names: Vec<String> = entries
            .iter()
            .filter_map(|(_, entry)| entry.and_then(|entry| entry.creator.as_deref()))
            .map(|name| name.trim().to_lowercase())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let incoming = entries.iter().map(|(id, _)| *id).collect();
        namesakes = namesakes::load(conn, library_id, &names, &incoming, &mut joined).await?;
    }
    let mut pending = entries;
    for (id, entry) in &joined.siblings {
        pending.insert(*id, Some(entry));
    }
    let mut batches: Vec<Vec<(Uuid, Option<&Entry>)>> = vec![Vec::new()];
    for group in &joined.groups {
        let files: Vec<_> = group
            .iter()
            .filter_map(|id| pending.remove_entry(id))
            .collect();
        if batches
            .last()
            .is_some_and(|batch| batch.len() + files.len() > BATCH_SIZE)
        {
            batches.push(Vec::new());
        }
        if let Some(batch) = batches.last_mut() {
            batch.extend(files);
        }
    }
    let rest: Vec<_> = pending.into_iter().collect();
    batches.extend(rest.chunks(BATCH_SIZE).map(<[_]>::to_vec));
    for batch in batches.iter().filter(|batch| !batch.is_empty()) {
        let known = (&joined.shared, &namesakes);
        apply_batch(conn, library_id, kind, batch, known, enrich).await?;
    }
    Ok(())
}

async fn apply_batch(
    conn: &mut PgConnection,
    library_id: Uuid,
    kind: Kind,
    batch: &[(Uuid, Option<&Entry>)],
    (shared, namesakes): (
        &HashMap<Uuid, albums::Shared>,
        &HashMap<Uuid, namesakes::Namesake>,
    ),
    enrich: Enrich,
) -> Result<()> {
    let files: Vec<_> = batch.iter().map(|(id, _)| *id).collect();
    let paths: HashMap<_, _> = sqlx::query_as::<_, (Uuid, String, bool, bool)>(
        "SELECT f.id,f.path,f.class='primary',f.status<>'missing'
         FROM library_files f JOIN library_paths p ON p.id=f.library_path_id
         WHERE p.library_id=$1 AND f.id=ANY($2)",
    )
    .bind(library_id)
    .bind(&files)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|(id, path, primary, current)| (id, (path, primary, current)))
    .collect();
    ensure!(
        paths.len() == files.len(),
        "catalog inspection contains a file outside the library"
    );
    let files: Vec<_> = files.into_iter().filter(|id| paths[id].2).collect();
    if files.is_empty() {
        return Ok(());
    }

    let reading = matches!(kind, Kind::Books | Kind::Audiobooks);
    let book_facts = if reading {
        inventory::facts::load(conn, &files).await?
    } else {
        HashMap::new()
    };
    // A choice made by hand wins over what the name and tags say.
    let assigned = super::assigned::load(conn, &files).await?;
    let mut plan = Plan::default();
    if matches!(kind, Kind::Music) {
        let credits = batch
            .iter()
            .filter_map(|&(_, entry)| entry)
            .flat_map(|entry| [&entry.creator, &entry.artist])
            .flatten()
            .map(|name| name.trim().to_lowercase())
            .collect();
        plan.1 = joint::load(conn, library_id, &credits).await?;
        plan.5 = spellings::load(conn, library_id, batch).await?;
        plan.2.clone_from(shared);
        plan.2.retain(|id, _| !assigned.contains_key(id));
        plan.3.clone_from(namesakes);
        plan.3.retain(|id, _| !assigned.contains_key(id));
    }
    for &(id, entry) in batch {
        let (path, primary, current) = &paths[&id];
        if *primary
            && *current
            && let Some(entry) = assigned.get(&id).or(entry)
        {
            let probe = book_facts.get(&id).map(|facts| &facts.probe);
            plan.observe(kind, id, path, entry, probe);
        }
    }

    let left = if matches!(kind, Kind::Music) {
        namesakes::disregard(conn, library_id, &mut plan).await?;
        let chosen = assigned.keys().copied().collect();
        namesakes::apart(conn, library_id, &mut plan, &chosen).await?
    } else {
        Vec::new()
    };

    // A file of a song that was joined to another goes to the one that stayed.
    let joined = if matches!(kind, Kind::Music) {
        song_join::placed(conn, library_id, &mut plan).await?
    } else {
        Vec::new()
    };

    let previous: Vec<Previous> = sqlx::query_as(
        "WITH RECURSIVE lineage(file_id,id,parent_id,kind) AS (
             SELECT ef.file_id,e.id,e.parent_id,e.kind FROM entity_files ef
             JOIN entities e ON e.id=ef.entity_id
             WHERE ef.file_id=ANY($2) AND e.library_id=$1
             UNION ALL
             SELECT l.file_id,p.id,p.parent_id,p.kind FROM lineage l
             JOIN entities p ON p.id=l.parent_id
         )
         SELECT l.file_id,l.id,l.kind,coalesce(ep.episode_number,s.season_number) AS number
         FROM lineage l LEFT JOIN entity_specs ep ON ep.kind='episode' AND ep.id=l.id LEFT JOIN entity_specs s ON s.kind='season' AND s.id=l.id
         UNION
         SELECT l.file_id,c.artist_id,'artist',NULL::integer FROM lineage l
         JOIN item_credits c ON c.credit_type='artist' AND c.entity_id=l.id AND c.record IS NULL",
    )
    .bind(library_id)
    .bind(&files)
    .fetch_all(&mut *conn)
    .await?;
    // A combined artist must not pass its identity on to one of its parts.
    let combined = joint::combined(conn, library_id, &plan.1).await?;
    let kept: Vec<_> = previous
        .iter()
        .filter(|row| !combined.contains(&row.id))
        .collect();
    let ids = identities(conn, library_id, &files, &plan, &kept).await?;
    let affected: Vec<_> = previous
        .iter()
        .map(|row| row.id)
        .chain(ids.values().copied())
        .chain(joined.iter().map(|link| link.0))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let before = visible(conn, library_id, &affected).await?;
    // Artists of a shared name whose ID changes here need a new lookup.
    let claimed: Vec<(Uuid, Option<String>)> = plan
        .4
        .iter()
        .filter_map(|(key, claim)| Some((*ids.get(key)?, claim.map(|id| id.to_string()))))
        .collect();
    let mut reclaimed = BTreeSet::new();
    for (artist, claim) in claimed {
        let changed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM entities WHERE id=$1) AND (SELECT lower(value)
                 FROM entity_fields WHERE field_type='detail' AND entity_id=$1 AND key='musicbrainz' AND ordinal=0)
                 IS DISTINCT FROM $2
              AND NOT EXISTS (SELECT FROM entity_fields
                  WHERE field_type='detail' AND entity_id=$1 AND key='musicbrainz_rejected' AND value=$2)",
        )
        .bind(artist)
        .bind(&claim)
        .fetch_one(&mut *conn)
        .await?;
        if changed {
            reclaimed.insert(artist);
            sqlx::query(
                "DELETE FROM entity_fields
                 WHERE field_type='detail' AND entity_id=$1 AND key='musicbrainz' AND ordinal=0",
            )
            .bind(artist)
            .execute(&mut *conn)
            .await?;
        }
    }
    let entities_changed = store::publish(conn, library_id, &plan, &ids).await?;
    let links_changed =
        store::replace_links(conn, library_id, &files, &plan, &ids, &joined).await?;
    if matches!(kind, Kind::Music) {
        // Refresh alongside the artist links, even on a tag-only reprobe.
        sqlx::query(include_str!("catalog/music_tags.sql"))
            .bind(&affected)
            .execute(&mut *conn)
            .await?;
        joint::finish(conn, &plan, &ids, &combined).await?;
        namesakes::follow(conn, library_id, &ids, &left).await?;
        credit_names::tidy(conn, &affected, true).await?;
    }
    project::refresh(conn, library_id, &affected).await?;
    let after = visible(conn, library_id, &affected).await?;
    let events = changes(before, after, links_changed);
    crate::http::notify_catalog_batch(conn, library_id, events).await?;
    if enrich != Enrich::Off {
        // Existing items keep their lookups through a split, and so does an
        // artist that only a split credit names.
        let derived: Vec<Uuid> = plan
            .0
            .iter()
            .filter(|(_, item)| enrich == Enrich::New || item.derived)
            .map(|(key, _)| ids[key])
            .collect();
        let looked: BTreeSet<Uuid> =
            sqlx::query_scalar("SELECT entity_id FROM entity_metadata WHERE entity_id=ANY($1)")
                .bind(derived)
                .fetch_all(&mut *conn)
                .await?
                .into_iter()
                .collect();
        let requests = plan
            .0
            .iter()
            .filter(|(key, _)| !looked.contains(&ids[*key]) || reclaimed.contains(&ids[*key]))
            .filter_map(|(key, item)| Some((ids[key], item.discovery()?)))
            .collect::<Vec<_>>();
        if !requests.is_empty() {
            crate::metadata::enqueue_library(conn, requests).await?;
        }
        if enrich == Enrich::On && (entities_changed || links_changed) {
            let tracks: Vec<_> = plan
                .0
                .iter()
                .filter(|(_, item)| item.layout.kind() == "track")
                .map(|(key, _)| ids[key])
                .collect();
            if !tracks.is_empty() {
                crate::metadata::queue_store_tags(
                    conn,
                    Some(&tracks),
                    None,
                    2 * tracks.len() as i64,
                )
                .await?;
            }
            let scopes: Vec<Uuid> = sqlx::query_scalar(
                "SELECT id FROM entities WHERE id=ANY($1) AND available AND kind IN ('season','album')
                 UNION
                 SELECT s.id FROM entity_specs s WHERE s.kind='series' AND s.id=ANY($1) AND (s.episode_order='thexem'
                    OR EXISTS (SELECT FROM entities n LEFT JOIN entity_metadata m ON m.entity_id=n.id
                               WHERE n.parent_id=s.id AND n.available AND m.entity_id IS NULL))",
            )
            .bind(&affected)
            .fetch_all(&mut *conn)
            .await?;
            for batch in scopes.chunks(BATCH_SIZE) {
                crate::metadata::queue_hierarchy(conn, batch.to_vec()).await?;
            }
        }
    }
    Ok(())
}

// Bounded by the files and ancestor IDs of one publication batch.
async fn visible(conn: &mut PgConnection, library: Uuid, ids: &[Uuid]) -> sqlx::Result<Visible> {
    let rows = sqlx::query_as::<_, (Uuid, Option<Uuid>, String, crate::Timestamp)>(
        "SELECT id,parent_id,kind,changed_at FROM entities WHERE library_id=$1 AND id=ANY($2) AND available",
    )
    .bind(library)
    .bind(ids)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, parent_id, kind, stamp)| {
            (
                id,
                (
                    crate::http::CatalogEntity {
                        id,
                        parent_id,
                        kind,
                    },
                    stamp,
                ),
            )
        })
        .collect())
}

// A stable key wins. If the parsed identity changed, retain the previous ID
// only when the old and new items have exactly the same sources and there is
// a one-to-one match. Guard against moving part of a series or album when its
// other files are outside this batch.
async fn identities(
    conn: &mut PgConnection,
    library_id: Uuid,
    files: &[Uuid],
    plan: &Plan,
    previous: &[&Previous],
) -> Result<HashMap<String, Uuid>> {
    let keys: Vec<_> = plan.0.keys().cloned().collect();
    let mut ids: HashMap<_, _> = sqlx::query_as::<_, (String, Uuid)>(
        "SELECT entity_key,id FROM entities WHERE library_id=$1 AND entity_key=ANY($2)",
    )
    .bind(library_id)
    .bind(&keys)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let fixed: BTreeSet<_> = ids.values().copied().collect();
    let mut old = BTreeMap::new();
    for row in previous.iter().filter(|row| !fixed.contains(&row.id)) {
        old.entry(row.id)
            .or_insert_with(|| (row.kind.as_str(), row.number, SourceSet::new()))
            .2
            .insert(row.file_id);
    }
    type Match<'a> = (&'a str, Option<i32>, &'a SourceSet);
    let mut by_sources: BTreeMap<Match<'_>, Option<Uuid>> = BTreeMap::new();
    for (&id, (kind, number, sources)) in &old {
        by_sources
            .entry((*kind, *number, sources))
            .and_modify(|id| *id = None)
            .or_insert(Some(id));
    }
    let mut replacements = BTreeMap::new();
    for (key, item) in plan
        .0
        .iter()
        .filter(|(key, item)| !item.chosen && !ids.contains_key(*key))
    {
        let item_match = (
            item.layout.kind(),
            item.layout.hierarchy_number(),
            &item.sources,
        );
        if let Some(Some(id)) = by_sources.get(&item_match) {
            replacements
                .entry(*id)
                .and_modify(|key| *key = None)
                .or_insert(Some(key));
        }
    }
    let candidates: Vec<_> = replacements
        .iter()
        .filter_map(|(&id, key)| key.map(|_| id))
        .collect();
    if !candidates.is_empty() {
        let outside: Vec<Uuid> = sqlx::query_scalar(
            "WITH RECURSIVE descendants(root,id) AS (
                 SELECT id,id FROM unnest($1::uuid[]) AS u(id)
                 UNION ALL
                 SELECT d.root,e.id FROM descendants d JOIN entities e ON e.parent_id=d.id
             )
             SELECT DISTINCT d.root FROM descendants d
             JOIN entity_files ef ON ef.entity_id=d.id
             WHERE NOT ef.file_id=ANY($2)",
        )
        .bind(&candidates)
        .bind(files)
        .fetch_all(&mut *conn)
        .await?;
        let outside: BTreeSet<_> = outside.into_iter().collect();
        for (id, key) in replacements {
            if let Some(key) = key
                && !outside.contains(&id)
            {
                ids.insert(key.clone(), id);
            }
        }
    }
    // A better file in the place of an old one is the same film. Only a film
    // whose files are all gone gives its entry away, and only if it is the one
    // of its title and year. The scan marks old files as missing at its end;
    // until then they stand in scan_missing.
    let films: Vec<(String, String, i32)> = plan
        .0
        .iter()
        .filter(|(key, item)| {
            item.layout.kind() == "movie" && !item.chosen && !ids.contains_key(*key)
        })
        .filter_map(|(key, item)| Some((key.clone(), item.title.clone(), item.year?)))
        .collect();
    if !films.is_empty() {
        let replaced: Vec<(String, Uuid)> = sqlx::query_as(
            "WITH gone AS (
                 SELECT f.key,e.id,count(*) OVER (PARTITION BY f.key) AS choices,
                        count(*) OVER (PARTITION BY e.id) AS claims
                 FROM unnest($2::text[],$3::text[],$4::int[]) f(key,title,year)
                 JOIN entities e ON e.library_id=$1 AND e.kind='movie'
                   AND lower(e.title)=lower(f.title) AND e.year=f.year
                 WHERE EXISTS (SELECT FROM entity_files x WHERE x.entity_id=e.id)
                   AND NOT EXISTS (SELECT FROM entity_files x JOIN library_files l ON l.id=x.file_id
                       WHERE x.entity_id=e.id AND l.status<>'missing'
                         AND NOT EXISTS (SELECT FROM scan_missing m WHERE m.file_id=l.id))
             ) SELECT key,id FROM gone WHERE choices=1 AND claims=1",
        )
        .bind(library_id)
        .bind(films.iter().map(|f| f.0.as_str()).collect::<Vec<_>>())
        .bind(films.iter().map(|f| f.1.as_str()).collect::<Vec<_>>())
        .bind(films.iter().map(|f| f.2).collect::<Vec<_>>())
        .fetch_all(&mut *conn)
        .await?;
        let taken: BTreeSet<Uuid> = ids.values().copied().collect();
        ids.extend(replaced.into_iter().filter(|(_, id)| !taken.contains(id)));
    }
    for key in keys {
        ids.entry(key).or_insert_with(Uuid::now_v7);
    }
    Ok(ids)
}

/// The items that these files play, the items above them and the artists that
/// they credit: what can change when the files are retired. Ask before the links
/// of the files change.
pub async fn items_of(
    conn: &mut PgConnection,
    library_id: Uuid,
    files: &[Uuid],
) -> sqlx::Result<Vec<Uuid>> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_scalar(
        "WITH RECURSIVE lineage(id,parent_id) AS (
             SELECT e.id,e.parent_id FROM entity_files ef
             JOIN entities e ON e.id=ef.entity_id
             WHERE ef.file_id=ANY($2) AND e.library_id=$1
             UNION
             SELECT p.id,p.parent_id FROM lineage l JOIN entities p ON p.id=l.parent_id
         )
         SELECT id FROM lineage
         UNION
         SELECT c.artist_id FROM lineage l JOIN item_credits c ON c.credit_type='artist' AND c.entity_id=l.id",
    )
    .bind(library_id)
    .bind(files)
    .fetch_all(conn)
    .await
}

/// Refresh what these items show after an inventory marks their files missing
/// or changes their class without applying a new parsed entry. No other item of
/// the library is read or changed.
pub async fn reconcile_availability(
    conn: &mut PgConnection,
    library_id: Uuid,
    items: &[Uuid],
) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let mut tx = conn.begin().await?;
    super::lock_live(&mut tx, library_id).await?;
    let before = visible(&mut tx, library_id, items).await?;
    project::refresh(&mut tx, library_id, items).await?;
    let after = visible(&mut tx, library_id, items).await?;
    let events = changes(before, after, false);
    crate::http::notify_catalog_batch(&mut tx, library_id, events).await?;
    tx.commit().await?;
    Ok(())
}

type Visible = BTreeMap<Uuid, (crate::http::CatalogEntity, crate::Timestamp)>;
type Change = (
    Option<crate::http::CatalogEntity>,
    Option<crate::http::CatalogEntity>,
);

/// What a client is told: the items that left, changed or appeared.
fn changes(before: Visible, mut after: Visible, links_changed: bool) -> Vec<Change> {
    let mut events = Vec::new();
    for (id, (item, stamp)) in before {
        match after.remove(&id) {
            None => events.push((Some(item), None)),
            Some((current, updated))
                if links_changed || stamp != updated || item.parent_id != current.parent_id =>
            {
                events.push((Some(item), Some(current)));
            }
            _ => {}
        }
    }
    events.extend(after.into_values().map(|(item, _)| (None, Some(item))));
    events
}
