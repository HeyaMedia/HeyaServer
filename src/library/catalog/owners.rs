//! The album artist of songs whose files name none.
//!
//! The credit of one song is no album artist: "Band" and "Band, Writer" would
//! be two albums. The artist folder names the owner, but only together with the
//! tags. A folder can be a label, a place for downloads or a shortened name.
//! So a song in that folder must be credited to exactly its name, and a song of
//! the album must be led by it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Result;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::super::parse::{Entry, folders};
use super::{albums, joint};

/// The songs of one folder with one album title.
type Place = (Uuid, String, String);

#[derive(Default)]
pub(super) struct Owners {
    names: HashMap<Place, String>,
    /// Songs of those albums that are published elsewhere today.
    moving: Vec<Uuid>,
}

#[derive(sqlx::FromRow)]
struct Song {
    id: Uuid,
    root: Uuid,
    path: String,
    credit: Option<String>,
    owner: Option<String>,
    album: Option<String>,
    /// The album that it is in today, and the artist of that album.
    held: Option<Uuid>,
    held_by: Option<String>,
}

struct Group {
    place: Place,
    name: String,
    songs: Vec<Song>,
}

impl Group {
    fn cut(&self) -> bool {
        let held: BTreeSet<_> = self.songs.iter().filter_map(|song| song.held).collect();
        held.len() > 1
            || self.songs.iter().any(|song| {
                song.held_by
                    .as_deref()
                    .is_some_and(|artist| joint::alike(artist) != joint::alike(&self.name))
            })
    }
}

fn fold(title: &str) -> String {
    title.trim().to_lowercase()
}

/// Whether these credits of one album make `name` its artist. One joint credit
/// is a good album artist by itself, unless it only lists names: a comma can
/// stand before writers too.
fn owns(name: &str, credits: &BTreeSet<&str>, split: impl Fn(&str) -> bool) -> bool {
    let mut led = credits.iter().filter(|credit| joint::leads(credit, name));
    match credits.len() {
        0 => false,
        1 => led.next().is_some_and(|credit| {
            joint::pieces(credit)
                .first()
                .is_some_and(|part| part.join == ", ")
                && !split(credit)
        }),
        _ => led.next().is_some(),
    }
}

/// The albums in these artist folders that belong to the name of the folder.
async fn groups(
    conn: &mut PgConnection,
    library: Uuid,
    dirs: &BTreeSet<(Uuid, String)>,
    incoming: &HashMap<Uuid, &Entry>,
) -> Result<Vec<Group>> {
    let (roots, folders_in): (Vec<Uuid>, Vec<String>) = dirs.iter().cloned().unzip();
    // `0` follows `/`, so the range holds what lies below the folder.
    let songs: Vec<Song> = sqlx::query_as(
        "SELECT f.id,f.library_path_id AS root,f.path,
                (SELECT btrim(d.value) FROM library_files_details d WHERE d.file_id=f.id
                 AND d.key='probe_music_tag_artist' ORDER BY d.ordinal LIMIT 1) AS credit,
                (SELECT nullif(btrim(d.value),'') FROM library_files_details d WHERE d.file_id=f.id
                 AND d.key='probe_music_tag_albumartist' ORDER BY d.ordinal LIMIT 1) AS owner,
                (SELECT btrim(d.value) FROM library_files_details d WHERE d.file_id=f.id
                 AND d.key='probe_music_tag_album' ORDER BY d.ordinal LIMIT 1) AS album,
                h.id AS held,h.artist AS held_by
         FROM unnest($2::uuid[],$3::text[]) AS w(root,dir)
         JOIN library_files f ON f.library_path_id=w.root
           AND f.path>w.dir||'/' AND f.path<w.dir||'0'
         LEFT JOIN LATERAL (
             SELECT a.id,p.title AS artist FROM entity_files x
             JOIN entities t ON t.id=x.entity_id AND t.kind='track'
             JOIN entities a ON a.id=t.parent_id
             LEFT JOIN entities p ON p.id=a.parent_id
             WHERE x.file_id=f.id LIMIT 1) h ON true
         WHERE f.library_id=$1 AND f.class='primary' AND f.status='ok'
         ORDER BY f.library_path_id,f.path",
    )
    .bind(library)
    .bind(roots)
    .bind(folders_in)
    .fetch_all(&mut *conn)
    .await?;
    let mut exact = HashSet::new();
    let mut found: BTreeMap<Place, (String, String, Vec<Song>)> = BTreeMap::new();
    let mut seen = HashSet::new();
    for mut song in songs {
        if !seen.insert(song.id) {
            continue;
        }
        if let Some(entry) = incoming.get(&song.id) {
            // The tags of this scan can be newer than the saved ones.
            song.credit.clone_from(&entry.artist);
            song.album.clone_from(&entry.album);
            song.owner = entry.creator.clone().filter(|_| !entry.owner_guessed);
        }
        let Some(place) = folders(&song.path) else {
            continue;
        };
        for name in [&song.credit, &song.owner].into_iter().flatten() {
            exact.insert((song.root, place.artist.clone(), joint::alike(name)));
        }
        let title = song.album.as_deref().map(fold).unwrap_or_default();
        if song.owner.is_some() || song.credit.is_none() || title.is_empty() {
            continue;
        }
        found
            .entry((song.root, place.album, title))
            .or_insert_with(|| (place.artist, place.name, Vec::new()))
            .2
            .push(song);
    }
    let credits: BTreeSet<String> = found
        .values()
        .flat_map(|(_, _, songs)| songs)
        .filter_map(|song| song.credit.as_deref())
        .map(fold)
        .collect();
    let splits = joint::load(conn, library, &credits).await?;
    Ok(found
        .into_iter()
        .filter(|((root, ..), (dir, name, songs))| {
            let credits = songs.iter().filter_map(|song| song.credit.as_deref());
            exact.contains(&(*root, dir.clone(), joint::alike(name)))
                && owns(name, &credits.collect(), |credit| {
                    splits
                        .get(&fold(credit))
                        .is_some_and(|parts| parts.len() > 1)
                })
        })
        .map(|(place, (_, name, songs))| Group { place, name, songs })
        .collect())
}

/// Settle the album artist of new songs without one. Other songs of the same
/// artist folder can be the proof, or can need it now.
pub(super) async fn settle(
    conn: &mut PgConnection,
    library: Uuid,
    entries: &[(Uuid, Option<&Entry>)],
) -> Result<Owners> {
    let incoming: HashMap<Uuid, &Entry> = entries
        .iter()
        .filter_map(|&(id, entry)| Some((id, entry?)))
        .collect();
    let guessed: Vec<Uuid> = incoming
        .iter()
        .filter(|(_, entry)| entry.owner_guessed)
        .map(|(id, _)| *id)
        .collect();
    let mut owners = Owners::default();
    if guessed.is_empty() {
        return Ok(owners);
    }
    let paths: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT library_path_id,path FROM library_files WHERE library_id=$1 AND id=ANY($2)",
    )
    .bind(library)
    .bind(guessed)
    .fetch_all(&mut *conn)
    .await?;
    let mut dirs: BTreeMap<(Uuid, String), String> = paths
        .into_iter()
        .filter_map(|(root, path)| {
            let place = folders(&path)?;
            Some(((root, place.artist), joint::alike(&place.name)))
        })
        .collect();
    // A name without a song of its own proves nothing. Ask that first, because
    // a folder such as "Albums" can hold the whole library.
    let mut known: HashSet<String> = incoming
        .values()
        .flat_map(|entry| [&entry.artist, &entry.creator])
        .flatten()
        .map(|name| joint::alike(name))
        .collect();
    let spelled: Vec<String> = dirs
        .values()
        .flat_map(|name| [name.clone(), name.replace(" and ", " & ")])
        .collect();
    let titles: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT lower(btrim(title)) FROM entities
         WHERE library_id=$1 AND kind='artist' AND lower(btrim(title))=ANY($2)",
    )
    .bind(library)
    .bind(spelled)
    .fetch_all(&mut *conn)
    .await?;
    known.extend(titles.iter().map(|title| joint::alike(title)));
    dirs.retain(|_, name| known.contains(name));
    let dirs = dirs.into_keys().collect();
    for group in groups(conn, library, &dirs, &incoming).await? {
        if group.cut() {
            let songs = group.songs.iter().map(|song| song.id);
            owners
                .moving
                .extend(songs.filter(|id| !incoming.contains_key(id)));
        }
        owners.names.insert(group.place, group.name);
    }
    Ok(owners)
}

impl Owners {
    /// The songs whose album artist the folder names, and those that move with
    /// them.
    pub(super) async fn entries(
        &self,
        conn: &mut PgConnection,
        given: &[(Uuid, Option<&Entry>)],
    ) -> Result<Vec<(Uuid, Entry)>> {
        if self.names.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<Uuid> = given
            .iter()
            .filter(|(_, entry)| entry.is_some_and(|entry| entry.owner_guessed))
            .map(|(id, _)| *id)
            .chain(self.moving.iter().copied())
            .collect();
        let files: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
            "SELECT id,library_path_id,path FROM library_files
             WHERE id=ANY($1) AND class='primary' AND status<>'missing'",
        )
        .bind(ids)
        .fetch_all(&mut *conn)
        .await?;
        let given: HashMap<Uuid, &Entry> = given
            .iter()
            .filter_map(|&(id, entry)| Some((id, entry?)))
            .collect();
        let (new, moving): (Vec<_>, Vec<_>) = files
            .into_iter()
            .partition(|file| given.contains_key(&file.0));
        let new = new
            .into_iter()
            .map(|(id, root, path)| (root, id, path, given[&id].clone()));
        Ok(new
            .chain(albums::saved(conn, moving).await?)
            .filter(|(root, _, path, entry)| self.decides(*root, path, entry).is_some())
            .map(|(root, id, path, mut entry)| {
                self.apply(root, &path, &mut entry);
                (id, entry)
            })
            .collect())
    }

    /// Whether the folder decides about this song.
    pub(super) fn decides(&self, root: Uuid, path: &str, entry: &Entry) -> Option<&String> {
        if self.names.is_empty() || !entry.owner_guessed {
            return None;
        }
        let title = fold(entry.album.as_deref()?);
        self.names.get(&(root, folders(path)?.album, title))
    }

    pub(super) fn apply(&self, root: Uuid, path: &str, entry: &mut Entry) {
        let Some(name) = self.decides(root, path, entry) else {
            return;
        };
        // An ID of the song's artist is no ID of the album's.
        if entry
            .artist
            .as_deref()
            .is_none_or(|credit| joint::alike(credit) != joint::alike(name))
        {
            entry.ids.remove("musicbrainz_artist");
            entry.ids.remove("itunes_artist");
        }
        entry.creator = Some(name.clone());
    }
}

/// List the albums that belong to their artist folder and stand elsewhere, or
/// were cut up. With `apply` their songs move, with plays, ratings and lists.
pub(crate) async fn mend(pool: &PgPool, apply: bool) -> Result<()> {
    let libraries: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id,name FROM libraries WHERE kind='music' AND removed_at IS NULL ORDER BY name",
    )
    .fetch_all(pool)
    .await?;
    for (library, name) in libraries {
        let mut conn = pool.acquire().await?;
        let paths: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT f.library_path_id,f.path FROM library_files f
             WHERE f.library_id=$1 AND f.class='primary' AND f.status='ok'
               AND EXISTS (SELECT FROM library_files_details d
                   WHERE d.file_id=f.id AND d.key='probe_music_tag_artist')
               AND NOT EXISTS (SELECT FROM library_files_details d WHERE d.file_id=f.id
                   AND d.key='probe_music_tag_albumartist' AND btrim(d.value)<>'')",
        )
        .bind(library)
        .fetch_all(&mut *conn)
        .await?;
        let dirs = paths
            .iter()
            .filter_map(|(root, path)| Some((*root, folders(path)?.artist)))
            .collect();
        let found = groups(&mut conn, library, &dirs, &HashMap::new()).await?;
        let (kept, moving): (Vec<_>, Vec<_>) = found.into_iter().partition(|group| !group.cut());
        println!(
            "{name}: {} songs without an album artist, {} albums belong to their folder, {} change",
            paths.len(),
            kept.len() + moving.len(),
            moving.len()
        );
        for group in moving {
            let held: BTreeSet<_> = group.songs.iter().filter_map(|s| s.held).collect();
            let artists: BTreeSet<_> = group
                .songs
                .iter()
                .filter_map(|s| s.held_by.as_deref())
                .collect();
            println!(
                "{}\t{} songs\t{} albums of {}\t-> {}",
                group.place.1,
                group.songs.len(),
                held.len(),
                artists.into_iter().collect::<Vec<_>>().join(" | "),
                group.name
            );
            if apply {
                let files = group
                    .songs
                    .into_iter()
                    .map(|song| (song.id, song.root, song.path))
                    .collect();
                let entries: Vec<_> = albums::saved(&mut conn, files)
                    .await?
                    .into_iter()
                    .map(|(_, id, _, entry)| (id, Some(entry)))
                    .collect();
                super::republish(&mut conn, library, &entries).await?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_owns_an_album_that_its_name_leads() {
        let owned = |name: &str, credits: &[&str]| {
            owns(name, &credits.iter().copied().collect(), |credit| {
                credit == "North, South"
            })
        };
        assert!(owned("North", &["North", "North, A. Writer", "Sisters"]));
        assert!(owned("North", &["North & Guest", "North feat. Other"]));
        assert!(owned("North", &["North, A. Writer"]));
        assert!(!owned("North", &["North, South"]));
        // One joint credit is the album artist already.
        assert!(!owned("North", &["North & South"]));
        assert!(!owned("North", &["North"]));
        // A name that only begins alike, and a true compilation.
        assert!(!owned("North", &["Northern", "North Star, X"]));
        assert!(!owned("Hits", &["One", "Two", "Three"]));
    }
}
