//! Artists that share one name. The album artist IDs in the tags tell them
//! apart.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Result;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    albums::{self, Joined},
    plan::{Layout, Plan, artist_key, mbid_key},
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

/// IDs that files give to a name although they are of another artist: an
/// entry of the name has rejected them, and no entry of the name holds them.
/// `metadata::wrong_artists` and the album credits record the rejections.
async fn disregarded(
    conn: &mut PgConnection,
    library_id: Uuid,
    names: &[String],
) -> sqlx::Result<HashSet<(String, Uuid)>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT lower(btrim(e.title)),r.value FROM entities e
         JOIN entity_fields r ON r.field_type='detail' AND r.entity_id=e.id AND r.key='musicbrainz_rejected'
         WHERE e.library_id=$1 AND e.kind='artist' AND lower(btrim(e.title))=ANY($2)
           AND NOT EXISTS (SELECT FROM entities o
               JOIN entity_fields h ON h.field_type='detail' AND h.entity_id=o.id AND h.key='musicbrainz'
                 AND lower(h.value)=r.value
               WHERE o.library_id=$1 AND o.kind='artist'
                 AND lower(btrim(o.title))=lower(btrim(e.title)))",
    )
    .bind(library_id)
    .bind(names)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(name, id)| Some((name, crate::metadata::tag_mbid(&id)?)))
        .collect())
}

/// Take the disregarded IDs off the planned artists, so that a scan does not
/// bring them back.
pub(super) async fn disregard(
    conn: &mut PgConnection,
    library_id: Uuid,
    plan: &mut Plan,
) -> Result<()> {
    let tagged = |item: &super::plan::Item| {
        let id = item.details.get("musicbrainz")?;
        Some((
            item.title.trim().to_lowercase(),
            crate::metadata::tag_mbid(id)?,
        ))
    };
    let names: Vec<String> = plan
        .0
        .values()
        .filter(|item| item.layout == Layout::Artist)
        .filter_map(|item| Some(tagged(item)?.0))
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    let wrong = disregarded(conn, library_id, &names).await?;
    for item in plan.0.values_mut() {
        if item.layout == Layout::Artist && tagged(item).is_some_and(|id| wrong.contains(&id)) {
            item.details.remove("musicbrainz");
        }
    }
    Ok(())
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
         JOIN file_details i ON i.file_id=f.id
           AND i.key='probe_music_tag_musicbrainz_albumartistid'
         JOIN file_details n ON n.file_id=f.id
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
    let wrong = disregarded(conn, library_id, &shared).await?;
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
             coalesce((SELECT lower(btrim(a.value)) FROM file_details a
                 WHERE a.file_id=f.id AND a.key='probe_music_tag_album' AND a.ordinal=0),
                 regexp_replace(f.path,'/[^/]*$','')),
             ARRAY(SELECT DISTINCT lower(btrim(i.value)) FROM file_details i
                 WHERE i.file_id=f.id AND i.key='probe_music_tag_musicbrainz_albumartistid'),
             ARRAY(SELECT DISTINCT lower(btrim(i.value)) FROM file_details i
                 JOIN file_details t ON t.file_id=i.file_id
                   AND t.key='probe_music_tag_artist' AND lower(btrim(t.value))=lower(btrim(n.value))
                 WHERE i.file_id=f.id AND i.key='probe_music_tag_musicbrainz_artistid'),
             (SELECT ar.entity_key FROM entity_files ef
                 JOIN entities t ON t.id=ef.entity_id JOIN entities a ON a.id=t.parent_id
                 JOIN entities ar ON ar.id=a.parent_id
                 WHERE ef.file_id=f.id AND t.kind='track' LIMIT 1)
         FROM library_files f JOIN file_details n ON n.file_id=f.id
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
        let own = |id: &String| {
            crate::metadata::tag_mbid(id).filter(|id| !wrong.contains(&(name.clone(), *id)))
        };
        let album_id = match ids.as_slice() {
            // A file that lists several IDs credits several artists.
            [id] => own(id).filter(|id| *id != VARIOUS),
            _ => None,
        };
        let performers: Vec<Uuid> = performers.iter().filter_map(own).collect();
        let album = artists.entry(name).or_default().entry(title).or_default();
        album.ids.extend(album_id);
        album.performers.extend(performers);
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

/// The album detail that names, by MusicBrainz ID, the artist of a shared
/// name that the album belongs to. `metadata::wrong_artists` records it.
pub(super) const MOVED: &str = "namesake_artist";

/// Songs that were planned under the artist of their name and now have
/// another: the planned keys and the key of the artist they leave.
pub(super) type Left = Vec<(Vec<String>, String)>;

/// Plan each album that was moved to another artist of its name under that
/// artist. The files can still name the first one. A choice that an
/// administrator made for a file wins.
pub(super) async fn apart(
    conn: &mut PgConnection,
    library_id: Uuid,
    plan: &mut Plan,
    assigned: &BTreeSet<Uuid>,
) -> Result<Left> {
    let albums: Vec<(String, String, BTreeSet<Uuid>)> = plan
        .0
        .iter()
        .filter(|(_, item)| item.layout == Layout::Album && item.sources.is_disjoint(assigned))
        .filter_map(|(key, item)| {
            let artist = plan.0.get(item.parent.as_ref()?)?;
            Some((key.clone(), artist.title.clone(), item.sources.clone()))
        })
        .collect();
    let mut left = Left::new();
    if albums.is_empty() {
        return Ok(left);
    }
    let keys: Vec<&str> = albums.iter().map(|album| album.0.as_str()).collect();
    let files: Vec<Uuid> = albums.iter().flat_map(|album| album.2.clone()).collect();
    // By its key, or by the album that already holds one of its files.
    let moved: Vec<(Option<String>, Option<Uuid>, String)> = sqlx::query_as(
        "SELECT e.entity_key,NULL::uuid,d.value FROM entities e
         JOIN entity_fields d ON d.field_type='detail' AND d.entity_id=e.id AND d.key=$4
         WHERE e.library_id=$1 AND e.kind='album' AND e.entity_key=ANY($2)
         UNION ALL
         SELECT NULL,x.file_id,d.value FROM entity_files x
         JOIN entities t ON t.id=x.entity_id AND t.kind='track' AND t.library_id=$1
         JOIN entity_fields d ON d.field_type='detail' AND d.entity_id=t.parent_id AND d.key=$4
         WHERE x.file_id=ANY($3)",
    )
    .bind(library_id)
    .bind(&keys)
    .bind(&files)
    .bind(MOVED)
    .fetch_all(&mut *conn)
    .await?;
    if moved.is_empty() {
        return Ok(left);
    }
    for (album, name, sources) in albums {
        let Some(mbid) = moved
            .iter()
            .find(|(key, file, _)| {
                key.as_ref() == Some(&album) || file.is_some_and(|file| sources.contains(&file))
            })
            .and_then(|row| crate::metadata::tag_mbid(&row.2))
        else {
            continue;
        };
        // The artist that already has the ID, whatever its name.
        let known: Option<(String, String)> = sqlx::query_as(
            "SELECT e.entity_key,e.title FROM entities e
             JOIN entity_fields d ON d.field_type='detail' AND d.entity_id=e.id AND d.key='musicbrainz'
               AND lower(d.value)=$2
             WHERE e.library_id=$1 AND e.kind='artist'
             ORDER BY e.available DESC,e.id LIMIT 1",
        )
        .bind(library_id)
        .bind(mbid.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        let (key, title) = known.unwrap_or_else(|| (mbid_key(&name, mbid), name));
        left.extend(plan.move_album(&album, &key, &title, mbid));
    }
    Ok(left)
}

/// Point the credits of the moved songs at their new artist. The tags that
/// gave the first one are wrong for these songs.
pub(super) async fn follow(
    conn: &mut PgConnection,
    library_id: Uuid,
    ids: &HashMap<String, Uuid>,
    left: &Left,
) -> Result<()> {
    for (songs, old) in left {
        let tracks: Vec<Uuid> = songs
            .iter()
            .filter_map(|key| ids.get(key))
            .copied()
            .collect();
        sqlx::query(
            "WITH old AS (
                 SELECT id,lower(btrim(title)) AS name FROM entities
                 WHERE library_id=$1 AND entity_key=$2 AND kind='artist'
             ), dropped AS (
                 DELETE FROM item_credits c USING old
                 WHERE c.credit_type='artist' AND c.entity_id=ANY($3) AND c.artist_id=old.id
             )
             UPDATE music_contributors c SET artist_id=a.primary_artist_id,musicbrainz_key=NULL
             FROM old,entities t JOIN entity_specs a ON a.kind='album' AND a.id=t.parent_id
             WHERE t.id=ANY($3) AND c.entity_id=t.id AND a.primary_artist_id<>old.id
               AND (c.artist_id=old.id
                    OR c.source='local' AND c.role='performer' AND lower(btrim(c.name))=old.name)
               AND (c.artist_id,c.musicbrainz_key) IS DISTINCT FROM (a.primary_artist_id,NULL)",
        )
        .bind(library_id)
        .bind(old)
        .bind(&tracks)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}
