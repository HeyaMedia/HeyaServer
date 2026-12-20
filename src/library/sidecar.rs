use std::{collections::BTreeMap, fs::File, io::Read, path::Path};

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
        if value.is_empty() || value.len() > 4096 || value.contains('\0') {
            return;
        }
        let key = name.to_ascii_lowercase().replace(['_', ' '], "");
        match key.as_str() {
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
                    if self.kind.is_empty() {
                        self.ids.insert(key.to_owned(), value.to_owned());
                    } else if let Some(value) = validated_id(key, value) {
                        self.ids.insert(key.to_owned(), value);
                    }
                }
            }
        }
    }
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
        let doc = roxmltree::Document::parse_with_options(
            text,
            roxmltree::ParsingOptions {
                nodes_limit: 25_000,
                allow_dtd: false,
                ..Default::default()
            },
        )
        .ok()?;
        let root = doc.root_element();
        hints.kind = root.tag_name().name().to_ascii_lowercase();
        for node in root.children().filter(|n| n.is_element()) {
            let name = match node.tag_name().name() {
                "uniqueid" => node.attribute("type").unwrap_or(""),
                name => name,
            };
            hints.field(name, node.text().unwrap_or(""));
        }
    }
    Some(hints)
}

pub fn read(target: &Path, plex: bool) -> Result<Option<Hints>> {
    const LIMIT: u64 = 1024 * 1024;
    let mut buf = Vec::new();
    File::open(target)?.take(LIMIT + 1).read_to_end(&mut buf)?;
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
        .map(std::path::PathBuf::from).context("sidecar export is disabled")?;
    ensure!(outbox.is_absolute(), "expected an absolute export directory");
    let mut tx = pool.begin().await?;
    ensure!(sqlx::query_scalar::<_, bool>("SELECT to_regclass('library_review_queue') IS NOT NULL")
        .fetch_one(&mut *tx).await?, "sidecar export needs library review support");
    // Do not race registration or relocation of a watched root.
    sqlx::query("LOCK TABLE library IN SHARE MODE NOWAIT").execute(&mut *tx).await?;
    let roots: Vec<String> = sqlx::query_scalar(
        "SELECT root_path FROM library UNION SELECT link_root FROM library WHERE link_root IS NOT NULL",
    ).fetch_all(&mut *tx).await?;
    let (title, year): (String, i32) = sqlx::query_as(
        "SELECT coalesce(nullif(m.local_edits->>'title',''),i.title),i.year
         FROM media_item i JOIN metadata_item m ON m.local_id=i.id::text
         JOIN metadata_snapshot s USING(entity_id,language) JOIN library l ON l.id=i.library_id
         WHERE i.library_id=$1 AND i.id=$2 AND i.kind='movie' AND l.smb_url IS NULL
           AND i.available AND m.state='ready' AND i.year BETWEEN 1000 AND 9999
           AND NOT EXISTS(SELECT FROM metadata_replacement r WHERE r.local_id=m.local_id)
           AND s.edition#>>'{record,detail,kind}'='movie' AND s.error_code IS NULL AND NOT s.reset_revision
           AND EXISTS(SELECT FROM media_source WHERE item_id=i.id)
           AND NOT EXISTS(SELECT FROM media_source a JOIN library_file f ON f.id=a.file_id
              WHERE a.item_id=i.id AND (f.issue IS NOT NULL OR f.retired OR f.missing_since IS NOT NULL))
         FOR SHARE OF i,m,s",
    ).bind(library).bind(item).fetch_optional(&mut *tx).await?
        .context("export needs a matched local movie with a year and no outstanding file issues")?;
    ensure!(!title.is_empty() && title.len() <= 1024 && !title.chars().any(char::is_control), "invalid movie title");
    let escaped = title.replace('&',"&amp;").replace('<',"&lt;").replace('>',"&gt;");
    let document = format!("<movie>\n  <title>{escaped}</title>\n  <year>{year}</year>\n</movie>\n");
    let hints = parse(&document,false).context("unsupported NFO")?;
    ensure!(hints.title.as_deref()==Some(title.as_str()) && hints.year==Some(year), "invalid NFO fields");
    tokio::task::spawn_blocking(move || publish_outbox(&outbox, &roots, item, &document, write)).await??;
    tx.commit().await?;
    crate::cli::json(&serde_json::json!({"item_id":item,"written":write}))
}

#[cfg(unix)]
fn publish_outbox(dir: &Path, roots: &[String], item: uuid::Uuid, document: &str, write: bool) -> Result<()> {
    use anyhow::ensure;
    use std::{io::Write,os::unix::fs::MetadataExt};
    ensure!(dir.canonicalize()? == dir && dir.is_dir(), "use a canonical export directory without links");
    let normalized = std::path::PathBuf::from(dir.to_string_lossy().to_lowercase());
    for root in roots {
        let root = std::path::PathBuf::from(root.to_lowercase());
        ensure!(root.is_absolute() && !normalized.starts_with(&root) && !root.starts_with(&normalized),
            "export directory overlaps a library");
    }
    let folder = File::open(dir)?;
    let original = folder.metadata()?;
    ensure!(original.mode() & 0o077 == 0, "export directory must be private");
    // An untrusted writer in any ancestor could redirect the temporary path.
    for parent in dir.ancestors().skip(1) {
        let meta = parent.symlink_metadata()?;
        ensure!(meta.is_dir() && meta.mode() & 0o022 == 0 && (meta.uid()==0 || meta.uid()==original.uid()),
            "export directory has an unsafe ancestor");
    }
    let path = dir.join(format!("{item}.nfo"));
    ensure!(matches!(path.symlink_metadata(),Err(e) if e.kind()==std::io::ErrorKind::NotFound),
        "export destination exists or is inaccessible");
    if !write {
        return Ok(());
    }
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    ensure!(temp.as_file().metadata()?.uid()==original.uid(), "expected a server-owned export directory");
    temp.write_all(document.as_bytes())?;
    temp.as_file().sync_all()?;
    let current = dir.symlink_metadata()?;
    ensure!(current.is_dir() && (current.dev(),current.ino())==(original.dev(),original.ino()),
        "export directory changed");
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
