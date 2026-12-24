//! Songs, albums and artists as apps read them.

use std::collections::HashMap;

use sqlx::PgPool;
use uuid::Uuid;

use super::{answer::Node, session::Caller};
use crate::http::files;

/// Which file stands for a song that has several.
macro_rules! best_file {
    () => {
        "f.size_bytes DESC,f.id"
    };
}
pub(super) use best_file;

/// Seconds, rounded.
fn seconds(ms: i64) -> i64 {
    ms.saturating_add(500) / 1000
}

#[derive(sqlx::FromRow)]
struct Song {
    id: Uuid,
    title: String,
    sort_title: String,
    duration_ms: Option<i64>,
    added_at: crate::Timestamp,
    album_id: Uuid,
    album: String,
    year: Option<i32>,
    artist_id: Uuid,
    artist: String,
    disc_number: Option<i32>,
    track_number: Option<i32>,
    path: String,
    size_bytes: i64,
    container: Option<String>,
    file_ms: Option<i64>,
    channels: Option<i32>,
    bitrate_bps: Option<i64>,
    track_gain_db: Option<f32>,
    album_gain_db: Option<f32>,
    play_count: Option<i32>,
    last_played_at: Option<crate::Timestamp>,
}

/// Genres and the MusicBrainz ID of each item.
#[derive(Default)]
struct Details {
    genres: Vec<String>,
    musicbrainz: Option<String>,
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
    caller: &Caller,
    ids: &[Uuid],
) -> sqlx::Result<HashMap<Uuid, Vec<(Uuid, String)>>> {
    let rows: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT c.entity_id,a.id,a.display_title FROM music_credits c
         JOIN entities a ON a.id=c.artist_id AND a.available AND a.library_id=ANY($2)
         WHERE c.entity_id=ANY($1) AND c.role='performer'
         ORDER BY c.entity_id,a.sort_title,a.id",
    )
    .bind(ids)
    .bind(&caller.rights.libraries)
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
    caller: &Caller,
    ids: &[Uuid],
) -> sqlx::Result<HashMap<Uuid, crate::Timestamp>> {
    let rows: Vec<(Uuid, crate::Timestamp)> = sqlx::query_as(
        "SELECT i.entity_id,coalesce(uuid_extract_timestamp(i.id),l.updated_at)
         FROM lists l JOIN list_items i ON i.list_id=l.id
         WHERE l.account_id=$1 AND l.type='loved' AND i.entity_id=ANY($2)",
    )
    .bind(caller.rights.account)
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

impl Node {
    fn genres(self, genres: &[String]) -> Self {
        let entry = |name: &String| Node::new().set("name", name.as_str());
        self.maybe("genre", genres.first().map(String::as_str))
            .many("genres", genres.iter().map(entry).collect())
    }

    fn artists(self, name: &'static str, artists: &[(Uuid, String)]) -> Self {
        let entry = |(id, name): &(Uuid, String)| Node::new().set("id", *id).set("name", &**name);
        self.many(name, artists.iter().map(entry).collect())
    }
}

/// The songs with these IDs that the account can open, in the same order.
pub(super) async fn songs(pool: &PgPool, caller: &Caller, ids: &[Uuid]) -> sqlx::Result<Vec<Node>> {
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
    .bind(&caller.rights.libraries)
    .bind(caller.rights.account)
    .fetch_all(pool);
    let (rows, mut details, performers, loved) = tokio::try_join!(
        rows,
        details(pool, ids),
        performers(pool, caller, ids),
        loved(pool, caller, ids)
    )?;
    Ok(rows
        .into_iter()
        .map(|song| {
            let details = details.remove(&song.id).unwrap_or_default();
            let own = [(song.artist_id, song.artist.clone())];
            let artists = performers.get(&song.id).map_or(&own[..], Vec::as_slice);
            let starred = loved.get(&song.id).copied();
            song.node(&details, artists, &own).maybe("starred", starred)
        })
        .collect())
}

impl Song {
    fn node(
        self,
        details: &Details,
        artists: &[(Uuid, String)],
        album_artists: &[(Uuid, String)],
    ) -> Node {
        let suffix = suffix(&self.path);
        let ms = self.duration_ms.or(self.file_ms).filter(|ms| *ms > 0);
        let kbps = self
            .bitrate_bps
            .or_else(|| self.size_bytes.checked_mul(8_000)?.checked_div(ms?))
            .map(|bits| (bits + 500) / 1000);
        let names: Vec<&str> = artists.iter().map(|(_, name)| name.as_str()).collect();
        let names = names.join(", ");
        let gain = Node::new()
            .maybe("trackGain", self.track_gain_db.map(f64::from))
            .maybe("albumGain", self.album_gain_db.map(f64::from));
        Node::new()
            .set("id", self.id)
            .set("parent", self.album_id)
            .set("isDir", false)
            .set("path", self.shown_path(&suffix))
            .set("title", self.title)
            .set("album", self.album)
            .set("artist", names.as_str())
            .maybe("track", self.track_number)
            .maybe("year", self.year)
            .set("coverArt", self.album_id)
            .set("size", self.size_bytes)
            .set(
                "contentType",
                files::mime(&self.path, self.container.as_deref()),
            )
            .set("suffix", suffix)
            .maybe("duration", ms.map(seconds))
            .maybe("bitRate", kbps)
            .maybe("channelCount", self.channels)
            .set("isVideo", false)
            .set("playCount", self.play_count.unwrap_or_default())
            .maybe("played", self.last_played_at)
            .maybe("discNumber", self.disc_number)
            .set("created", self.added_at)
            .set("albumId", self.album_id)
            .maybe("artistId", artists.first().map(|(id, _)| *id))
            .set("type", "music")
            .set("mediaType", "song")
            .set("sortName", self.sort_title)
            .maybe("musicBrainzId", details.musicbrainz.as_deref())
            .genres(&details.genres)
            .set("displayArtist", names)
            .artists("artists", artists)
            .set("displayAlbumArtist", self.artist)
            .artists("albumArtists", album_artists)
            .one("replayGain", gain)
    }

    /// Apps name their own copy after this. It tells nothing about the folders
    /// of the server.
    fn shown_path(&self, suffix: &str) -> String {
        let clean = |text: &str| text.replace(['/', '\\'], "_");
        let number = self
            .track_number
            .map(|number| format!("{number:02} - "))
            .unwrap_or_default();
        let disc = self
            .disc_number
            .filter(|disc| *disc > 1)
            .map(|disc| format!("{disc}-"))
            .unwrap_or_default();
        format!(
            "{}/{}/{disc}{number}{}.{suffix}",
            clean(&self.artist),
            clean(&self.album),
            clean(&self.title)
        )
    }
}

fn suffix(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.')
        .map(|(_, suffix)| suffix.to_ascii_lowercase())
        .unwrap_or_default()
}

#[derive(sqlx::FromRow)]
struct Album {
    id: Uuid,
    title: String,
    sort_title: String,
    added_at: crate::Timestamp,
    year: Option<i32>,
    artist_id: Uuid,
    artist: String,
    release_type: Option<String>,
    songs: i64,
    duration_ms: i64,
    plays: i64,
    last_played_at: Option<crate::Timestamp>,
}

/// The albums with these IDs that the account can open, in the same order. Apps
/// that browse folders get each one as a folder.
pub(super) async fn albums(
    pool: &PgPool,
    caller: &Caller,
    ids: &[Uuid],
    tagged: bool,
) -> sqlx::Result<Vec<Node>> {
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
    .bind(&caller.rights.libraries)
    .bind(caller.rights.account)
    .fetch_all(pool);
    let (rows, details, loved) =
        tokio::try_join!(rows, details(pool, ids), loved(pool, caller, ids))?;
    let none = Details::default();
    Ok(rows
        .into_iter()
        .map(|album| {
            let details = details.get(&album.id).unwrap_or(&none);
            let starred = loved.get(&album.id).copied();
            album.node(details, tagged).maybe("starred", starred)
        })
        .collect())
}

impl Album {
    fn node(self, details: &Details, tagged: bool) -> Node {
        let node = Node::new().set("id", self.id);
        let node = if tagged {
            node.set("name", self.title.as_str())
        } else {
            node.set("parent", self.artist_id)
                .set("isDir", true)
                .set("title", self.title.as_str())
                .set("album", self.title.as_str())
        };
        let node = node
            .set("artist", self.artist.as_str())
            .set("artistId", self.artist_id)
            .set("coverArt", self.id)
            .set("duration", seconds(self.duration_ms))
            .set("playCount", self.plays)
            .maybe("played", self.last_played_at)
            .set("created", self.added_at)
            .maybe("year", self.year)
            .genres(&details.genres)
            .maybe("musicBrainzId", details.musicbrainz.as_deref())
            .set("sortName", self.sort_title)
            .set("displayArtist", self.artist.as_str());
        if !tagged {
            return node.set("mediaType", "album");
        }
        let kind = self.release_type.as_deref().unwrap_or("album");
        node.set("songCount", self.songs)
            .artists("artists", &[(self.artist_id, self.artist)])
            .set("isCompilation", kind == "compilation")
            .texts("releaseTypes", vec![kind.to_owned()])
    }
}

/// An artist in a list, and how many albums it has.
#[derive(sqlx::FromRow)]
pub(super) struct Artist {
    pub(super) id: Uuid,
    pub(super) name: String,
    pub(super) sort_title: String,
    pub(super) albums: i64,
    #[sqlx(default)]
    pub(super) starred: Option<crate::Timestamp>,
}

impl Artist {
    /// Apps that browse folders know only the ID and the name.
    pub(super) fn node(self, tagged: bool) -> Node {
        let node = Node::new()
            .set("id", self.id)
            .set("name", self.name)
            .maybe("starred", self.starred);
        if !tagged {
            return node;
        }
        node.set("coverArt", self.id)
            .set("albumCount", self.albums)
            .set("sortName", self.sort_title)
    }

    /// The letter in the index. Names in other scripts and with digits share one.
    pub(super) fn letter(&self) -> String {
        match self.sort_title.chars().next() {
            Some(first) if first.is_alphabetic() && u32::from(first) < 0x250 => {
                first.to_uppercase().collect()
            }
            _ => "#".into(),
        }
    }
}

/// The artists with these IDs that the account can open, in the same order.
pub(super) async fn artists(
    pool: &PgPool,
    caller: &Caller,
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
    .bind(&caller.rights.libraries)
    .bind(caller.rights.account)
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn artist(sort_title: &str) -> Artist {
        Artist {
            id: Uuid::nil(),
            name: String::new(),
            sort_title: sort_title.into(),
            albums: 0,
            starred: None,
        }
    }

    #[test]
    fn every_artist_has_a_letter() {
        for (name, letter) in [
            ("abba", "A"),
            ("øster", "Ø"),
            ("2pac", "#"),
            ("", "#"),
            ("大", "#"),
        ] {
            assert_eq!(artist(name).letter(), letter);
        }
    }

    #[test]
    fn seconds_are_rounded_and_a_suffix_is_that_of_the_file() {
        assert_eq!((seconds(1_499), seconds(1_500)), (1, 2));
        assert_eq!(suffix("a.b/01. Song.FLAC"), "flac");
        assert_eq!(suffix("a.b/song"), "");
    }
}
