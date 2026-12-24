use std::{collections::BTreeMap, path::Path};

use anyhow::Result;
use serde::{Deserialize, Serialize};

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
}

/// The number of a store that pads an ID with one letter, such as
/// `bbbbbbbb-bbbb-bbbb-bbbb-bbb105816292`.
fn store_number(value: &str) -> Option<String> {
    let hex = value.trim().to_ascii_lowercase().replace('-', "");
    let pad = hex.chars().next().filter(char::is_ascii_alphabetic)?;
    let number = hex.trim_start_matches(pad);
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then(|| number.to_owned())
}

fn id_key(key: &str) -> Option<&'static str> {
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

pub async fn read(file: super::volume::File, plex: bool) -> Result<Option<Hints>> {
    use tokio::io::AsyncReadExt;
    const LIMIT: u64 = 1024 * 1024;
    let mut buf = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut buf).await?;
    if buf.len() as u64 > LIMIT {
        return Ok(None);
    }
    Ok(std::str::from_utf8(&buf)
        .ok()
        .and_then(|text| parse(text, plex)))
}

// Export a standalone movie NFO to a private, operator-owned outbox. The
// destination never comes from metadata or a relative media path. Reuse the
// importer to reject malformed XML before opening any output file.
pub(super) async fn export_movie(
    pool: &sqlx::PgPool,
    library: uuid::Uuid,
    item: uuid::Uuid,
    write: bool,
) -> Result<()> {
    use anyhow::{Context, ensure};
    let outbox = std::env::var_os("HEYA_SIDECAR_EXPORT_DIR")
        .map(std::path::PathBuf::from)
        .context("sidecar export is disabled")?;
    ensure!(
        outbox.is_absolute(),
        "expected an absolute export directory"
    );
    let mut tx = pool.begin().await?;
    // Do not race registration or relocation of a watched root.
    sqlx::query("LOCK TABLE library_paths,libraries_config IN SHARE MODE NOWAIT")
        .execute(&mut *tx)
        .await?;
    let roots: Vec<String> = sqlx::query_scalar(
        "SELECT p.path FROM library_paths p JOIN libraries_config c ON c.library_path_id=p.id
         WHERE c.key='share_type' AND c.value='file'
         UNION SELECT value FROM libraries_config WHERE key='link_root' AND library_path_id IS NOT NULL",
    ).fetch_all(&mut *tx).await?;
    let (title, year): (String, i32) = sqlx::query_as(
        "SELECT e.display_title,e.year FROM entities e JOIN entity_metadata m ON m.entity_id=e.id
         JOIN libraries l ON l.id=e.library_id WHERE e.library_id=$1 AND e.id=$2 AND e.kind='movie'
           AND l.removed_at IS NULL AND e.available AND m.match_state='ready' AND e.year BETWEEN 1000 AND 9999
           AND EXISTS(SELECT FROM entity_files WHERE entity_id=e.id)
           AND NOT EXISTS(SELECT FROM entity_files a JOIN library_files f ON f.id=a.file_id
              WHERE a.entity_id=e.id AND (f.last_error IS NOT NULL OR f.status<>'ok' OR f.inspection_pending
                  OR f.rescan_needed OR NOT EXISTS(SELECT FROM libraries_config c
                     WHERE c.library_path_id=f.library_path_id AND c.key='share_type' AND c.value='file')))
         FOR SHARE OF e,m,l",
    ).bind(library).bind(item).fetch_optional(&mut *tx).await?
        .context("export needs a matched local movie with a year and no outstanding file issues")?;
    ensure!(
        !title.is_empty() && title.len() <= 1024 && !title.chars().any(char::is_control),
        "invalid movie title"
    );
    let escaped = title
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let document =
        format!("<movie>\n  <title>{escaped}</title>\n  <year>{year}</year>\n</movie>\n");
    let hints = parse(&document, false).context("unsupported NFO")?;
    ensure!(
        hints.title.as_deref() == Some(title.as_str()) && hints.year == Some(year),
        "invalid NFO fields"
    );
    tokio::task::spawn_blocking(move || publish_outbox(&outbox, &roots, item, &document, write))
        .await??;
    tx.commit().await?;
    crate::cli::json(&serde_json::json!({"item_id":item,"written":write}))
}

#[cfg(unix)]
fn publish_outbox(
    dir: &Path,
    roots: &[String],
    item: uuid::Uuid,
    document: &str,
    write: bool,
) -> Result<()> {
    use anyhow::ensure;
    use std::{io::Write, os::unix::fs::MetadataExt};
    ensure!(
        dir.canonicalize()? == dir && dir.is_dir(),
        "use a canonical export directory without links"
    );
    // Ignoring case only refuses more: a disk may treat both spellings as one.
    let normalized = std::path::PathBuf::from(dir.to_string_lossy().to_lowercase());
    for root in roots {
        let root = std::path::PathBuf::from(root.to_lowercase());
        ensure!(
            root.is_absolute() && !normalized.starts_with(&root) && !root.starts_with(&normalized),
            "export directory overlaps a library"
        );
    }
    let folder = std::fs::File::open(dir)?;
    let original = folder.metadata()?;
    ensure!(
        original.mode() & 0o077 == 0,
        "export directory must be private"
    );
    // An untrusted writer in any ancestor could redirect the temporary path.
    for parent in dir.ancestors().skip(1) {
        let meta = parent.symlink_metadata()?;
        ensure!(
            meta.is_dir()
                && meta.mode() & 0o022 == 0
                && (meta.uid() == 0 || meta.uid() == original.uid()),
            "export directory has an unsafe ancestor"
        );
    }
    let path = dir.join(format!("{item}.nfo"));
    ensure!(
        matches!(path.symlink_metadata(),Err(e) if e.kind()==std::io::ErrorKind::NotFound),
        "export destination exists or is inaccessible"
    );
    if !write {
        return Ok(());
    }
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    ensure!(
        temp.as_file().metadata()?.uid() == original.uid(),
        "expected a server-owned export directory"
    );
    temp.write_all(document.as_bytes())?;
    temp.as_file().sync_all()?;
    let current = dir.symlink_metadata()?;
    ensure!(
        current.is_dir() && (current.dev(), current.ino()) == (original.dev(), original.ino()),
        "export directory changed"
    );
    temp.persist_noclobber(path).map_err(|error| error.error)?;
    folder.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn publish_outbox(_: &Path, _: &[String], _: uuid::Uuid, _: &str, _: bool) -> Result<()> {
    anyhow::bail!("private sidecar outboxes require a Unix server")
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
