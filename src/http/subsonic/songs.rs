//! Songs, albums and artists as apps read them.

use sqlx::PgPool;
use uuid::Uuid;

use super::{answer::Node, session::Caller};
use crate::http::{
    apps::music::{self, Album, Artist, Song},
    files,
};

/// Seconds, rounded.
fn seconds(ms: i64) -> i64 {
    ms.saturating_add(500) / 1000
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
    let songs = music::songs(pool, &caller.rights, ids).await?;
    Ok(songs.into_iter().map(Song::node).collect())
}

/// The albums with these IDs that the account can open, in the same order. Apps
/// that browse folders get each one as a folder.
pub(super) async fn albums(
    pool: &PgPool,
    caller: &Caller,
    ids: &[Uuid],
    tagged: bool,
) -> sqlx::Result<Vec<Node>> {
    let albums = music::albums(pool, &caller.rights, ids).await?;
    Ok(albums.into_iter().map(|album| album.node(tagged)).collect())
}

impl Song {
    fn node(self) -> Node {
        let suffix = suffix(&self.path);
        let ms = self.duration_ms.or(self.file_ms).filter(|ms| *ms > 0);
        let kbps = self
            .bitrate_bps
            .or_else(|| self.size_bytes.checked_mul(8_000)?.checked_div(ms?))
            .map(|bits| (bits + 500) / 1000);
        let names: Vec<&str> = self.artists.iter().map(|(_, name)| name.as_str()).collect();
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
            .maybe("artistId", self.artists.first().map(|(id, _)| *id))
            .set("type", "music")
            .set("mediaType", "song")
            .set("sortName", self.sort_title)
            .maybe("musicBrainzId", self.details.musicbrainz.as_deref())
            .genres(&self.details.genres)
            .set("displayArtist", names)
            .artists("artists", &self.artists)
            .set("displayAlbumArtist", self.artist.as_str())
            .artists("albumArtists", &[(self.artist_id, self.artist)])
            .one("replayGain", gain)
            .maybe("starred", self.loved)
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

impl Album {
    fn node(self, tagged: bool) -> Node {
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
            .genres(&self.details.genres)
            .maybe("musicBrainzId", self.details.musicbrainz.as_deref())
            .set("sortName", self.sort_title)
            .set("displayArtist", self.artist.as_str())
            .maybe("starred", self.loved);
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
