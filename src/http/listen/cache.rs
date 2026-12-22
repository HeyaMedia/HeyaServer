//! Bounded, public feed snapshots. Account and playback data stay in PostgreSQL.
use super::{
    ApiError, Result,
    feed::{Entry, Feed},
    net,
};
use axum::http::StatusCode;
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use roxmltree::{Document, Node, ParsingOptions};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

const MAX_ENTRIES: usize = 500;
const MAX_BYTES: u64 = 20 * 1024 * 1024;
static WRITING: Mutex<()> = Mutex::new(());

pub(super) struct Snapshot {
    pub feed: Feed,
    pub recent: bool,
}

pub(super) fn unavailable() -> ApiError {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "feed_cache_unavailable")
}

fn path(key: &str) -> Option<PathBuf> {
    (key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| crate::storage::dir("listen/feeds/v1").join(format!("{key}.xml.gz")))
}

pub(super) async fn read(key: &str) -> Option<Snapshot> {
    let path = path(key)?;
    tokio::task::spawn_blocking(move || read_file(&path))
        .await
        .ok()?
}

pub(super) fn read_file(path: &Path) -> Option<Snapshot> {
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return None;
    }
    let recent = metadata.modified().ok()?.elapsed().unwrap_or_default() < Duration::from_secs(60);
    let mut xml = String::new();
    GzDecoder::new(file)
        .take(MAX_BYTES + 1)
        .read_to_string(&mut xml)
        .ok()?;
    if xml.len() as u64 > MAX_BYTES {
        return None;
    }
    Some(Snapshot {
        feed: decode(&xml)?,
        recent,
    })
}

pub(super) async fn save(key: &str, feed: Feed) -> Result<Feed> {
    let path = path(key).ok_or_else(unavailable)?;
    tokio::task::spawn_blocking(move || write_file(&path, feed))
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())
}

pub(super) fn write_file(path: &Path, mut feed: Feed) -> io::Result<Feed> {
    let _writing = WRITING
        .lock()
        .map_err(|_| io::Error::other("feed cache lock"))?;
    if let Some(old) = read_file(path) {
        let mut keys: HashSet<_> = feed
            .episodes
            .iter()
            .map(|entry| entry.source_key.clone())
            .collect();
        let remaining = MAX_ENTRIES.saturating_sub(feed.episodes.len());
        feed.episodes.extend(
            old.feed
                .episodes
                .into_iter()
                .filter(|entry| keys.insert(entry.source_key.clone()))
                .take(remaining),
        );
    }
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("feed cache path"))?;
    fs::create_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    let mut archive = GzEncoder::new(file.as_file_mut(), Compression::fast());
    encode(&mut archive, &feed)?;
    archive.finish()?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(feed)
}

fn write_field(out: &mut impl Write, name: &str, value: &str) -> io::Result<()> {
    let value = value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    write!(out, "<{name}>{value}</{name}>")
}

fn encode(out: &mut impl Write, feed: &Feed) -> io::Result<()> {
    out.write_all(b"<feed>")?;
    write_field(out, "title", &feed.title)?;
    write_field(out, "publisher", &feed.publisher)?;
    write_field(out, "summary", &feed.summary)?;
    if let Some(url) = &feed.image_url {
        write_field(out, "image", url.as_str())?;
    }
    if let Some(language) = &feed.language {
        write_field(out, "language", language)?;
    }
    for entry in &feed.episodes {
        out.write_all(b"<entry>")?;
        write_field(out, "key", &entry.source_key)?;
        write_field(out, "title", &entry.title)?;
        write_field(out, "summary", &entry.summary)?;
        write_field(out, "audio", &entry.audio_url)?;
        if let Some(date) = &entry.published_at {
            write_field(out, "date", &date.to_rfc3339())?;
        }
        if let Some(duration) = entry.duration_seconds {
            write_field(out, "duration", &duration.to_string())?;
        }
        out.write_all(b"</entry>")?;
    }
    out.write_all(b"</feed>")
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
        episodes,
    })
}
