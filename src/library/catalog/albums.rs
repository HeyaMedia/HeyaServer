//! Songs in one folder with the same album title and album artist are one
//! album, even when their dates differ.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::Result;
use sqlx::PgConnection;
use uuid::Uuid;

use super::super::{Kind, deferred, inventory::facts, parse, parse::Entry, sidecar::Ids};

const RELEASE_IDS: [&str; 3] = [
    "musicbrainz_release_group",
    "musicbrainz_album",
    "itunes_album",
];

/// The year and release IDs that the songs of a joined album share.
#[derive(Clone)]
pub(super) struct Shared {
    pub year: Option<i32>,
    pub ids: Ids,
}

#[derive(Default)]
pub(super) struct Joined {
    /// The files of each joined album, which must be published together.
    pub groups: Vec<Vec<Uuid>>,
    pub shared: HashMap<Uuid, Shared>,
    /// Files of those albums that the caller did not pass in.
    pub siblings: Vec<(Uuid, Entry)>,
}

type Group = (Uuid, String, String, String);

fn group(root: Uuid, path: &str, entry: &Entry) -> Option<Group> {
    let folder = path.rsplit_once('/')?.0;
    let artist = entry.creator.as_deref()?.trim().to_lowercase();
    let album = entry.album.as_deref()?.trim().to_lowercase();
    (!artist.is_empty() && !album.is_empty()).then(|| (root, folder.to_owned(), artist, album))
}

/// Read `(file, root, path)` rows again from their saved facts. The result
/// holds `(root, file, path, entry)`.
pub(super) async fn saved(
    conn: &mut PgConnection,
    files: Vec<(Uuid, Uuid, String)>,
) -> Result<Vec<(Uuid, Uuid, String, Entry)>> {
    let mut read = Vec::new();
    if files.is_empty() {
        return Ok(read);
    }
    let ids: Vec<Uuid> = files.iter().map(|file| file.0).collect();
    let mut facts = facts::load(conn, &ids).await?;
    let mut by_root: BTreeMap<Uuid, Vec<(Uuid, String)>> = BTreeMap::new();
    for (id, root, path) in files {
        by_root.entry(root).or_default().push((id, path));
    }
    for (root, files) in by_root {
        let ids: Vec<Uuid> = files.iter().map(|file| file.0).collect();
        let hints = deferred::sidecars(conn, &ids).await?;
        for (id, path) in files {
            let probe = facts.remove(&id).map(|facts| facts.probe);
            if let (Some(entry), _) = parse::identify(Kind::Music, &path, &hints, probe.as_ref()) {
                read.push((root, id, path, entry));
            }
        }
    }
    Ok(read)
}

pub(super) async fn join(
    conn: &mut PgConnection,
    library_id: Uuid,
    entries: &[(Uuid, Option<&Entry>)],
) -> Result<Joined> {
    let incoming: Vec<Uuid> = entries.iter().map(|(id, _)| *id).collect();
    let paths: HashMap<Uuid, (Uuid, String)> = sqlx::query_as::<_, (Uuid, Uuid, String)>(
        "SELECT f.id,f.library_path_id,f.path FROM library_files f
         WHERE f.library_id=$1 AND f.id=ANY($2) AND f.class='primary' AND f.status<>'missing'",
    )
    .bind(library_id)
    .bind(&incoming)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|(id, root, path)| (id, (root, path)))
    .collect();
    let mut albums: BTreeMap<Group, Vec<(Uuid, Entry)>> = BTreeMap::new();
    for &(id, entry) in entries {
        if let (Some((root, path)), Some(entry)) = (paths.get(&id), entry)
            && let Some(group) = group(*root, path, entry)
        {
            albums.entry(group).or_default().push((id, entry.clone()));
        }
    }
    if albums.is_empty() {
        return Ok(Joined::default());
    }

    // The other files of these folders, from their saved facts.
    let (roots, folders): (Vec<Uuid>, Vec<String>) = albums
        .keys()
        .map(|(root, folder, ..)| (*root, folder.clone()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .unzip();
    let others: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT f.id,f.library_path_id,f.path FROM library_files f
         JOIN unnest($2::uuid[],$3::text[]) d(root,folder) ON f.library_path_id=d.root
           AND regexp_replace(f.path,'/[^/]*$','')=d.folder
         WHERE f.library_id=$1 AND NOT f.id=ANY($4) AND f.class='primary' AND f.status='ok'
           AND NOT f.inspection_pending AND NOT f.rescan_needed
         ORDER BY f.library_path_id,f.path",
    )
    .bind(library_id)
    .bind(roots)
    .bind(folders)
    .bind(&incoming)
    .fetch_all(&mut *conn)
    .await?;
    let mut added = BTreeSet::new();
    for (root, id, path, entry) in saved(conn, others).await? {
        if let Some(group) = group(root, &path, &entry)
            && let Some(album) = albums.get_mut(&group)
        {
            added.insert(id);
            album.push((id, entry));
        }
    }

    let mut joined = Joined::default();
    for files in albums.into_values() {
        let mut ids = Ids::new();
        let mut conflict = false;
        for (_, entry) in &files {
            for key in RELEASE_IDS {
                if let Some(value) = entry.ids.get(key) {
                    let shared = ids.entry(key.to_owned()).or_insert_with(|| value.clone());
                    conflict |= !shared.eq_ignore_ascii_case(value);
                }
            }
        }
        // The parts of the catalog key. An album that has one key today keeps it.
        let keys: BTreeSet<_> = files
            .iter()
            .map(|(_, entry)| {
                let id = entry
                    .ids
                    .get("musicbrainz_release_group")
                    .or_else(|| entry.ids.get("itunes_album"));
                (id, id.is_none().then_some(entry.year))
            })
            .collect();
        if conflict || keys.len() < 2 {
            continue;
        }
        let mut years = BTreeMap::<Option<i32>, usize>::new();
        for (_, entry) in &files {
            *years.entry(entry.year).or_default() += 1;
        }
        // The most common date, which can be none at all. A tie goes to the
        // earliest year.
        let year = years
            .iter()
            .max_by_key(|&(year, count)| (*count, year.is_some(), std::cmp::Reverse(*year)))
            .and_then(|(year, _)| *year);
        let shared = Shared { year, ids };
        joined
            .groups
            .push(files.iter().map(|(id, _)| *id).collect());
        for (id, entry) in files {
            joined.shared.insert(id, shared.clone());
            if added.contains(&id) {
                joined.siblings.push((id, entry));
            }
        }
    }
    Ok(joined)
}
