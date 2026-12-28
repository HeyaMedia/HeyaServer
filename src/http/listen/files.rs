//! Feeds as earlier versions kept them, in compressed files. They are read once
//! into the tables and stay where they are.
use super::{
    feed::{Entry, Feed},
    net,
};
use flate2::read::GzDecoder;
use roxmltree::{Document, Node, ParsingOptions};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
};

const MAX_ENTRIES: usize = 500;
const MAX_BYTES: u64 = 20 * 1024 * 1024;

fn path(key: &str) -> Option<PathBuf> {
    (key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| crate::storage::dir("listen/feeds/v1").join(format!("{key}.xml.gz")))
}

pub(super) async fn read(key: &str) -> Option<Feed> {
    let path = path(key)?;
    tokio::task::spawn_blocking(move || read_file(&path))
        .await
        .ok()?
}

fn read_file(path: &Path) -> Option<Feed> {
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return None;
    }
    let mut xml = String::new();
    GzDecoder::new(file)
        .take(MAX_BYTES + 1)
        .read_to_string(&mut xml)
        .ok()?;
    if xml.len() as u64 > MAX_BYTES {
        return None;
    }
    decode(&xml)
}

fn field<'a>(node: Node<'a, '_>, name: &str, limit: usize) -> Option<&'a str> {
    node.children()
        .find(|child| child.has_tag_name(name))?
        .text()
        .filter(|v| v.len() <= limit)
}

fn decode(xml: &str) -> Option<Feed> {
    let options = ParsingOptions {
        allow_dtd: false,
        nodes_limit: 12_000,
        ..Default::default()
    };
    let document = Document::parse_with_options(xml, options).ok()?;
    let root = document.root_element();
    if !root.has_tag_name("feed") {
        return None;
    }
    let mut keys = HashSet::new();
    let episodes = root
        .children()
        .filter(|node| node.has_tag_name("entry"))
        .filter_map(|node| {
            let key = field(node, "key", 64)?;
            let audio_url = net::url(field(node, "audio", 2048)?).ok()?.to_string();
            let title = field(node, "title", 240)?.to_owned();
            if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) || !keys.insert(key) {
                return None;
            }
            Some(Entry {
                source_key: key.to_owned(),
                title,
                summary: field(node, "summary", 4000).unwrap_or_default().to_owned(),
                published_at: field(node, "date", 64).and_then(|v| v.parse().ok()),
                duration_seconds: field(node, "duration", 16).and_then(|v| v.parse().ok()),
                audio_url,
                explicit: None,
                chapters_url: None,
            })
        })
        .take(MAX_ENTRIES)
        .collect();
    Some(Feed {
        title: field(root, "title", 240)?.to_owned(),
        publisher: field(root, "publisher", 240).unwrap_or_default().to_owned(),
        summary: field(root, "summary", 4000).unwrap_or_default().to_owned(),
        image_url: field(root, "image", 2048).and_then(|v| net::url(v).ok()),
        language: field(root, "language", 32).map(str::to_owned),
        website: None,
        categories: Vec::new(),
        explicit: None,
        episodes,
    })
}

#[cfg(test)]
mod tests {
    use super::read_file;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;

    #[test]
    fn reads_a_feed_of_an_earlier_version() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let key = "a".repeat(64);
        let mut archive = GzEncoder::new(file.as_file(), Compression::fast());
        write!(
            archive,
            "<feed><title>Show</title><entry><key>{key}</key><title>One</title>\
             <audio>https://media.example.com/1.mp3</audio><duration>60</duration></entry>\
             <entry><key>{key}x</key><title>Bad</title></entry></feed>"
        )
        .unwrap();
        archive.finish().unwrap();
        let feed = read_file(file.path()).unwrap();
        assert_eq!(feed.title, "Show");
        assert_eq!(feed.episodes.len(), 1);
        assert_eq!(feed.episodes[0].duration_seconds, Some(60));
        std::fs::write(file.path(), "not a feed").unwrap();
        assert!(read_file(file.path()).is_none());
    }
}
