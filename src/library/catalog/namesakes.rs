//! Artists that share one name. The album artist IDs in the tags tell them
//! apart.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::Result;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    albums::{self, Joined},
    plan::{artist_key, mbid_key},
};

/// MusicBrainz's placeholder artist for compilations.
const VARIOUS: Uuid = Uuid::from_u128(0x89ad4ac3_39f7_470e_963a_56509c546377);

/// What a file of a shared name says about its artist.
#[derive(Clone, Copy)]
pub(super) struct Namesake {
    /// The ID of the artist that takes this file. None when no ID leads.
    pub id: Option<Uuid>,
    /// Its album names another artist than the one that keeps the name.
    pub split: bool,
}

/// Look at every name in `names` whose files carry more than one album artist
/// ID. The ID on most albums keeps the name, if it has at least twice the
/// albums of the next one. An album that names only another ID goes to its own
/// artist, unless only its album artist tag says so. The files of an album
/// that changes artist join `joined`, so that it moves in one piece. The result
/// does not depend on the order in which files are published.
pub(super) async fn load(
    conn: &mut PgConnection,
    library_id: Uuid,
    names: &[String],
    incoming: &BTreeSet<Uuid>,
    joined: &mut Joined,
) -> Result<HashMap<Uuid, Namesake>> {
    let mut found = HashMap::new();
    let shared: Vec<String> = sqlx::query_scalar(
        "SELECT lower(btrim(n.value)) FROM library_files f
         JOIN library_files_details i ON i.file_id=f.id
           AND i.key='probe_music_tag_musicbrainz_albumartistid'
         JOIN library_files_details n ON n.file_id=f.id
           AND n.key='probe_music_tag_albumartist' AND n.ordinal=0
         WHERE f.library_id=$1 AND f.class='primary' AND f.status<>'missing'
           AND lower(btrim(n.value))=ANY($2) AND lower(btrim(n.value))<>'various artists'
         GROUP BY 1 HAVING count(DISTINCT lower(btrim(i.value)))>1",
    )
    .bind(library_id)
    .bind(names)
    .fetch_all(&mut *conn)
    .await?;
    if shared.is_empty() {
        return Ok(found);
    }
    type Row = (
        Uuid,
        Uuid,
        String,
        String,
        String,
        Vec<String>,
        Vec<String>,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT f.id,f.library_path_id,f.path,lower(btrim(n.value)),
             coalesce((SELECT lower(btrim(a.value)) FROM library_files_details a
                 WHERE a.file_id=f.id AND a.key='probe_music_tag_album' AND a.ordinal=0),
                 regexp_replace(f.path,'/[^/]*$','')),
             ARRAY(SELECT DISTINCT lower(btrim(i.value)) FROM library_files_details i
                 WHERE i.file_id=f.id AND i.key='probe_music_tag_musicbrainz_albumartistid'),
             ARRAY(SELECT DISTINCT lower(btrim(i.value)) FROM library_files_details i
                 JOIN library_files_details t ON t.file_id=i.file_id
                   AND t.key='probe_music_tag_artist' AND lower(btrim(t.value))=lower(btrim(n.value))
                 WHERE i.file_id=f.id AND i.key='probe_music_tag_musicbrainz_artistid'),
             (SELECT ar.entity_key FROM entity_files ef
                 JOIN entities t ON t.id=ef.entity_id JOIN entities a ON a.id=t.parent_id
                 JOIN entities ar ON ar.id=a.parent_id
                 WHERE ef.file_id=f.id AND t.kind='track' LIMIT 1)
         FROM library_files f JOIN library_files_details n ON n.file_id=f.id
           AND n.key='probe_music_tag_albumartist' AND n.ordinal=0
         WHERE f.library_id=$1 AND f.class='primary' AND f.status<>'missing'
           AND lower(btrim(n.value))=ANY($2)",
    )
    .bind(library_id)
    .bind(&shared)
    .fetch_all(&mut *conn)
    .await?;

    #[derive(Default)]
    struct Album {
        ids: BTreeSet<Uuid>,
        /// The track artist IDs of files whose track artist has this name.
        performers: BTreeSet<Uuid>,
        files: Vec<(Uuid, Uuid, String)>,
        artists: BTreeSet<String>,
    }
    let mut artists: BTreeMap<String, BTreeMap<String, Album>> = BTreeMap::new();
    for (file, root, path, name, title, ids, performers, artist) in rows {
        let album = artists.entry(name).or_default().entry(title).or_default();
        // A file that lists several IDs credits several artists.
        if let [id] = ids.as_slice()
            && let Some(id) = crate::metadata::tag_mbid(id)
            && id != VARIOUS
        {
            album.ids.insert(id);
        }
        album.performers.extend(
            performers
                .iter()
                .filter_map(|id| crate::metadata::tag_mbid(id)),
        );
        album.artists.extend(artist);
        album.files.push((file, root, path));
    }

    let mut siblings = Vec::new();
    for (name, albums) in artists {
        let mut votes: BTreeMap<Uuid, usize> = BTreeMap::new();
        for id in albums.values().flat_map(|album| &album.ids) {
            *votes.entry(*id).or_default() += 1;
        }
        if votes.len() < 2 {
            continue;
        }
        let mut ranked: Vec<_> = votes.into_iter().collect();
        ranked.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
        let main = (ranked[0].1 >= 2 * ranked[1].1).then_some(ranked[0].0);
        let performed: BTreeSet<Uuid> = albums
            .values()
            .flat_map(|album| album.performers.iter().copied())
            .collect();
        // Where the albums of this name can be now.
        let apart: BTreeSet<String> = ranked.iter().map(|(id, _)| mbid_key(&name, *id)).collect();
        let together = artist_key(&name);
        for album in albums.into_values() {
            let other = match (main, album.ids.first()) {
                (Some(main), Some(&id)) if album.ids.len() == 1 && id != main => {
                    // Its own track artist tags say the main artist, and no
                    // file gives the other ID to this name as track artist.
                    let mistagged = album.performers.contains(&main) && !performed.contains(&id);
                    (!mistagged).then_some(id)
                }
                _ => None,
            };
            let namesake = Namesake {
                id: other.or(main),
                split: other.is_some(),
            };
            found.extend(album.files.iter().map(|file| (file.0, namesake)));
            let expected = other.map_or_else(|| together.clone(), |id| mbid_key(&name, id));
            let moves = album
                .artists
                .iter()
                .any(|key| *key != expected && (*key == together || apart.contains(key)));
            if namesake.split || moves {
                joined
                    .groups
                    .push(album.files.iter().map(|file| file.0).collect());
                siblings.extend(
                    album
                        .files
                        .into_iter()
                        .filter(|file| !incoming.contains(&file.0)),
                );
            }
        }
    }
    if !siblings.is_empty() {
        let ids: Vec<Uuid> = siblings.iter().map(|file| file.0).collect();
        let ready: BTreeSet<Uuid> = sqlx::query_scalar(
            "SELECT id FROM library_files WHERE id=ANY($1) AND status='ok'
               AND NOT inspection_pending AND NOT rescan_needed",
        )
        .bind(ids)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect();
        siblings.retain(|file| ready.contains(&file.0));
        for (_, id, _, entry) in albums::saved(conn, siblings).await? {
            joined.siblings.push((id, entry));
        }
    }
    Ok(found)
}
