use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{Kind, inventory};

#[derive(Debug, Serialize)]
pub(super) struct Companion<'a> {
    pub path: &'a str,
    #[serde(skip)]
    pub stamp: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<&'a str>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    forced: bool,
    #[serde(skip)]
    is_default: bool,
}

impl<'a> Companion<'a> {
    pub(super) fn language(&self) -> Option<&'a str> {
        self.language
    }

    pub(super) fn forced(&self) -> bool {
        self.forced
    }

    pub(super) fn is_default(&self) -> bool {
        self.is_default
    }
}

const MAX_ASSETS: usize = 128;

#[derive(Default)]
struct Assets<'a> {
    visible: Vec<Companion<'a>>,
    revision: Sha256,
}

#[derive(Default)]
pub(super) struct Index<'a> {
    by_directory: HashMap<String, Assets<'a>>,
    by_stem: HashMap<String, Assets<'a>>,
    metadata: HashMap<String, Option<Companion<'a>>>,
    /// The media names, and those that another differs from only in case.
    media: HashMap<String, &'a str>,
    twins: HashSet<String>,
}

impl<'a> Index<'a> {
    pub(super) fn insert(
        &mut self,
        path: &'a str,
        stamp: &'a str,
        class: &str,
        asset: Option<&str>,
    ) {
        let (dir, filename) = split(path);
        let stem = filename.rsplit_once('.').map_or(filename, |(stem, _)| stem);
        let key = stem.to_ascii_lowercase();
        let mut companion = Companion {
            path,
            stamp,
            language: None,
            forced: false,
            is_default: false,
        };
        let bucket = match class {
            "nfo" | "plexmatch" => {
                self.metadata
                    .entry(join(dir, filename))
                    .and_modify(|candidate| *candidate = None)
                    .or_insert(Some(companion));
                return;
            }
            "subtitle" => {
                let mut base = stem;
                while let Some((name, suffix)) = base.rsplit_once('.') {
                    if suffix.eq_ignore_ascii_case("forced") {
                        companion.forced = true;
                    } else if suffix.eq_ignore_ascii_case("default") {
                        companion.is_default = true;
                    } else if ["sdh", "cc"].iter().any(|s| suffix.eq_ignore_ascii_case(s)) {
                        // These labels are independent of the language.
                    } else if language(suffix) {
                        companion.language = Some(suffix);
                    } else {
                        break;
                    }
                    base = name;
                }
                self.by_stem
                    .entry(join(dir, without_video_ext(base)))
                    .or_default()
            }
            "lyrics" => self.by_stem.entry(join(dir, stem)).or_default(),
            "index" => {
                let (scope, owner) = trickplay_owner(path).unwrap_or((dir, stem));
                let base = [
                    "-320",
                    "-240",
                    "-trickplay",
                    ".trickplay",
                    "-thumbnails",
                    ".thumbnails",
                    "-sprites",
                ]
                .into_iter()
                .find_map(|suffix| owner.strip_suffix(suffix))
                .unwrap_or(owner);
                let base = without_video_ext(base);
                self.by_stem.entry(join(scope, base)).or_default()
            }
            "artwork" => {
                if let Some((name, _)) = key.rsplit_once('-').filter(|(_, s)| {
                    matches!(
                        *s,
                        "poster" | "thumb" | "fanart" | "backdrop" | "logo" | "cover"
                    ) && asset != Some("season_poster")
                }) {
                    self.by_stem.entry(join(dir, name)).or_default()
                } else if asset == Some("adjacent") {
                    self.by_stem.entry(join(dir, stem)).or_default()
                } else {
                    self.by_directory.entry(dir.to_owned()).or_default()
                }
            }
            "primary" | "extra" => {
                let key = join(dir, stem);
                if self
                    .media
                    .insert(key.clone(), stem)
                    .is_some_and(|other| other != stem)
                {
                    self.twins.insert(key);
                }
                return;
            }
            _ => return,
        };
        observe(&mut bucket.revision, &companion);
        if bucket.visible.len() < MAX_ASSETS {
            bucket.visible.push(companion);
        }
    }

    pub(super) fn for_media(
        &self,
        kind: Kind,
        file: &inventory::File,
        revision: &mut Sha256,
    ) -> Vec<&Companion<'a>> {
        let mut found = Vec::new();
        if self.metadata.is_empty() && self.by_stem.is_empty() && self.by_directory.is_empty() {
            return found;
        }
        let (dir, filename) = split(&file.path);
        let stem = filename.rsplit_once('.').map_or(filename, |(stem, _)| stem);
        found.extend(
            self.metadata
                .get(&join(dir, &format!("{stem}.nfo")))
                .and_then(Option::as_ref),
        );
        let path = Path::new(&file.path);
        let scopes = match kind {
            Kind::Movies => &["movie.nfo"][..],
            Kind::Tv | Kind::Anime => &["season.nfo", "tvshow.nfo", ".plexmatch"][..],
            Kind::Music => &["album.nfo", "artist.nfo"][..],
            Kind::Books | Kind::Audiobooks => &["book.nfo"][..],
        };
        for scope in scopes {
            // A series or album can have several subdirectories. The nearest
            // named sidecar owns the scope, matching the catalog name parser.
            found.extend(
                path.ancestors()
                    .skip(1)
                    .filter_map(Path::to_str)
                    .find_map(|dir| self.metadata.get(&join(dir, scope)))
                    .and_then(Option::as_ref),
            );
        }
        for hint in &found {
            observe(revision, hint);
        }
        let direct = self.by_stem.get(&join(dir, stem));
        let shared = (!dir.is_empty())
            .then(|| self.by_directory.get(dir))
            .flatten();
        let parent = Path::new(dir).parent().and_then(Path::to_str);
        let scope = match kind {
            Kind::Tv | Kind::Anime
                if dir.rsplit('/').next().is_some_and(|s| {
                    let s = s.to_ascii_lowercase();
                    s.starts_with("season") || s == "specials"
                }) =>
            {
                parent
            }
            Kind::Music | Kind::Audiobooks
                if dir.rsplit('/').next().is_some_and(|s| {
                    let s = s.to_ascii_lowercase();
                    s.strip_prefix("disc")
                        .or_else(|| s.strip_prefix("disk"))
                        .or_else(|| s.strip_prefix("cd"))
                        .is_some_and(|n| n.trim().parse::<u16>().is_ok())
                        || s == "bonus disc"
                }) =>
            {
                parent
            }
            _ => None,
        };
        let parent_art = scope
            .filter(|scope| !scope.is_empty())
            .and_then(|scope| self.by_directory.get(scope));
        let mut assets = Vec::new();
        for bucket in [direct, shared, parent_art].into_iter().flatten() {
            revision.update(bucket.revision.clone().finalize());
            assets.extend(&bucket.visible);
        }
        // Beside names that differ only in case, each keeps its own files.
        if self.twins.contains(&join(dir, stem)) {
            let own = join(dir, stem);
            assets.retain(|asset| {
                let (folder, name) = split(asset.path);
                folder != dir || !join(folder, name).starts_with(&own) || name.starts_with(stem)
            });
        }
        assets.sort_unstable_by_key(|asset| asset.path);
        // Keep every asset in inventory and in the dependency fingerprint,
        // with a bounded association list for reports and workers.
        found.extend(assets.into_iter().take(MAX_ASSETS));
        found
    }
}

fn observe(revision: &mut Sha256, companion: &Companion<'_>) {
    revision.update(companion.path);
    revision.update([0]);
    revision.update(companion.stamp);
    revision.update([0]);
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// A key that ignores the case of the file name, not of its folders.
fn join(dir: &str, filename: &str) -> String {
    let filename = filename.to_ascii_lowercase();
    if dir.is_empty() {
        filename
    } else {
        format!("{dir}/{filename}")
    }
}

fn without_video_ext(value: &str) -> &str {
    value
        .rsplit_once('.')
        .filter(|(_, ext)| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "mkv" | "mp4" | "avi" | "mov" | "webm" | "m4v"
            )
        })
        .map_or(value, |(stem, _)| stem)
}

fn language(value: &str) -> bool {
    let (language, region) = value.split_once('-').unwrap_or((value, ""));
    (2..=3).contains(&language.len())
        && language.bytes().all(|b| b.is_ascii_alphabetic())
        && (region.is_empty()
            || ((2..=4).contains(&region.len())
                && region.bytes().all(|b| b.is_ascii_alphanumeric())))
}

fn trickplay_owner(path: &str) -> Option<(&str, &str)> {
    let end = path.to_ascii_lowercase().find(".trickplay/")?;
    Some(split(&path[..end]))
}
