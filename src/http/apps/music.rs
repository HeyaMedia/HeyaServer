//! Songs, albums and artists for the APIs that apps of other servers use. Each
//! API writes them in its own form.

use std::collections::HashMap;

use sqlx::PgPool;
use uuid::Uuid;

use crate::rights::Rights;

/// Which file stands for a song that has several.
macro_rules! best_file {
    () => {
        "f.size_bytes DESC,f.id"
    };
}
pub(in crate::http) use best_file;

#[derive(sqlx::FromRow)]
pub(in crate::http) struct Song {
    pub(in crate::http) id: Uuid,
    pub(in crate::http) title: String,
    pub(in crate::http) sort_title: String,
    pub(in crate::http) duration_ms: Option<i64>,
    pub(in crate::http) added_at: crate::Timestamp,
    pub(in crate::http) album_id: Uuid,
    pub(in crate::http) album: String,
    pub(in crate::http) year: Option<i32>,
    pub(in crate::http) artist_id: Uuid,
    pub(in crate::http) artist: String,
    pub(in crate::http) disc_number: Option<i32>,
    pub(in crate::http) track_number: Option<i32>,
    pub(in crate::http) path: String,
    pub(in crate::http) size_bytes: i64,
    pub(in crate::http) container: Option<String>,
    pub(in crate::http) file_ms: Option<i64>,
    pub(in crate::http) channels: Option<i32>,
    pub(in crate::http) bitrate_bps: Option<i64>,
    pub(in crate::http) track_gain_db: Option<f32>,
    pub(in crate::http) album_gain_db: Option<f32>,
    pub(in crate::http) play_count: Option<i32>,
    pub(in crate::http) last_played_at: Option<crate::Timestamp>,
    /// The artists of the song. Those of its album when no others are known.
    #[sqlx(skip)]
    pub(in crate::http) artists: Vec<(Uuid, String)>,
    #[sqlx(skip)]
    pub(in crate::http) details: Details,
    /// When the account loved it.
    #[sqlx(skip)]
    pub(in crate::http) loved: Option<crate::Timestamp>,
}

/// Genres and the MusicBrainz ID of each item.
#[derive(Default)]
pub(in crate::http) struct Details {
    pub(in crate::http) genres: Vec<String>,
    pub(in crate::http) musicbrainz: Option<String>,
}

async fn details(pool: &PgPool, ids: &[Uuid]) -> sqlx::Result<HashMap<Uuid, Details>> {
    let rows: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT entity_id,key,value FROM entities_details
         WHERE entity_id=ANY($1) AND key IN ('genre','musicbrainz') ORDER BY entity_id,key,ordinal",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let mut found: HashMap<Uuid, Details> = HashMap::new();
    for (id, key, value) in rows {
        let entry = found.entry(id).or_default();
        if key == "genre" {
            entry.genres.push(value);
        } else if entry.musicbrainz.is_none() {
            entry.musicbrainz = Some(value);
        }
    }
    Ok(found)
}

/// The artists of songs that are not only by the artist of their album.
async fn performers(
    pool: &PgPool,
    rights: &Rights,
    ids: &[Uuid],
) -> sqlx::Result<HashMap<Uuid, Vec<(Uuid, String)>>> {
    let rows: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT c.entity_id,a.id,a.display_title FROM music_credits c
         JOIN entities a ON a.id=c.artist_id AND a.available AND a.library_id=ANY($2)
         WHERE c.entity_id=ANY($1) AND c.role='performer'
         ORDER BY c.entity_id,a.sort_title,a.id",
    )
    .bind(ids)
    .bind(&rights.libraries)
    .fetch_all(pool)
    .await?;
    let mut found: HashMap<Uuid, Vec<(Uuid, String)>> = HashMap::new();
    for (song, artist, name) in rows {
        found.entry(song).or_default().push((artist, name));
    }
    Ok(found)
}

/// When the account loved each of these.
async fn loved(
    pool: &PgPool,
    rights: &Rights,
    ids: &[Uuid],
) -> sqlx::Result<HashMap<Uuid, crate::Timestamp>> {
    let rows: Vec<(Uuid, crate::Timestamp)> = sqlx::query_as(
        "SELECT i.entity_id,coalesce(uuid_extract_timestamp(i.id),l.updated_at)
         FROM lists l JOIN list_items i ON i.list_id=l.id
         WHERE l.account_id=$1 AND l.type='loved' AND i.entity_id=ANY($2)",
    )
    .bind(rights.account)
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// The songs with these IDs that the account can open, in the same order.
pub(in crate::http) async fn songs(
    pool: &PgPool,
    rights: &Rights,
    ids: &[Uuid],
) -> sqlx::Result<Vec<Song>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, Song>(concat!(
        "SELECT e.id,e.display_title AS title,e.sort_title,e.duration_ms,e.added_at,
            b.id AS album_id,b.display_title AS album,
            coalesce(EXTRACT(year FROM b.release_date)::integer,b.year,e.year) AS year,
            a.id AS artist_id,a.display_title AS artist,t.disc_number,t.track_number,
            f.path,f.size_bytes,f.container,f.duration_ms AS file_ms,
            s.channels,s.bitrate_bps,s.track_gain_db,s.album_gain_db,p.play_count,p.last_played_at
         FROM unnest($1::uuid[]) WITH ORDINALITY w(id,place) JOIN entities e ON e.id=w.id
         JOIN libraries l ON l.id=e.library_id AND l.kind::text='music'
         JOIN entities b ON b.id=e.parent_id JOIN entities a ON a.id=b.parent_id
         LEFT JOIN music_tracks t ON t.id=e.id
         JOIN LATERAL (SELECT f.* FROM entity_files m JOIN library_files f ON f.id=m.file_id
             WHERE m.entity_id=e.id AND f.class='primary' AND f.status='ok'
             ORDER BY ",
        best_file!(),
        " LIMIT 1) f ON true
         LEFT JOIN LATERAL (SELECT s.* FROM file_streams s WHERE s.file_id=f.id AND s.kind='audio'
             ORDER BY s.is_default DESC,s.stream_index LIMIT 1) s ON true
         LEFT JOIN entity_progress p ON p.entity_id=e.id AND p.account_id=$3
         WHERE e.kind='track' AND e.available AND e.library_id=ANY($2) ORDER BY w.place"
    ))
    .bind(ids)
    .bind(&rights.libraries)
    .bind(rights.account)
    .fetch_all(pool);
    let (mut rows, mut details, mut performers, loved) = tokio::try_join!(
        rows,
        details(pool, ids),
        performers(pool, rights, ids),
        loved(pool, rights, ids)
    )?;
    for song in &mut rows {
        song.details = details.remove(&song.id).unwrap_or_default();
        song.artists = performers
            .remove(&song.id)
            .unwrap_or_else(|| vec![(song.artist_id, song.artist.clone())]);
        song.loved = loved.get(&song.id).copied();
    }
    Ok(rows)
}

#[derive(sqlx::FromRow)]
pub(in crate::http) struct Album {
    pub(in crate::http) id: Uuid,
    pub(in crate::http) title: String,
    pub(in crate::http) sort_title: String,
    pub(in crate::http) added_at: crate::Timestamp,
    pub(in crate::http) year: Option<i32>,
    pub(in crate::http) artist_id: Uuid,
    pub(in crate::http) artist: String,
    pub(in crate::http) release_type: Option<String>,
    pub(in crate::http) songs: i64,
    pub(in crate::http) duration_ms: i64,
    pub(in crate::http) plays: i64,
    pub(in crate::http) last_played_at: Option<crate::Timestamp>,
    #[sqlx(skip)]
    pub(in crate::http) details: Details,
    /// When the account loved it.
    #[sqlx(skip)]
    pub(in crate::http) loved: Option<crate::Timestamp>,
}

/// The albums with these IDs that the account can open, in the same order.
pub(in crate::http) async fn albums(
    pool: &PgPool,
    rights: &Rights,
    ids: &[Uuid],
) -> sqlx::Result<Vec<Album>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, Album>(
        "SELECT e.id,e.display_title AS title,e.sort_title,e.added_at,
            coalesce(EXTRACT(year FROM e.release_date)::integer,e.year) AS year,
            a.id AS artist_id,a.display_title AS artist,m.release_type,
            t.songs,t.duration_ms,t.plays,t.last_played_at
         FROM unnest($1::uuid[]) WITH ORDINALITY w(id,place) JOIN entities e ON e.id=w.id
         JOIN libraries l ON l.id=e.library_id AND l.kind::text='music'
         JOIN entities a ON a.id=e.parent_id JOIN music_albums m ON m.id=e.id
         CROSS JOIN LATERAL (SELECT count(*) AS songs,
                 coalesce(sum(t.duration_ms),0)::bigint AS duration_ms,
                 coalesce(sum(p.play_count),0)::bigint AS plays,max(p.last_played_at) AS last_played_at
             FROM entities t LEFT JOIN entity_progress p ON p.entity_id=t.id AND p.account_id=$3
             WHERE t.parent_id=e.id AND t.kind='track' AND t.available) t
         WHERE e.kind='album' AND e.available AND e.library_id=ANY($2) ORDER BY w.place",
    )
    .bind(ids)
    .bind(&rights.libraries)
    .bind(rights.account)
    .fetch_all(pool);
    let (mut rows, mut details, loved) =
        tokio::try_join!(rows, details(pool, ids), loved(pool, rights, ids))?;
    for album in &mut rows {
        album.details = details.remove(&album.id).unwrap_or_default();
        album.loved = loved.get(&album.id).copied();
    }
    Ok(rows)
}

/// An artist in a list, and how many albums it has.
#[derive(sqlx::FromRow)]
pub(in crate::http) struct Artist {
    pub(in crate::http) id: Uuid,
    pub(in crate::http) name: String,
    pub(in crate::http) sort_title: String,
    pub(in crate::http) albums: i64,
    #[sqlx(default)]
    pub(in crate::http) starred: Option<crate::Timestamp>,
}

/// The artists with these IDs that the account can open, in the same order.
pub(in crate::http) async fn artists(
    pool: &PgPool,
    rights: &Rights,
    ids: &[Uuid],
) -> sqlx::Result<Vec<Artist>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as(
        "SELECT e.id,e.display_title AS name,e.sort_title,
            (SELECT count(*) FROM entities b
             WHERE b.parent_id=e.id AND b.kind='album' AND b.available) AS albums,
            (SELECT coalesce(uuid_extract_timestamp(i.id),s.updated_at)
             FROM list_items i JOIN lists s ON s.id=i.list_id
             WHERE i.entity_id=e.id AND s.account_id=$3 AND s.type='loved' LIMIT 1) AS starred
         FROM unnest($1::uuid[]) WITH ORDINALITY w(id,place) JOIN entities e ON e.id=w.id
         JOIN libraries l ON l.id=e.library_id AND l.kind::text='music'
         WHERE e.kind='artist' AND e.available AND e.library_id=ANY($2) ORDER BY w.place",
    )
    .bind(ids)
    .bind(&rights.libraries)
    .bind(rights.account)
    .fetch_all(pool)
    .await
}

/// The albums of an artist. One who only appears on albums of others has those.
pub(in crate::http) async fn albums_of(
    pool: &PgPool,
    rights: &Rights,
    artist: Uuid,
) -> sqlx::Result<Vec<Uuid>> {
    let own: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM entities WHERE parent_id=$1 AND kind='album' AND available
         ORDER BY coalesce(EXTRACT(year FROM release_date)::integer,year) NULLS LAST,sort_title,id",
    )
    .bind(artist)
    .fetch_all(pool)
    .await?;
    if !own.is_empty() {
        return Ok(own);
    }
    sqlx::query_scalar(
        "SELECT b.id FROM entities b WHERE b.id IN (
             SELECT coalesce(t.parent_id,t.id) FROM music_credits c JOIN entities t ON t.id=c.entity_id
             WHERE c.artist_id=$1 AND t.available AND t.library_id=ANY($2) AND t.kind='track')
           AND b.available AND b.kind='album' ORDER BY b.sort_title,b.id",
    )
    .bind(artist)
    .bind(&rights.libraries)
    .fetch_all(pool)
    .await
}

/// The songs of an album, in its order.
pub(in crate::http) async fn songs_of(pool: &PgPool, album: Uuid) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT e.id FROM entities e LEFT JOIN music_tracks t ON t.id=e.id
         WHERE e.parent_id=$1 AND e.kind='track' AND e.available
         ORDER BY t.disc_number,t.track_number NULLS LAST,e.sort_title,e.id",
    )
    .bind(album)
    .fetch_all(pool)
    .await
}

/// The files of a song, the one that Heya names in lists first.
pub(in crate::http) async fn files_of(
    pool: &PgPool,
    rights: &Rights,
    song: Uuid,
) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(concat!(
        "SELECT f.id FROM entities e JOIN libraries l ON l.id=e.library_id AND l.kind::text='music'
         JOIN entity_files m ON m.entity_id=e.id JOIN library_files f ON f.id=m.file_id
         WHERE e.id=$1 AND e.kind='track' AND e.available AND e.library_id=ANY($2)
           AND f.class='primary' AND f.status='ok'
         ORDER BY ",
        best_file!()
    ))
    .bind(song)
    .bind(&rights.libraries)
    .fetch_all(pool)
    .await
}
