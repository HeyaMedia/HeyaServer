use std::collections::BTreeMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub type Ids = BTreeMap<String, String>;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Hints {
    #[serde(default)]
    pub kind: String,
    pub title: Option<String>,
    #[serde(default)]
    pub original_title: Option<String>,
    #[serde(default)]
    pub show_title: Option<String>,
    pub year: Option<i32>,
    pub artist: Option<String>,
    pub album_artist: Option<String>,
    pub season: Option<i32>,
    pub episodes: Vec<i32>,
    pub ids: Ids,
    #[serde(default)]
    pub plot: Option<String>,
    #[serde(default)]
    pub genres: Vec<String>,
    #[serde(default)]
    pub rating_imdb: Option<String>,
    /// Heya wrote the NFO, nobody changed it, and this database does not know
    /// it: the database was made anew. It says what the old one had decided.
    #[serde(default)]
    pub ours: bool,
    /// What a person changed in Heya, as `field=value`, from such an NFO.
    #[serde(default)]
    pub edits: Vec<String>,
}

/// The number of a store that pads an ID with one letter, such as
/// `bbbbbbbb-bbbb-bbbb-bbbb-bbb105816292`.
fn store_number(value: &str) -> Option<String> {
    let hex = value.trim().to_ascii_lowercase().replace('-', "");
    let pad = hex.chars().next().filter(char::is_ascii_alphabetic)?;
    let number = hex.trim_start_matches(pad);
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then(|| number.to_owned())
}

pub(super) fn id_key(key: &str) -> Option<&'static str> {
    Some(match key {
        "tmdb" | "tmdbid" => "tmdb",
        "imdb" | "imdbid" => "imdb",
        "tvdb" | "tvdbid" => "tvdb",
        "anidb" | "anidbid" => "anidb",
        "tvmaze" | "tvmazeid" => "tvmaze",
        "musicbrainzalbumid" => "musicbrainz_album",
        "musicbrainzreleasegroupid" => "musicbrainz_release_group",
        "musicbrainzartistid" | "musicbrainzalbumartistid" => "musicbrainz_artist",
        "musicbrainztrackid" => "musicbrainz_track",
        "itunesalbumid" => "itunes_album",
        "itunesalbumartistid" => "itunes_artist",
        _ => return None,
    })
}

fn validated_id(key: &str, value: &str) -> Option<String> {
    if key.starts_with("musicbrainz_") {
        return uuid::Uuid::parse_str(value)
            .ok()
            .filter(|id| !id.is_nil())
            .map(|id| id.to_string());
    }
    let digits = if key == "imdb" {
        value.strip_prefix("tt")?
    } else {
        value
    };
    digits.parse::<u64>().ok().filter(|n| *n > 0)?;
    Some(value.to_owned())
}

impl Hints {
    pub fn field(&mut self, name: &str, value: &str) {
        let value = value.trim();
        let key = name.to_ascii_lowercase().replace(['_', ' '], "");
        let limit = if key == "plot" { 16_384 } else { 4096 };
        if value.is_empty() || value.len() > limit || value.contains('\0') {
            return;
        }
        match key.as_str() {
            "plot" => self.plot = Some(value.to_owned()),
            "genre" => {
                if self.genres.len() < 32 && !self.genres.iter().any(|genre| genre == value) {
                    self.genres.push(value.to_owned());
                }
            }
            "title" => self.title = Some(value.to_owned()),
            "name" if self.kind == "artist" && self.title.is_none() => {
                self.title = Some(value.to_owned());
            }
            "originaltitle" => self.original_title = Some(value.to_owned()),
            "showtitle" => self.show_title = Some(value.to_owned()),
            "year" | "date" | "premiered" | "releasedate" if self.year.is_none() => {
                self.year = value
                    .get(..4)
                    .and_then(|v| v.parse().ok())
                    .filter(|y| (1000..=2999).contains(y));
            }
            "artist" => self.artist = Some(value.to_owned()),
            "albumartist" => self.album_artist = Some(value.to_owned()),
            "season" => self.season = value.parse().ok(),
            "episode" => {
                if let Ok(number) = value.parse()
                    && self.episodes.len() < 128
                    && !self.episodes.contains(&number)
                {
                    self.episodes.push(number);
                }
            }
            other => {
                if let Some(key) = id_key(other) {
                    // A store number that a tagger wrapped as a MusicBrainz
                    // ID names no album.
                    let padded = matches!(key, "musicbrainz_album" | "musicbrainz_release_group")
                        && crate::metadata::tag_mbid(value).is_none();
                    if padded {
                        // It still tells one album of the store from another.
                        if let Some(number) = store_number(value) {
                            self.ids.insert("deezer_album".to_owned(), number);
                        }
                    } else if self.kind.is_empty() {
                        self.ids.insert(key.to_owned(), value.to_owned());
                    } else if let Some(value) = validated_id(key, value) {
                        self.ids.insert(key.to_owned(), value);
                    }
                }
            }
        }
    }
}

fn xml_document(text: &str) -> Option<roxmltree::Document<'_>> {
    roxmltree::Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            nodes_limit: 25_000,
            allow_dtd: false,
            ..Default::default()
        },
    )
    .ok()
}

fn xml_hints(root: roxmltree::Node<'_, '_>) -> Hints {
    let mut hints = Hints {
        kind: root.tag_name().name().to_ascii_lowercase(),
        ..Hints::default()
    };
    for node in root.children().filter(|n| n.is_element()) {
        let name = match node.tag_name().name() {
            "uniqueid" => node.attribute("type").unwrap_or(""),
            name => name,
        };
        hints.field(name, node.text().unwrap_or(""));
    }
    hints.rating_imdb = imdb_rating(root);
    hints
}

// Only a rating that names IMDb. A bare <rating> can come from any source.
fn imdb_rating(root: roxmltree::Node<'_, '_>) -> Option<String> {
    let rating = root
        .children()
        .find(|node| node.has_tag_name("ratings"))?
        .children()
        .find(|node| {
            node.has_tag_name("rating")
                && node
                    .attribute("name")
                    .is_some_and(|name| name.eq_ignore_ascii_case("imdb"))
        })?;
    if rating.attribute("max").is_some_and(|max| max != "10") {
        return None;
    }
    let value: f64 = rating
        .children()
        .find(|node| node.has_tag_name("value"))?
        .text()?
        .trim()
        .parse()
        .ok()?;
    (value > 0.0 && value <= 10.0).then(|| value.to_string())
}

// A multi-episode NFO can have sibling roots under one XML declaration.
// A file hint can carry shared coordinates, never one episode's title or IDs.
fn episode_bundle(text: &str) -> Option<Hints> {
    let text = text.trim_start_matches('\u{feff}').trim_start();
    let (header, body) = if text.starts_with("<?xml ") {
        text.split_at(text.find("?>")? + 2)
    } else {
        ("", text)
    };
    let wrapped = format!("{header}<episodes>{body}</episodes>");
    let doc = xml_document(&wrapped)?;
    let mut bundle = Hints {
        kind: "episodedetails".into(),
        ..Hints::default()
    };
    for node in doc.root_element().children() {
        if node.is_comment() || (node.is_text() && node.text()?.trim().is_empty()) {
            continue;
        }
        if !node.has_tag_name("episodedetails") || bundle.episodes.len() >= 128 {
            return None;
        }
        let part = xml_hints(node);
        let [episode] = part.episodes.as_slice() else {
            return None;
        };
        let season = part.season?;
        if season < 0 || *episode < 0 || bundle.episodes.contains(episode) {
            return None;
        }
        if *bundle.season.get_or_insert(season) != season {
            return None;
        }
        if let Some(show) = part.show_title {
            if bundle.show_title.as_ref().is_some_and(|name| name != &show) {
                return None;
            }
            bundle.show_title = Some(show);
        }
        bundle.episodes.push(*episode);
    }
    (bundle.episodes.len() > 1).then_some(bundle)
}

pub(super) fn parse(text: &str, plex: bool) -> Option<Hints> {
    let mut hints = Hints::default();
    if plex {
        hints.kind = "tvshow".into();
        for line in text.lines().filter(|l| !l.trim_start().starts_with('#')) {
            if let Some((key, value)) = line.split_once(':') {
                hints.field(key.trim(), value);
            }
        }
    } else {
        if let Some(doc) = xml_document(text) {
            return Some(xml_hints(doc.root_element()));
        }
        return episode_bundle(text);
    }
    Some(hints)
}

/// What a file says, and the hash of its content.
pub async fn read(file: super::volume::File, plex: bool) -> Result<(Option<Hints>, [u8; 32])> {
    use tokio::io::AsyncReadExt;
    const LIMIT: u64 = 1024 * 1024;
    let mut buf = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut buf).await?;
    let hash = Sha256::digest(&buf).into();
    if buf.len() as u64 > LIMIT {
        return Ok((None, hash));
    }
    let hints = std::str::from_utf8(&buf).ok().and_then(|text| {
        let mut hints = parse(text, plex)?;
        hints.ours = super::nfo::ours(text).is_some();
        hints.edits = super::nfo::edits(text);
        Some(hints)
    });
    Ok((hints, hash))
}

/// Whether a file with this content is as Heya wrote it, and if so, the hash
/// of the file of another program that Heya added to.
pub(super) async fn written(
    db: impl sqlx::PgExecutor<'_>,
    path_id: uuid::Uuid,
    path: &str,
    hash: &[u8; 32],
) -> sqlx::Result<Option<Option<Vec<u8>>>> {
    sqlx::query_scalar(
        "SELECT original_sha256 FROM saved_files
         WHERE library_path_id=$1 AND path=$2 AND $3 IN (sha256,before_sha256)",
    )
    .bind(path_id)
    .bind(path)
    .bind(&hash[..])
    .fetch_optional(db)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_direct_children_are_metadata_for_the_parent() {
        let hints = parse("<movie><title>A &amp; B</title><actor><title>Other</title></actor><uniqueid type='imdb'>tt42</uniqueid></movie>",false).unwrap();
        assert_eq!(hints.title.as_deref(), Some("A & B"));
        assert_eq!(hints.ids["imdb"], "tt42");
        assert!(parse("<movie>", false).is_none());
        assert!(parse("<!DOCTYPE x [<!ENTITY a 'test'>]><x>&a;</x>", false).is_none());
        assert_eq!(
            parse("Title: Example\nTvdbId: 421555", true).unwrap().ids["tvdb"],
            "421555"
        );
    }
}
