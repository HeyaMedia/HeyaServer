//! Songs in one folder with the same album title and album artist are one
//! album, even when their dates differ. Release IDs that differ do not part
//! them either, when they are of one year and no two songs of different
//! titles claim one disc and track.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::Result;
use sqlx::PgConnection;
use uuid::Uuid;

use super::super::{Kind, deferred, inventory::facts, parse, parse::Entry, sidecar::Ids};
use super::owners::Owners;

const RELEASE_IDS: [&str; 4] = [
    "musicbrainz_release_group",
    "musicbrainz_album",
    "itunes_album",
    "deezer_album",
];

/// The year and release IDs that the songs of a joined album share.
#[derive(Clone)]
pub(super) struct Shared {
    pub year: Option<i32>,
    pub ids: Ids,
    /// The catalog key of the album that songs of the folder already have.
    pub top: Option<String>,
    /// The spelling of the album artist and title that keys the album.
    pub artist: Option<String>,
    pub album: Option<String>,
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
    // One name written with other apostrophes, quotes, hyphens or spaces is
    // one name. A name of signs only is compared as written.
    let fold = |name: &str| {
        let folded = crate::metadata::name_key(name);
        if folded.is_empty() {
            name.trim().to_lowercase()
        } else {
            folded
        }
    };
    let artist = fold(entry.creator.as_deref()?);
    let album = fold(entry.album.as_deref()?);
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

/// Whether songs can be one album: of one year, and no two of different titles
/// at one disc and track.
fn one_album(files: &[(Uuid, Entry)]) -> bool {
    let mut places = HashMap::new();
    files.iter().all(|(_, entry)| {
        let title: String = entry
            .title
            .to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect();
        entry.year == files[0].1.year
            && entry.track.is_none_or(|track| {
                let place = (entry.disc.unwrap_or(1), track);
                *places.entry(place).or_insert_with(|| title.clone()) == title
            })
    })
}

/// The release IDs that most songs carry. A release is taken only from the
/// songs of the chosen release group, or of none.
fn shared_ids(files: &[(Uuid, Entry)]) -> Ids {
    let mut ids = Ids::new();
    for key in RELEASE_IDS {
        let mut counts = BTreeMap::<&String, usize>::new();
        for (_, entry) in files {
            let group = entry.ids.get(RELEASE_IDS[0]);
            if (group.is_none() || ids.get(RELEASE_IDS[0]).is_none_or(|id| Some(id) == group))
                && let Some(value) = entry.ids.get(key)
            {
                *counts.entry(value).or_default() += 1;
            }
        }
        if let Some((value, _)) = counts
            .into_iter()
            .max_by_key(|&(value, count)| (count, std::cmp::Reverse(value)))
        {
            ids.insert(key.to_owned(), value.clone());
        }
    }
    ids
}

/// The spelling that most songs have, and whether there is more than one.
fn spelling<'a>(names: impl Iterator<Item = Option<&'a str>>) -> (Option<String>, bool) {
    let mut counts = BTreeMap::<String, (usize, &str)>::new();
    for name in names.flatten().map(str::trim) {
        counts.entry(name.to_lowercase()).or_insert((0, name)).0 += 1;
    }
    let most = counts
        .iter()
        .max_by_key(|&(key, &(count, _))| (count, std::cmp::Reverse(key)))
        .map(|(_, &(_, name))| name.to_owned());
    (most, counts.len() > 1)
}

pub(super) async fn join(
    conn: &mut PgConnection,
    library_id: Uuid,
    entries: &[(Uuid, Option<&Entry>)],
    owners: &Owners,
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
    // Albums that take their artist from the folder. Their songs can be in
    // several albums today and must move together.
    let mut owned = BTreeSet::new();
    for &(id, entry) in entries {
        if let (Some((root, path)), Some(entry)) = (paths.get(&id), entry)
            && let Some(group) = group(*root, path, entry)
        {
            if owners.decides(*root, path, entry).is_some() {
                owned.insert(group.clone());
            }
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
    for (root, id, path, mut entry) in saved(conn, others).await? {
        owners.apply(root, &path, &mut entry);
        if let Some(group) = group(root, &path, &entry)
            && let Some(album) = albums.get_mut(&group)
        {
            added.insert(id);
            album.push((id, entry));
        }
    }

    let mut existing: HashMap<Uuid, String> = sqlx::query_as(
        "SELECT x.file_id,a.entity_key FROM entity_files x
         JOIN entities t ON t.id=x.entity_id AND t.kind='track'
         JOIN entities a ON a.id=t.parent_id AND a.kind='album'
         WHERE x.file_id=ANY($1)",
    )
    .bind(added.iter().copied().collect::<Vec<_>>())
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();

    // An album that was joined from several folders holds songs of each.
    // Reading a folder again leaves them there while the album title agrees.
    let marked: HashMap<Uuid, (String, String)> = sqlx::query_as::<_, (Uuid, String, String)>(
        "SELECT x.file_id,a.entity_key,a.title FROM entity_files x
         JOIN entities t ON t.id=x.entity_id AND t.kind='track'
         JOIN entities a ON a.id=t.parent_id AND a.kind='album'
         JOIN entity_fields d ON d.field_type='detail' AND d.entity_id=a.id AND d.key='joined_folders' AND d.ordinal=0
         WHERE x.file_id=ANY($1)",
    )
    .bind(&incoming)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|(file, key, title)| (file, (key, crate::metadata::name_key(&title))))
    .collect();
    for (id, entry) in albums.values().flatten() {
        if let Some((key, title)) = marked.get(id)
            && entry
                .album
                .as_deref()
                .map(crate::metadata::name_key)
                .as_ref()
                == Some(title)
        {
            existing.insert(*id, key.clone());
        }
    }

    let mut joined = Joined::default();
    for (group, files) in albums {
        // The album that most songs of the folder are in.
        let mut counts = BTreeMap::<&String, usize>::new();
        for key in files.iter().filter_map(|(id, _)| existing.get(id)) {
            *counts.entry(key).or_default() += 1;
        }
        let top = counts
            .into_iter()
            .max_by_key(|&(key, count)| (count, std::cmp::Reverse(key)))
            .map(|(key, _)| key.clone());
        let conflict = RELEASE_IDS.iter().any(|&key| {
            let mut values = files.iter().filter_map(|(_, entry)| entry.ids.get(key));
            values
                .next()
                .is_some_and(|first| values.any(|v| !v.eq_ignore_ascii_case(first)))
        });
        // The parts of the catalog key. An album that has one key today keeps it.
        let keys: BTreeSet<_> = files
            .iter()
            .map(|(_, entry)| {
                let id = ["musicbrainz_release_group", "itunes_album", "deezer_album"]
                    .iter()
                    .find_map(|&key| Some((key, entry.ids.get(key)?)));
                (id, id.is_none().then_some(entry.year))
            })
            .collect();
        // Release IDs that differ are two albums only with a second sign: two
        // years, or two songs that claim one place.
        let apart = conflict && !one_album(&files);
        let (artist, artists) = spelling(files.iter().map(|(_, entry)| entry.creator.as_deref()));
        let (album, titles) = spelling(files.iter().map(|(_, entry)| entry.album.as_deref()));
        let several = keys.len() > 1 || artists || titles || owned.contains(&group);
        if apart || (!several && top.is_none()) {
            continue;
        }
        let ids = shared_ids(&files);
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
        let shared = Shared {
            year,
            ids,
            top,
            artist,
            album,
        };
        // Songs of one key need no publishing together. Only the new ones are
        // told where their album is.
        if !several {
            for (id, _) in files.iter().filter(|(id, _)| !added.contains(id)) {
                joined.shared.insert(*id, shared.clone());
            }
            continue;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_written_otherwise_are_one_name() {
        let key = |artist: &str, album: &str| {
            let entry = Entry {
                title: "Song".into(),
                creator: Some(artist.into()),
                album: Some(album.into()),
                ..Default::default()
            };
            group(Uuid::nil(), "folder/song.flac", &entry)
        };
        assert_eq!(
            key("blink\u{2010}182", "blink-182"),
            key("blink-182", "blink\u{2010}182")
        );
        assert_eq!(
            key("Guns N\u{2019} Roses", "G N\u{2019} R  Lies"),
            key("Guns N' Roses", "G N' R Lies")
        );
        assert_eq!(
            key("Richard \u{201c}Groove\u{201d} Holmes", "Welcome Home!"),
            key("Richard \"Groove\" Holmes", "Welcome  Home!")
        );
        // A name of signs only stays as written.
        assert_ne!(key("Ed", "+"), key("Ed", "\u{f7}"));
    }
}
