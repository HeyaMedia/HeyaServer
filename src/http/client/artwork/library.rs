//! Keep one readable folder per item with full-size originals and generated sizes.
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime},
};

use axum::body::Bytes;
use image::ImageFormat;
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tempfile::NamedTempFile;
use uuid::Uuid;

use super::{Original, WIDTHS, cache};

const MANIFEST: &str = "manifest.tsv";
const EXTERNAL: &str = "external";
const MANIFEST_VERSION: &str = "heya-artwork-v1";
const FIELD_ESCAPE: &AsciiSet = &CONTROLS.add(b'%');
static LOCKS: [Mutex<()>; 64] = [const { Mutex::new(()) }; 64];
static CURSOR: Mutex<Option<PathBuf>> = Mutex::new(None);

// Use the same typed labels for serving artwork and sweeping its folders.
macro_rules! node_columns {
    () => {
        "c.id,c.parent_id,c.display_title AS title,c.year,
         CASE WHEN c.kind='series' THEN CASE WHEN tv.anime THEN 'anime' ELSE 'tv' END
              ELSE c.kind END AS kind,
         coalesce(se.season_number,ep.episode_number) AS number"
    };
}

macro_rules! node_joins {
    () => {
        " LEFT JOIN entity_specs tv ON tv.kind='series' AND tv.id=c.id
          LEFT JOIN entity_specs se ON se.kind='season' AND se.id=c.id
          LEFT JOIN entity_specs ep ON ep.kind='episode' AND ep.id=c.id "
    };
}

#[derive(sqlx::FromRow)]
pub(super) struct Node {
    id: Uuid,
    pub(super) kind: String,
    pub(super) number: Option<i32>,
    parent_id: Option<Uuid>,
    title: String,
    year: Option<i32>,
}

impl Node {
    fn name(&self) -> String {
        match (self.kind.as_str(), self.number) {
            ("season", Some(0)) => "Specials".into(),
            ("season", Some(n)) => format!("Season {n:02}"),
            ("episode", Some(n)) => format!("Episode {n:02}"),
            ("season" | "episode", None) => clean(&self.title),
            _ => match self.year {
                Some(year) => format!("{} ({year}) [{}]", clean(&self.title), short(self.id)),
                None => format!("{} [{}]", clean(&self.title), short(self.id)),
            },
        }
    }
}

/// The folder of an item and the file stem of one role inside it.
#[derive(Clone)]
pub(super) struct Place {
    shelf: &'static str,
    levels: Vec<(String, Uuid)>,
    stem: String,
    /// Tracks use the album folder and reuse its originals.
    shared: bool,
}

impl Place {
    /// Build from the item's ancestors, topmost first.
    pub(super) fn new(chain: &[Node], role: &str) -> Option<Self> {
        let (item, parents) = chain.split_last()?;
        let (folders, stem) = match item.kind.as_str() {
            "track" if !parents.is_empty() => (parents, format!("{role} [{}]", short(item.id))),
            _ => (chain, role.to_owned()),
        };
        Some(Self {
            shelf: shelf(&folders[0].kind),
            levels: folders.iter().map(|node| (node.name(), node.id)).collect(),
            shared: folders.len() < chain.len(),
            stem,
        })
    }

    /// A further picture in the folder of the last item of `chain`, under
    /// its own file stem. Equal originals in one folder are stored once.
    pub(super) fn named(chain: &[Node], stem: String) -> Option<Self> {
        Some(Self {
            shared: true,
            ..Self::new(chain, &stem)?
        })
    }

    /// A film that is in no library. It keeps no original, so the size budget
    /// bounds what it uses, and the sweep of item folders leaves it alone.
    pub(super) fn external(tmdb: u64) -> Self {
        Self {
            shelf: EXTERNAL,
            levels: vec![(tmdb.to_string(), Uuid::from_u128(tmdb.into()))],
            stem: "poster".to_owned(),
            shared: false,
        }
    }

    /// A picture of no item, such as a person's portrait. Like a film in no
    /// library, it keeps no original and the sweep leaves it alone.
    pub(super) fn loose(id: Uuid) -> Self {
        Self {
            shelf: EXTERNAL,
            levels: vec![(id.to_string(), id)],
            stem: "portrait".to_owned(),
            shared: false,
        }
    }

    fn owner(&self) -> Uuid {
        self.levels.last().map_or(Uuid::nil(), |(_, id)| *id)
    }

    /// Find the folder and rename one left under an older title.
    fn locate(&self, create: bool) -> io::Result<PathBuf> {
        let mut dir = cache::directory().join(self.shelf);
        for (name, id) in &self.levels {
            let next = dir.join(name);
            if !next.is_dir() {
                let tag = format!("[{}]", short(*id));
                if name.ends_with(&tag)
                    && let Some(old) = find(&dir, &tag, *id)
                {
                    let _lock = lock(*id);
                    if !next.is_dir() && fs::rename(&old, &next).is_ok() {
                        cache::moved(&old, &next);
                    }
                }
                if !next.is_dir() {
                    if !create {
                        return Err(io::ErrorKind::NotFound.into());
                    }
                    fs::create_dir_all(&next)?;
                    claim(&next, *id)?;
                }
            }
            dir = next;
        }
        Ok(dir)
    }
}

#[derive(Default)]
struct Manifest {
    id: Option<Uuid>,
    art: BTreeMap<String, Art>,
}

struct Art {
    /// The source identity used for `v`.
    source: String,
    sha256: String,
    /// The stored original. Sidecars stay next to the media.
    file: Option<String>,
    /// Another entry with the same original and sizes.
    same: Option<String>,
}

fn cache_name(name: &str) -> bool {
    !name.is_empty() && !matches!(name, "." | "..") && !name.contains(['/', '\\', '\0', '\t'])
}

impl Manifest {
    // The header holds the owner UUID. Each row holds one role and its source,
    // digest, original filename and alias. Empty filenames and aliases are absent.
    fn decode(data: &str) -> Option<Self> {
        let mut lines = data.lines();
        let (version, id) = lines.next()?.split_once('\t')?;
        if version != MANIFEST_VERSION {
            return None;
        }
        let mut manifest = Self {
            id: Some(Uuid::parse_str(id).ok()?),
            ..Default::default()
        };
        for line in lines {
            let mut fields = line.split('\t');
            let (stem, source, sha256, file, same) = (
                fields.next()?,
                fields.next()?,
                fields.next()?,
                fields.next()?,
                fields.next()?,
            );
            if fields.next().is_some()
                || !cache_name(stem)
                || (!file.is_empty() && !cache_name(file))
                || (!same.is_empty() && !cache_name(same))
                || sha256.len() != 64
                || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return None;
            }
            manifest.art.insert(
                stem.to_owned(),
                Art {
                    source: percent_decode_str(source).decode_utf8().ok()?.into_owned(),
                    sha256: sha256.to_owned(),
                    file: (!file.is_empty()).then(|| file.to_owned()),
                    same: (!same.is_empty()).then(|| same.to_owned()),
                },
            );
        }
        Some(manifest)
    }

    fn write_to(&self, id: Uuid, mut out: impl Write) -> io::Result<()> {
        writeln!(out, "{MANIFEST_VERSION}\t{id}")?;
        for (stem, art) in &self.art {
            writeln!(
                out,
                "{stem}\t{}\t{}\t{}\t{}",
                utf8_percent_encode(&art.source, FIELD_ESCAPE),
                art.sha256,
                art.file.as_deref().unwrap_or_default(),
                art.same.as_deref().unwrap_or_default(),
            )?;
        }
        Ok(())
    }

    /// The entry whose original and sizes serve this place and source.
    fn backing(&self, place: &Place, identity: &str) -> Option<(&String, &Art)> {
        let Some((stem, art)) = self
            .art
            .get_key_value(&place.stem)
            .filter(|(_, art)| art.source == identity)
        else {
            return self.art.iter().find(|(stem, art)| {
                place.shared
                    && art.source == identity
                    && art.same.is_none()
                    && art.file.is_some()
                    && logo(stem) == logo(&place.stem)
            });
        };
        match &art.same {
            None => Some((stem, art)),
            Some(other) => self
                .art
                .get_key_value(other)
                .filter(|(_, target)| target.same.is_none() && target.sha256 == art.sha256),
        }
    }
}

pub(super) enum Stored {
    Size(Bytes),
    Original(Vec<u8>),
    Missing,
}

pub(super) fn stored(place: &Place, identity: &str, width: u32) -> Stored {
    let Ok(dir) = place.locate(false) else {
        return Stored::Missing;
    };
    let manifest = read(&dir);
    let Some((stem, art)) = manifest.backing(place, identity) else {
        return Stored::Missing;
    };
    let path = sized(&dir, stem, width);
    if let Ok(mut file) = File::open(&path)
        && file
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(cache::current)
    {
        let mut data = Vec::new();
        if file.read_to_end(&mut data).is_ok()
            && data.starts_with(b"RIFF")
            && data.get(8..12) == Some(b"WEBP")
        {
            _ = file.set_modified(SystemTime::now());
            cache::record(path, data.len() as u64);
            return Stored::Size(data.into());
        }
    }
    art.file
        .as_ref()
        .and_then(|file| fs::read(dir.join(file)).ok())
        .map_or(Stored::Missing, Stored::Original)
}

/// The original of this place and source, when it is stored.
pub(super) fn original(place: &Place, identity: &str) -> Option<Vec<u8>> {
    let dir = place.locate(false).ok()?;
    let manifest = read(&dir);
    let (_, art) = manifest.backing(place, identity)?;
    fs::read(dir.join(art.file.as_ref()?)).ok()
}

/// Whether the original of this place and source is stored.
pub(super) fn has_original(place: &Place, identity: &str) -> bool {
    let Ok(dir) = place.locate(false) else {
        return false;
    };
    read(&dir)
        .backing(place, identity)
        .and_then(|(_, art)| art.file.as_ref())
        .is_some_and(|file| dir.join(file).is_file())
}

/// How often this source gave no picture. A changed source starts again.
pub(super) fn failures(place: &Place, identity: &str) -> u32 {
    let Ok(dir) = place.locate(false) else {
        return 0;
    };
    fs::read_to_string(dir.join(format!("{}.failed", place.stem)))
        .ok()
        .and_then(|data| {
            let (source, count) = data.split_once('\n')?;
            (source == identity).then(|| count.parse().ok())?
        })
        .unwrap_or(0)
}

/// Count a failure, at most one an hour: a restart or a busy moment can fail
/// several tries in a row without anything being wrong with the source.
pub(super) fn record_failure(place: &Place, identity: &str) -> io::Result<()> {
    let count = failures(place, identity);
    let dir = place.locate(true)?;
    let path = dir.join(format!("{}.failed", place.stem));
    let recent = fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .is_ok_and(|time| {
            time.elapsed()
                .is_ok_and(|age| age < Duration::from_secs(3600))
        });
    if count > 0 && recent {
        return Ok(());
    }
    write(
        &path,
        format!("{identity}\n{}", count.saturating_add(1)).as_bytes(),
    )
}

/// Replace the role's original when its source changed, then store the size.
pub(super) fn save(
    place: &Place,
    identity: &str,
    original: &Original,
    width: u32,
) -> io::Result<()> {
    let dir = place.locate(true)?;
    let sha256 = hex::encode(Sha256::digest(&original.data));
    let present = |file: &String| dir.join(file).is_file();
    {
        let _lock = lock(place.owner());
        let mut manifest = read(&dir);
        if !manifest.backing(place, identity).is_some_and(|(_, art)| {
            art.sha256 == sha256 && art.file.as_ref().is_some_and(present) == original.copy
        }) {
            let previous = manifest
                .art
                .get(&place.stem)
                .and_then(|art| art.file.clone());
            let same = manifest
                .art
                .iter()
                .find(|(stem, art)| {
                    place.shared
                        && original.copy
                        && **stem != place.stem
                        && art.same.is_none()
                        && art.sha256 == sha256
                        && art.file.as_ref().is_some_and(present)
                        && logo(stem) == logo(&place.stem)
                })
                .map(|(stem, _)| stem.clone());
            let file = (original.copy && same.is_none())
                .then(|| format!("{}.{}", place.stem, extension(&original.data)));
            // Drop sizes on both sides of the switch. A concurrent reader may
            // regenerate one from the previous original in between.
            drop_sizes(&dir, &place.stem);
            if let Some(file) = &file {
                write(&dir.join(file), &original.data)?;
            }
            if let Some(old) = previous
                && file.as_ref() != Some(&old)
            {
                _ = fs::remove_file(dir.join(old));
            }
            // Tracks stored before their album now share the album's original.
            if file.is_some() && !place.shared {
                for (stem, art) in &mut manifest.art {
                    if stem.ends_with(']')
                        && art.same.is_none()
                        && art.sha256 == sha256
                        && logo(stem) == logo(&place.stem)
                        && let Some(old) = art.file.take()
                    {
                        _ = fs::remove_file(dir.join(old));
                        drop_sizes(&dir, stem);
                        art.same = Some(place.stem.clone());
                    }
                }
            }
            manifest.art.insert(
                place.stem.clone(),
                Art {
                    source: identity.to_owned(),
                    sha256,
                    file,
                    same,
                },
            );
            let mut temp = NamedTempFile::new_in(&dir)?;
            manifest.write_to(place.owner(), &mut temp)?;
            temp.persist(dir.join(MANIFEST))?;
            drop_sizes(&dir, &place.stem);
        }
    }
    keep(place, identity, width, &original.preview)
}

/// Store a generated size when the place still uses this source.
pub(super) fn keep(place: &Place, identity: &str, width: u32, preview: &[u8]) -> io::Result<()> {
    if preview.len() as u64 > cache::limit() {
        return Ok(());
    }
    let dir = place.locate(false)?;
    let manifest = read(&dir);
    let (stem, _) = manifest
        .backing(place, identity)
        .ok_or(io::ErrorKind::NotFound)?;
    let path = sized(&dir, stem, width);
    fs::create_dir_all(dir.join("sizes"))?;
    write(&path, preview)?;
    cache::record(path, preview.len() as u64);
    Ok(())
}

struct Found {
    path: PathBuf,
    id: Uuid,
    parent: Option<Uuid>,
}

/// Remove folders of deleted items and rename folders after title changes.
/// Each run walks at most a few seconds and continues where it stopped.
pub(crate) async fn sweep(pool: &PgPool) -> anyhow::Result<i64> {
    super::pictures::sweep(pool).await?;
    let found =
        tokio::task::spawn_blocking(|| scan(Instant::now() + Duration::from_secs(4))).await?;
    if found.is_empty() {
        return Ok(0);
    }
    let ids: Vec<_> = found.iter().map(|f| f.id).collect();
    let nodes: Vec<Node> = sqlx::query_as(concat!(
        "SELECT ",
        node_columns!(),
        " FROM entities c JOIN libraries lib ON lib.id=c.library_id AND lib.removed_at IS NULL ",
        node_joins!(),
        "WHERE c.id=ANY($1)"
    ))
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let nodes = nodes.into_iter().map(|node| (node.id, node)).collect();
    Ok(tokio::task::spawn_blocking(move || apply(found, &nodes)).await?)
}

fn scan(until: Instant) -> Vec<Found> {
    let root = cache::directory();
    let mut cursor = CURSOR.lock().unwrap();
    let mut tops = Vec::new();
    for entry in fs::read_dir(&root).into_iter().flatten().flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            if entry.file_name() == EXTERNAL || path == super::pictures::directory() {
                continue;
            }
            tops.extend(
                fs::read_dir(&path)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path()),
            );
        } else if Instant::now() < until
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.len() == 64 && n.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            // A flat preview from the previous cache layout.
            _ = fs::remove_file(&path);
        }
    }
    tops.sort_unstable();
    let mut found = Vec::new();
    for top in tops {
        if cursor.as_ref().is_some_and(|last| top <= *last) {
            continue;
        }
        if Instant::now() > until {
            return found;
        }
        visit(&top, None, 0, &mut found);
        *cursor = Some(top);
    }
    *cursor = None;
    found
}

fn visit(dir: &Path, parent: Option<Uuid>, depth: usize, found: &mut Vec<Found>) {
    let Some(id) = read(dir).id else {
        return;
    };
    found.push(Found {
        path: dir.to_owned(),
        id,
        parent,
    });
    if depth < 2 {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) && entry.file_name() != "sizes" {
                visit(&entry.path(), Some(id), depth + 1, found);
            }
        }
    }
}

fn apply(found: Vec<Found>, nodes: &HashMap<Uuid, Node>) -> i64 {
    let root = cache::directory();
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut changed = 0;
    for Found { path, id, parent } in found {
        let path = moved
            .iter()
            .find_map(|(from, to)| Some(to.join(path.strip_prefix(from).ok()?)))
            .unwrap_or(path);
        if !path.is_dir() {
            continue;
        }
        // A folder under another parent or shelf is stale. Access recreates it.
        let wanted = nodes.get(&id).and_then(|node| {
            let home = match (node.parent_id, parent) {
                (None, None) => root.join(shelf(&node.kind)),
                (Some(a), Some(b)) if a == b => path.parent()?.to_owned(),
                _ => return None,
            };
            (path.parent() == Some(home.as_path())).then(|| home.join(node.name()))
        });
        match wanted {
            Some(wanted) if wanted == path => continue,
            Some(wanted)
                if !wanted.exists()
                    || wanted.to_string_lossy().to_lowercase()
                        == path.to_string_lossy().to_lowercase() =>
            {
                if fs::rename(&path, &wanted).is_err() {
                    continue;
                }
                moved.push((path, wanted));
            }
            _ => {
                if fs::remove_dir_all(&path).is_err() {
                    continue;
                }
            }
        }
        changed += 1;
    }
    changed
}

fn read(dir: &Path) -> Manifest {
    fs::read_to_string(dir.join(MANIFEST))
        .ok()
        .and_then(|data| Manifest::decode(&data))
        .unwrap_or_default()
}

fn write(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut temp = NamedTempFile::new_in(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    temp.write_all(data)?;
    temp.persist(path)?;
    Ok(())
}

/// Record the owner of a new folder unless another process already did.
fn claim(dir: &Path, id: Uuid) -> io::Result<()> {
    let path = dir.join(MANIFEST);
    if path.exists() {
        return Ok(());
    }
    let mut temp = NamedTempFile::new_in(dir)?;
    Manifest::default().write_to(id, &mut temp)?;
    match temp.persist_noclobber(&path) {
        Err(e) if e.error.kind() != io::ErrorKind::AlreadyExists => Err(e.error),
        _ => Ok(()),
    }
}

fn find(dir: &Path, tag: &str, id: Uuid) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(tag))
                && read(path).id == Some(id)
        })
}

fn drop_sizes(dir: &Path, stem: &str) {
    for width in WIDTHS {
        let path = sized(dir, stem, width);
        if fs::remove_file(&path).is_ok() {
            cache::forget(&path);
        }
    }
}

fn sized(dir: &Path, stem: &str, width: u32) -> PathBuf {
    dir.join("sizes").join(format!("{stem}-{width}.webp"))
}

fn lock(id: Uuid) -> MutexGuard<'static, ()> {
    LOCKS[(id.as_u128() % LOCKS.len() as u128) as usize]
        .lock()
        .unwrap()
}

pub(super) fn extension(data: &[u8]) -> &'static str {
    match image::guess_format(data) {
        Ok(ImageFormat::Png) => "png",
        Ok(ImageFormat::WebP) => "webp",
        Ok(ImageFormat::Gif) => "gif",
        Ok(ImageFormat::Bmp) => "bmp",
        _ => "jpg",
    }
}

fn logo(stem: &str) -> bool {
    stem.starts_with("logo")
}

fn short(id: Uuid) -> String {
    hex::encode(&id.as_bytes()[..4])
}

fn shelf(kind: &str) -> &'static str {
    match kind {
        "movie" => "movies",
        "music_video" => "music_videos",
        "tv" | "season" | "episode" => "tv",
        "anime" => "anime",
        "artist" | "album" | "track" => "music",
        "book" => "books",
        "audiobook" => "audiobooks",
        _ => "other",
    }
}

/// Make a title safe as one folder name on every common filesystem.
fn clean(title: &str) -> String {
    let mut name = title
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut end = name.len().min(100);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name.truncate(end);
    let name = name.trim_matches(['.', ' ']);
    if name.is_empty() {
        "Untitled".into()
    } else {
        name.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names_are_portable() {
        assert_eq!(
            clean(" Mission: Impossible / Fallout? "),
            "Mission Impossible Fallout"
        );
        assert_eq!(clean("Tab\tand\nnewline..."), "Tab and newline");
        assert_eq!(clean("..."), "Untitled");
        assert!(clean(&"é".repeat(80)).len() <= 100);
        let node = |kind: &str, number, year| Node {
            id: Uuid::parse_str("1a2b3c4d-0000-4000-8000-000000000000").unwrap(),
            kind: kind.into(),
            number,
            parent_id: None,
            title: "War Machine".into(),
            year,
        };
        assert_eq!(
            node("movie", None, Some(2017)).name(),
            "War Machine (2017) [1a2b3c4d]"
        );
        assert_eq!(node("artist", None, None).name(), "War Machine [1a2b3c4d]");
        assert_eq!(node("season", Some(1), None).name(), "Season 01");
        assert_eq!(node("season", Some(0), None).name(), "Specials");
        assert_eq!(node("episode", Some(3), None).name(), "Episode 03");
    }
}
