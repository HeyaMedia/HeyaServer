mod music;
pub(in crate::library) use music::folders;
mod video;

pub(in crate::library) use video::edition;

use std::{collections::HashMap, path::Path, sync::LazyLock};

use regex::Regex;
use serde::Serialize;
use serde_json::Value;

use super::{
    Kind,
    sidecar::{Hints, Ids},
};

pub type Sidecars = HashMap<String, Hints>;

#[derive(Debug, Default, Clone, Serialize)]
pub struct Entry {
    pub title: String,
    pub(in crate::library) year: Option<i32>,
    pub(in crate::library) creator: Option<String>,
    pub(in crate::library) album: Option<String>,
    pub(in crate::library) artist: Option<String>,
    /// The file names no album artist, so `creator` is the artist of the song.
    #[serde(skip)]
    pub(in crate::library) owner_guessed: bool,
    pub(in crate::library) disc: Option<i32>,
    pub(in crate::library) track: Option<i32>,
    pub(in crate::library) part: Option<i32>,
    pub(in crate::library) season: Option<i32>,
    pub(in crate::library) episodes: Vec<i32>,
    pub(in crate::library) absolute: Option<i32>,
    pub(in crate::library) episode_title: Option<String>,
    /// The air date of an episode that the name gives no number for.
    pub(in crate::library) aired: Option<chrono::NaiveDate>,
    pub(in crate::library) ids: Ids,
    /// Existing catalog items that an administrator put this file in.
    #[serde(skip)]
    pub(in crate::library) anchor: super::assigned::Anchor,
    /// NFO text of the movie or series, of its season and of the episode. In
    /// music the first two hold the edits of the artist and of the album.
    pub(in crate::library) local: Option<Local>,
    pub(in crate::library) season_local: Option<Local>,
    pub(in crate::library) episode_local: Option<Local>,
}

/// What a verified NFO says about a title, beyond its identity.
#[derive(Debug, Default, Clone, Serialize)]
pub struct Local {
    pub(in crate::library) overview: Option<String>,
    pub(in crate::library) genres: Vec<String>,
    pub(in crate::library) rating_imdb: Option<String>,
    /// `field=value`, see `Hints::edits`.
    pub(in crate::library) edits: Vec<String>,
}

impl Local {
    // Seasons and episodes take the plot only.
    fn plot(hints: &Hints) -> Self {
        Self {
            overview: hints.plot.clone(),
            edits: hints.edits.clone(),
            ..Self::default()
        }
    }
}

fn pattern(value: &str) -> Regex {
    Regex::new(value).expect("static scanner pattern")
}

fn name(path: &Path) -> &str {
    path.file_name()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
}

fn stem(path: &Path) -> &str {
    path.file_stem()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
}

fn dated(value: &str) -> (&str, Option<i32>) {
    static YEAR: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?:[ ._(\[]|^)((?:18|19|20)[0-9]{2})\b"));
    let Some(c) = YEAR.captures_iter(value).last() else {
        return (value.trim(), None);
    };
    (
        value[..c.get(0).unwrap().start()].trim_end_matches([' ', '.', '_', '-']),
        c[1].parse().ok(),
    )
}

fn nearby<'a>(sidecars: &'a Sidecars, path: &Path, file: &str) -> Option<&'a Hints> {
    path.ancestors()
        .skip(1)
        .find_map(|dir| lookup(sidecars, &dir.join(file)))
}

pub fn lookup<'a>(sidecars: &'a Sidecars, path: &Path) -> Option<&'a Hints> {
    let key = path.to_str()?.replace(std::path::MAIN_SEPARATOR, "/");
    sidecars.get(&fold_name(&key))
}

/// The path with its last name in lower case. A file is found however its name
/// is spelled, but folders that differ only in case stay apart.
pub fn fold_name(path: &str) -> String {
    match path.rsplit_once('/') {
        Some((folder, name)) => format!("{folder}/{}", name.to_ascii_lowercase()),
        None => path.to_ascii_lowercase(),
    }
}

fn book(path: &Path, audio: bool) -> Option<Entry> {
    static PART: LazyLock<Regex> = LazyLock::new(|| {
        pattern(r"(?i)(?:^|[ ._-])(?:chapter|part|cd|disc)[ ._-]*([0-9]+)\b|^([0-9]+)\b")
    });
    let parent = path.parent()?;
    let (folder, year) = dated(name(parent));
    let use_folder = (audio && !folder.is_empty()) || year.is_some();
    let (raw, year) = if use_folder {
        (folder, year)
    } else {
        dated(stem(path))
    };
    let (author, title) = if let Some(pair) = raw.split_once(" - ") {
        pair
    } else if use_folder {
        (parent.parent().map(name).unwrap_or_default(), raw)
    } else {
        (name(parent), raw)
    };
    let part = audio
        .then(|| PART.captures(stem(path)))
        .flatten()
        .and_then(|c| c.get(1).or_else(|| c.get(2))?.as_str().parse().ok());
    Some(Entry {
        title: title.trim().to_owned(),
        year,
        part,
        creator: (!author.is_empty()).then(|| author.trim().to_owned()),
        ..Default::default()
    })
}

// Release tags and everything after them.
static NOISE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)(?:^|[ ._\[(-])(?:[0-9]{3,4}p|[248]k|blu[ ._-]?ray|web[ ._-]?(?:dl|rip)|hdtv|remux|x26[45]|hevc)\b.*$",
    )
});

/// Whether a movie file without a year can still name a film. An ID in the
/// name identifies it. A title only goes to a lookup, which asks a person
/// unless the runtime agrees. Cleans the title of release tags on success.
fn yearless_movie(path: &Path, entry: &mut Entry) -> bool {
    static JUNK: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?ix)
              (?:^|[\ ._\-\[(])sample(?:[\ ._\-\])]|$)
            | [\ ._-](?:trailer|teaser|featurette|proof)$
            | ^(?:trailer|teaser|featurette|proof|intro|outro|menu|interviews?|extras?(?:[\ ._-]*[0-9]+)?
                |bonus(?:[\ ._-]*(?:[0-9]+|disc|feature|material))?
                |behind[\ ._-]*the[\ ._-]*scenes.*|making[\ ._-]*of.*|deleted[\ ._-]*scenes?.*
                |rarbg.*|etrg|vts[\ ._-]*[0-9].*|video[\ ._-]*ts.*|title[\ ._-]*t?[0-9]+)$",
        )
    });
    let file = stem(path);
    let plain = video::clean(file);
    if JUNK.is_match(&plain) || JUNK.is_match(file) {
        return false;
    }
    if !video::path_ids(Path::new(name(path))).is_empty() {
        return true;
    }
    let folder = path.parent().map(name).unwrap_or_default();
    let (folder_title, folder_year) = dated(folder);
    let folder_title = video::clean(folder_title);
    // A file in the folder of one film must be that film, not a second video.
    let folder_identifies = folder_year.is_some() || !video::path_ids(Path::new(folder)).is_empty();
    if folder_identifies && !generic(&plain) && !equal_title(&folder_title, &entry.title) {
        return false;
    }
    if !entry.ids.is_empty() {
        return true;
    }
    let mut title = video::clean(&NOISE.replace(&entry.title, ""));
    if entry.part.is_some() {
        static PART: LazyLock<Regex> =
            LazyLock::new(|| pattern(r"(?i)[ ._-]+(?:cd|disc|disk|part)[ ._-]*[0-9]{1,2}$"));
        title = PART.replace(&title, "").into_owned();
    }
    if generic(&title) {
        return false;
    }
    entry.title = title;
    true
}

fn title_key(title: &str) -> String {
    let text = NOISE.replace(title, "");
    let text = video::clean(&text)
        .replace('&', " and ")
        .replace('⅓', "1/3")
        .replace('⅔', "2/3")
        .replace('½', "1/2")
        .replace('¼', "1/4")
        .replace('¾', "3/4");
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn equal_title(left: &str, right: &str) -> bool {
    let left = title_key(left);
    !left.is_empty() && left == title_key(right)
}

/// An anime file whose name gives only an absolute number, with no season in
/// the name or the folder. Only a published order shows where it belongs.
pub(in crate::library) fn absolute_only(path: &str) -> bool {
    let path = Path::new(path);
    path.parent().and_then(video::season_folder).is_none()
        && video::episode(path, true)
            .is_some_and(|(entry, ..)| entry.season.is_none() && entry.absolute.is_some())
}

fn generic(title: &str) -> bool {
    let title = title_key(title);
    matches!(
        title.as_str(),
        "" | "movie"
            | "feature"
            | "video"
            | "main"
            | "unknown"
            | "untitled"
            | "movies"
            | "tv"
            | "anime"
            | "music"
            | "books"
            | "audiobooks"
            | "album"
            | "track"
            | "episode"
            | "series"
            | "show"
            | "specials"
            | "extras"
            | "downloads"
            | "randomdownloads"
            | "unsorted"
            | "misc"
            | "media"
            | "videos"
            | "tvshows"
            | "loosetoplevel"
            | "loosefansubs"
    ) || title.bytes().all(|c| c.is_ascii_digit())
        || title
            .strip_prefix("season")
            .is_some_and(|s| s.bytes().all(|c| c.is_ascii_digit()))
}

fn series_folder(path: &Path) -> Option<&str> {
    path.ancestors().skip(1).map(name).find(|folder| {
        let (title, year) = dated(folder);
        if !generic(title) {
            return true;
        }
        // A bare number or Extras usually names a container. A dated series
        // folder can also be the title, subject to independent file evidence.
        let key = title_key(title);
        year.is_some()
            && (key == "extras" || (!key.is_empty() && key.bytes().all(|c| c.is_ascii_digit())))
    })
}

fn confirmed_series_name(path: &Path, file: Option<&(String, Option<i32>)>, entry: &Entry) -> bool {
    let (Some(folder), Some((file_title, file_year))) = (series_folder(path), file) else {
        return false;
    };
    let (title, year) = dated(folder);
    year.is_some()
        && year == *file_year
        && equal_title(title, file_title)
        && equal_title(title, &entry.title)
}

const CONFLICT: &str = "sidecar_conflict";
const WEAK: &str = "sidecar_unverified";

// Plex and Kodi may append a premiere year to a series name. Only remove
// an exact trailing qualifier corroborated by the independent path year.
fn series_title(value: &str, year: Option<i32>) -> &str {
    let Some(year) = year else { return value };
    value
        .trim()
        .strip_suffix(&format!(" ({year})"))
        .unwrap_or(value)
}

fn episode_series_matches(entry: &Entry, title: &str) -> bool {
    let show = series_title(title, entry.year);
    let local = series_title(&entry.title, entry.year);
    if equal_title(show, local) {
        return true;
    }
    // Episode NFOs sometimes omit a region retained on the parent. Only
    // accept this within a dated, externally identified series.
    entry.year.is_some()
        && !entry.ids.is_empty()
        && [" (US)", " (UK)", " (AU)", " (CA)"].iter().any(|suffix| {
            local
                .strip_suffix(suffix)
                .is_some_and(|name| equal_title(name, show))
        })
}

fn title_matches(hints: &Hints, name: &str) -> bool {
    !generic(name)
        && [&hints.title, &hints.original_title]
            .into_iter()
            .flatten()
            .any(|title| {
                equal_title(title, name)
                    || (hints.kind == "tvshow"
                        && hints.year.is_some()
                        && equal_title(series_title(title, hints.year), name))
            })
}

fn dates_disagree(first: Option<i32>, second: Option<i32>) -> bool {
    first.zip(second).is_some_and(|(a, b)| a != b)
}

fn ids_disagree(base: &Ids, hints: &Hints) -> bool {
    hints
        .ids
        .iter()
        .any(|(key, value)| base.get(key).is_some_and(|id| id != value))
}

fn id_agrees(base: &Ids, hints: &Hints) -> bool {
    hints
        .ids
        .iter()
        .any(|(key, value)| base.get(key) == Some(value))
}

fn video_hints(
    entry: &Entry,
    folder: Option<&str>,
    hints: &Hints,
    kind: &str,
) -> Result<(), &'static str> {
    if hints.kind != kind || ids_disagree(&entry.ids, hints) {
        return Err(CONFLICT);
    }
    // The path names the same record. Spellings, translations and the years of
    // a first showing or a release differ between sources. What Heya decided
    // before has the title that it shows, which no folder needs to have.
    if id_agrees(&entry.ids, hints) || hints.ours {
        return Ok(());
    }
    if dates_disagree(entry.year, hints.year) {
        return Err(CONFLICT);
    }
    let filename_matches = title_matches(hints, &entry.title);
    let has_title = hints.title.is_some() || hints.original_title.is_some();
    let folder_matches = folder.is_some_and(|folder| title_matches(hints, dated(folder).0));
    if filename_matches || (folder_matches && generic(&entry.title)) {
        // A dated folder provides a separate identity. When it differs from
        // the filename, require an original title.
        if folder.is_some_and(|folder| {
            let (title, year) = dated(folder);
            !generic(title)
                && (dates_disagree(entry.year, year)
                    || (year.is_some() && has_title && !folder_matches))
        }) {
            return Err(CONFLICT);
        }
        if !hints.ids.is_empty()
            && !folder_matches
            && !entry.year.zip(hints.year).is_some_and(|(a, b)| a == b)
        {
            return Err(WEAK);
        }
        return Ok(());
    }
    Err(
        if has_title && !generic(&entry.title) && entry.year.is_some() {
            CONFLICT
        } else {
            WEAK
        },
    )
}

fn apply_video(entry: &mut Entry, hints: &Hints) {
    // Accepted for its ID alone, an NFO does not rename the title: that would
    // make another item of it.
    let named = generic(&entry.title) || title_matches(hints, &entry.title);
    if let Some(title) = hints.title.as_ref().filter(|_| named) {
        if hints.kind == "tvshow" && equal_title(series_title(title, entry.year), &entry.title) {
            entry.title = series_title(title, entry.year).to_owned();
        } else {
            entry.title.clone_from(title);
        }
    }
    entry.year = entry.year.or(hints.year);
    entry.ids.extend(hints.ids.clone());
    if hints.plot.is_some()
        || hints.rating_imdb.is_some()
        || !hints.genres.is_empty()
        || !hints.edits.is_empty()
    {
        entry.local = Some(Local {
            overview: hints.plot.clone(),
            genres: hints.genres.clone(),
            rating_imdb: hints.rating_imdb.clone(),
            edits: hints.edits.clone(),
        });
    }
}

fn episodes_in_file(entry: &Entry) -> usize {
    entry.episodes.len().max(entry.absolute.as_slice().len())
}

/// `shows` are the accepted files of the series, which can spell it otherwise
/// than the path.
fn episode_hints(entry: &Entry, hints: &Hints, shows: &[&Hints]) -> Result<(), &'static str> {
    if hints.kind != "episodedetails"
        || dates_disagree(entry.season, hints.season)
        || hints.show_title.as_ref().is_some_and(|title| {
            !hints.ours
                && !episode_series_matches(entry, title)
                && !shows.iter().any(|show| title_matches(show, title))
        })
    {
        return Err(CONFLICT);
    }
    let episodes = if entry.episodes.is_empty() {
        entry.absolute.as_slice()
    } else {
        &entry.episodes
    };
    if hints.episodes.iter().any(|n| !episodes.contains(n))
        || (hints.episodes.len() > 1 && hints.episodes.len() != episodes.len())
    {
        return Err(CONFLICT);
    }
    if hints.episodes.is_empty() || (entry.season.is_some() && hints.season.is_none()) {
        return Err(WEAK);
    }
    Ok(())
}

// A valid episode sidecar can identify a file whose name carries no episode
// number. The series title still comes from the folder.
fn sidecar_episode(path: &Path, sidecars: &Sidecars) -> Option<Entry> {
    let hints = lookup(sidecars, &path.with_extension("nfo"))?;
    let season = hints.season.filter(|n| *n >= 0)?;
    let (title, year) = dated(series_folder(path)?);
    let entry = Entry {
        title: video::clean(title),
        year,
        season: Some(season),
        episodes: hints.episodes.clone(),
        ids: video::path_ids(path),
        ..Default::default()
    };
    let folder = path.parent().and_then(video::season_folder);
    (folder.is_none_or(|n| n == season)
        && entry.episodes.iter().all(|n| *n >= 0)
        && episode_hints(&entry, hints, &[]).is_ok())
    .then_some(entry)
}

fn apply_music(
    entry: &mut Entry,
    path_entry: Option<&Entry>,
    hints: &Hints,
    kind: &str,
) -> Result<(), &'static str> {
    if hints.kind != kind || ids_disagree(&entry.ids, hints) {
        return Err(CONFLICT);
    }
    // The tags name the same record, however the folder spells or dates it.
    let own: &[&str] = if kind == "artist" {
        &["musicbrainz_artist", "itunes_artist"]
    } else {
        &[
            "musicbrainz_album",
            "musicbrainz_release_group",
            "itunes_album",
        ]
    };
    if own.iter().any(|key| {
        let id = hints.ids.get(*key);
        id.is_some() && id == entry.ids.get(*key)
    }) {
        return Ok(());
    }
    let Some(path_entry) = path_entry else {
        return Err(WEAK);
    };
    let creator = path_entry.creator.as_deref().unwrap_or_default();
    if kind == "artist" {
        if !hints.ours && !title_matches(hints, creator) {
            return Err(if hints.title.is_some() && !generic(creator) {
                CONFLICT
            } else {
                WEAK
            });
        }
        // The folder is one artist's, but the tags can credit several, such
        // as a collaboration or two remixers.
        let credit = entry.creator.as_deref().unwrap_or_default();
        if !equal_title(credit, creator)
            && !title_matches(hints, credit)
            && crate::library::pieces(credit).len() > 1
        {
            return Ok(());
        }
        entry.ids.extend(
            hints
                .ids
                .iter()
                .filter(|(k, _)| matches!(k.as_str(), "musicbrainz_artist" | "itunes_artist"))
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        return Ok(());
    }
    let album = path_entry.album.as_deref().unwrap_or_default();
    let owner = hints.album_artist.as_deref().or(hints.artist.as_deref());
    // Heya's own file has the names and the date that people gave them there.
    let owner_differs = !hints.ours
        && owner.is_some_and(|artist| !generic(creator) && !equal_title(artist, creator));
    if !hints.ours && dates_disagree(path_entry.year, hints.year) {
        return Err(CONFLICT);
    }
    if owner_differs {
        static CREDIT: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)\s+(?:and|&|\+)\s+"));
        // An album artist can be one member of a credited collaboration.
        // Require independent evidence for the full credit and release year.
        let corroborated = hints
            .artist
            .as_ref()
            .is_some_and(|name| equal_title(name, creator))
            && CREDIT
                .split(creator)
                .any(|member| owner.is_some_and(|owner| equal_title(member, owner)))
            && path_entry.year.is_some()
            && path_entry.year == hints.year;
        if !corroborated || entry.creator != path_entry.creator {
            return Err(CONFLICT);
        }
    }
    if !hints.ours && !title_matches(hints, album) {
        return Err(if hints.title.is_some() && !generic(album) {
            CONFLICT
        } else {
            WEAK
        });
    }
    if owner_differs {
        entry.creator = owner.map(str::to_owned);
        entry.owner_guessed = false;
    }
    entry.year = entry.year.or(hints.year);
    entry.ids.extend(
        hints
            .ids
            .iter()
            .filter(|(k, _)| {
                matches!(
                    k.as_str(),
                    "musicbrainz_artist"
                        | "musicbrainz_album"
                        | "musicbrainz_release_group"
                        | "itunes_album"
                        | "itunes_artist"
                )
            })
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    Ok(())
}

pub fn identify(
    kind: Kind,
    path: &str,
    sidecars: &Sidecars,
    probe: Option<&Value>,
) -> (Option<Entry>, Option<&'static str>) {
    let path = Path::new(path);
    let path_track = (kind == Kind::Music).then(|| music::track(path)).flatten();
    let mut file_series = None;
    let mut entry = match kind {
        Kind::Movies => video::movie(path),
        Kind::Anime | Kind::Tv => video::episode(path, kind == Kind::Anime)
            .map(|(entry, title, year)| {
                file_series = Some((title, year));
                entry
            })
            .or_else(|| sidecar_episode(path, sidecars))
            .or_else(|| {
                let (entry, title, year) = video::aired(path, kind == Kind::Anime)?;
                file_series = Some((title, year));
                Some(entry)
            }),
        Kind::Music => probe
            .and_then(music::embedded)
            .or_else(|| music::track(path))
            .or_else(|| music::loose(path, probe?)),
        Kind::Books | Kind::Audiobooks => book(path, kind == Kind::Audiobooks),
    };
    let Some(ref mut entry) = entry else {
        return (None, Some("unrecognized_name"));
    };
    let mut issue = None;
    let mut review = |result: Result<(), &'static str>| {
        if let Err(reason) = result
            && (issue.is_none() || reason == CONFLICT)
        {
            issue = Some(reason);
        }
    };
    let own = lookup(sidecars, &path.with_extension("nfo"));
    match kind {
        Kind::Movies => {
            let folder = path.parent().map(name);
            let mut verified = false;
            if let Some(hints) = own.or_else(|| nearby(sidecars, path, "movie.nfo")) {
                let allowed = video_hints(entry, folder, hints, "movie");
                verified = allowed.is_ok();
                if verified {
                    apply_video(entry, hints);
                }
                review(allowed);
            }
            let file_year = dated(stem(path)).1;
            let reliable_folder = folder.is_some_and(|folder| {
                let (name, year) = dated(folder);
                year.is_some() && (generic(stem(path)) || equal_title(name, &entry.title))
            });
            if file_year.is_none() && !reliable_folder && !verified && !yearless_movie(path, entry)
            {
                return (None, issue.or(Some("unrecognized_name")));
            }
        }
        Kind::Tv | Kind::Anime => {
            // Validate both hints against the same independent series evidence.
            let folder = series_folder(path);
            let sources = [
                nearby(sidecars, path, ".plexmatch"),
                nearby(sidecars, path, "tvshow.nfo"),
            ];
            let checked = sources.map(|hints| {
                hints.map(|hints| {
                    let mut allowed = video_hints(entry, folder, hints, "tvshow");
                    // A dated numeric title such as 24 can agree in all three
                    // places. Never override a year, kind or ID conflict.
                    if allowed == Err(WEAK)
                        && generic(&entry.title)
                        && confirmed_series_name(path, file_series.as_ref(), entry)
                        && [&hints.title, &hints.original_title]
                            .into_iter()
                            .flatten()
                            .any(|title| equal_title(title, &entry.title))
                    {
                        allowed = Ok(());
                    }
                    let allowed = allowed.and_then(|()| {
                        let Some((title, year)) = &file_series else {
                            return Ok(());
                        };
                        if (!generic(title)
                            && !title_matches(hints, title)
                            && !equal_title(title, &entry.title))
                            || (entry.season != Some(0) && dates_disagree(entry.year, *year))
                        {
                            return Err(CONFLICT);
                        }
                        Ok(())
                    });
                    (hints, allowed)
                })
            });
            let mut shows = Vec::new();
            for (hints, allowed) in checked.into_iter().flatten() {
                // A second series file may list a different premiere year or
                // omit the region. Ignore that file, including its extra IDs,
                // only when the path and a verified source agree independently.
                if allowed.is_err()
                    && hints.kind == "tvshow"
                    && confirmed_series_name(path, file_series.as_ref(), entry)
                    && !ids_disagree(&entry.ids, hints)
                    && entry
                        .year
                        .zip(hints.year)
                        .is_some_and(|(a, b)| a.abs_diff(b) <= 1)
                    && hints.title.as_deref().is_some_and(|title| {
                        episode_series_matches(entry, title) || title_matches(hints, &entry.title)
                    })
                    && checked.iter().flatten().any(|(other, result)| {
                        result.is_ok()
                            && !ids_disagree(&other.ids, hints)
                            && hints
                                .ids
                                .iter()
                                .filter(|(k, v)| other.ids.get(*k) == Some(*v))
                                .count()
                                >= 2
                    })
                {
                    continue;
                }
                if allowed.is_ok() && !ids_disagree(&entry.ids, hints) {
                    apply_video(entry, hints);
                    shows.push(hints);
                } else {
                    review(allowed.and(Err(CONFLICT)));
                }
            }
            let mut placed = false;
            // A dated name has no number to compare an NFO against.
            if let Some(hints) = own.filter(|_| entry.aired.is_none()) {
                let allowed = episode_hints(entry, hints, &shows);
                placed = allowed.is_ok() && hints.season.is_some();
                if allowed.is_ok() && episodes_in_file(entry) == 1 {
                    if hints.title.is_some() {
                        entry.episode_title.clone_from(&hints.title);
                    }
                    entry.episode_local = Some(Local::plot(hints));
                }
                review(allowed);
            }
            if let Some(hints) = nearby(sidecars, path, "season.nfo") {
                if hints.kind != "season" || dates_disagree(entry.season, hints.season) {
                    // The NFO of the episode names the same season as the path.
                    if !placed {
                        review(Err(CONFLICT));
                    }
                } else if let Some(folder) = path.parent()
                    // Jellyfin names the number <seasonnumber>, so take the
                    // text only from the folder of this season.
                    && video::season_folder(folder).is_some_and(|n| Some(n) == entry.season)
                    && lookup(sidecars, &folder.join("season.nfo")).is_some()
                {
                    entry.season_local = Some(Local::plot(hints));
                }
            }
        }
        Kind::Music => {
            if let (Some(parsed), Some(data)) = (&path_track, probe) {
                music::complete_legacy(entry, parsed, data);
            }
            for (kind, hints) in [
                ("artist", nearby(sidecars, path, "artist.nfo")),
                ("album", nearby(sidecars, path, "album.nfo")),
            ] {
                if let Some(hints) = hints {
                    let allowed = apply_music(entry, path_track.as_ref(), hints, kind);
                    if allowed.is_ok() && !hints.edits.is_empty() {
                        let local = Some(Local::plot(hints));
                        if kind == "album" {
                            entry.season_local = local;
                        } else if path_track.as_ref().is_some_and(|parsed| {
                            // Not a song of somebody else in this folder.
                            parsed.creator.as_deref().is_some_and(|folder| {
                                equal_title(folder, entry.creator.as_deref().unwrap_or_default())
                            })
                        }) {
                            entry.local = local;
                        }
                    }
                    review(allowed);
                }
            }
        }
        Kind::Books | Kind::Audiobooks => {
            if kind == Kind::Books
                && let Some(data) = probe
            {
                // Prefer a structured library path over embedded data from shared sample files.
                if entry.creator.is_none() && entry.year.is_none() {
                    if let Some(title) = data["title"].as_str().filter(|s| !s.trim().is_empty()) {
                        entry.title = title.to_owned();
                    }
                    entry.creator = data["author"].as_str().map(str::to_owned);
                    entry.year = data["year"]
                        .as_str()
                        .or_else(|| data["date"].as_str())
                        .and_then(|s| s.get(..4)?.parse().ok());
                }
            }
        }
    }
    if entry.title.trim().is_empty()
        || (matches!(kind, Kind::Tv | Kind::Anime)
            && generic(&entry.title)
            && !confirmed_series_name(path, file_series.as_ref(), entry))
    {
        return (None, issue.or(Some("unrecognized_name")));
    }
    (Some(std::mem::take(entry)), issue)
}

/// Whether the name of a folder says that it holds one season.
#[cfg(unix)]
pub(super) fn season_folder(path: &Path) -> bool {
    video::season_folder(path).is_some()
        || path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("specials"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn movie_nfo_needs_independent_evidence() {
        let path = "Batman Returns (1992)/Batman.Returns.1992.1080p.mkv";
        for (xml, issue, title, id) in [
            (
                "<movie><title>The Boondock Saints</title><year>1999</year><tmdbid>8374</tmdbid></movie>",
                Some(CONFLICT),
                "Batman Returns",
                None,
            ),
            (
                "<movie><title>Batman Returns</title><year>1992</year><tmdbid>364</tmdbid></movie>",
                None,
                "Batman Returns",
                Some("364"),
            ),
            (
                "<movie><title>Batman vender tilbage</title><originaltitle>Batman Returns</originaltitle><year>1992</year><tmdbid>364</tmdbid></movie>",
                None,
                "Batman vender tilbage",
                Some("364"),
            ),
            (
                "<movie><tmdbid>8374</tmdbid></movie>",
                Some(WEAK),
                "Batman Returns",
                None,
            ),
            (
                "<tvshow><title>Batman Returns</title><year>1992</year><tmdbid>364</tmdbid></tvshow>",
                Some(CONFLICT),
                "Batman Returns",
                None,
            ),
            ("<movie>", None, "Batman Returns", None),
        ] {
            let sidecars = super::super::sidecar::parse(xml, false)
                .map(|hints| HashMap::from([("Batman Returns (1992)/movie.nfo".into(), hints)]))
                .unwrap_or_default();
            let (entry, actual_issue) = identify(Kind::Movies, path, &sidecars, None);
            let entry = entry.unwrap();
            assert_eq!(actual_issue, issue, "{xml}");
            assert_eq!(entry.title, title, "{xml}");
            assert_eq!(entry.ids.get("tmdb").map(String::as_str), id, "{xml}");
        }
        let hints = super::super::sidecar::parse(
            "<movie><title>Batman Returns</title><year>1992</year><tmdbid>364</tmdbid></movie>",
            false,
        )
        .unwrap();
        let (entry, issue) = identify(
            Kind::Movies,
            "Batman Returns (1992) {tmdb-8374}/main.mkv",
            &HashMap::from([("Batman Returns (1992) {tmdb-8374}/movie.nfo".into(), hints)]),
            None,
        );
        assert_eq!(issue, Some(CONFLICT));
        assert_eq!(entry.unwrap().ids["tmdb"], "8374");
    }

    #[test]
    fn heyas_own_music_files_bring_edits_back() {
        let song = "Quiet Band/First Light (2001)/01 - Dawn.flac";
        let read = |xml: &str, edits: &[&str]| {
            let mut hints = super::super::sidecar::parse(xml, false).unwrap();
            hints.ours = !edits.is_empty();
            hints.edits = edits.iter().map(|edit| (*edit).to_owned()).collect();
            hints
        };
        let artist = "<artist><name>The Quiet Band</name></artist>";
        let album = "<album><title>First Light Again</title><year>2002</year></album>";
        let files = |artist, album| {
            HashMap::from([
                ("Quiet Band/artist.nfo".to_owned(), artist),
                ("Quiet Band/First Light (2001)/album.nfo".to_owned(), album),
            ])
        };
        let (name, title) = ("title=The Quiet Band", "title=First Light Again");
        let ours = files(read(artist, &[name]), read(album, &[title]));
        let (entry, issue) = identify(Kind::Music, song, &ours, None);
        let entry = entry.unwrap();
        assert_eq!(issue, None);
        // The song stays where its folder puts it. Only the edits come along.
        assert_eq!(entry.creator.as_deref(), Some("Quiet Band"));
        assert_eq!(entry.album.as_deref(), Some("First Light"));
        assert_eq!(entry.year, Some(2001));
        assert_eq!(entry.local.unwrap().edits, [name]);
        assert_eq!(entry.season_local.unwrap().edits, [title]);

        // The same files from another program are about something else.
        let theirs = files(read(artist, &[]), read(album, &[]));
        let (entry, issue) = identify(Kind::Music, song, &theirs, None);
        let entry = entry.unwrap();
        assert_eq!(issue, Some(CONFLICT));
        assert!(entry.local.is_none() && entry.season_local.is_none());
    }

    #[test]
    fn an_id_in_the_path_settles_other_spellings_and_years() {
        for (folder, xml, title, year, issue) in [
            (
                "Les Miserables (2012) {imdb-tt1707386}",
                "<movie><title>Les Misérables: Le Film</title><year>2012</year><imdbid>tt1707386</imdbid><tmdbid>82695</tmdbid></movie>",
                "Les Miserables",
                2012,
                None,
            ),
            (
                "Black Hawk Down (2001) {imdb-tt0265086}",
                "<movie><title>Black Hawk Down</title><year>2002</year><imdbid>tt0265086</imdbid></movie>",
                "Black Hawk Down",
                2001,
                None,
            ),
            // The same name and year with another ID is another film.
            (
                "Black Hawk Down (2001) {imdb-tt0265086}",
                "<movie><title>Black Hawk Down</title><year>2001</year><imdbid>tt0000001</imdbid></movie>",
                "Black Hawk Down",
                2001,
                Some(CONFLICT),
            ),
            // Without an ID in the path, another year stays a conflict.
            (
                "Black Hawk Down (2001)",
                "<movie><title>Black Hawk Down</title><year>2002</year><imdbid>tt0265086</imdbid></movie>",
                "Black Hawk Down",
                2001,
                Some(CONFLICT),
            ),
        ] {
            let hints = super::super::sidecar::parse(xml, false).unwrap();
            let name = folder.split(" {").next().unwrap();
            let (entry, found) = identify(
                Kind::Movies,
                &format!("{folder}/{name}.mkv"),
                &HashMap::from([(format!("{folder}/movie.nfo"), hints)]),
                None,
            );
            let entry = entry.unwrap();
            assert_eq!(found, issue, "{xml}");
            assert_eq!((&entry.title[..], entry.year), (title, Some(year)), "{xml}");
        }
    }

    #[test]
    fn an_accepted_series_file_names_the_show_for_its_episodes() {
        let folder = "Red Mask (1995) {tvdb-77}";
        let path = format!("{folder}/Season 02/Red Mask (1995) - S02E03.mkv");
        let parse = |xml: &str| super::super::sidecar::parse(xml, false).unwrap();
        let episode = "<episodedetails><title>Dawn</title><showtitle>Red Mask: The Animated Series</showtitle><season>2</season><episode>3</episode></episodedetails>";
        let mut files = HashMap::from([
            (
                format!("{folder}/Season 02/red mask (1995) - s02e03.nfo"),
                parse(episode),
            ),
            // It counts seasons in another way than the path and the episode.
            (
                format!("{folder}/Season 02/season.nfo"),
                parse("<season><seasonnumber>5</seasonnumber></season>"),
            ),
        ]);
        let files_with_keys = |files: &HashMap<String, Hints>| -> Sidecars {
            files
                .iter()
                .map(|(path, hints)| (fold_name(path), hints.clone()))
                .collect()
        };
        let issue = |files: &Sidecars| identify(Kind::Tv, &path, files, None).1;
        assert_eq!(issue(&files_with_keys(&files)), Some(CONFLICT));
        files.insert(
            format!("{folder}/tvshow.nfo"),
            parse(
                "<tvshow><title>Red Mask: The Animated Series</title><tvdbid>77</tvdbid></tvshow>",
            ),
        );
        let files = files_with_keys(&files);
        assert_eq!(issue(&files), None);
        let entry = identify(Kind::Tv, &path, &files, None).0.unwrap();
        assert_eq!(entry.title, "Red Mask");
        assert_eq!(entry.episode_title.as_deref(), Some("Dawn"));
    }

    #[test]
    fn episode_sidecar_cannot_supply_a_series_identity() {
        let cases = [
            (
                "<episodedetails><title>Pilot</title><season>1</season><episode>2</episode><tmdbid>999</tmdbid></episodedetails>",
                None,
                Some("Pilot"),
            ),
            (
                "<episodedetails><title>Wrong episode</title><season>1</season><episode>3</episode></episodedetails>",
                Some(CONFLICT),
                None,
            ),
            (
                "<episodedetails><title>Weak</title></episodedetails>",
                Some(WEAK),
                None,
            ),
        ];
        for (xml, issue, title) in cases {
            let hints = super::super::sidecar::parse(xml, false).unwrap();
            let (entry, reason) = identify(
                Kind::Tv,
                "Twin Peaks (1990)/Season 01/Twin.Peaks.S01E02.mkv",
                &HashMap::from([(
                    "Twin Peaks (1990)/Season 01/twin.peaks.s01e02.nfo".into(),
                    hints,
                )]),
                None,
            );
            let entry = entry.unwrap();
            assert_eq!(reason, issue);
            assert_eq!(entry.title, "Twin Peaks");
            assert_eq!(entry.episode_title.as_deref(), title);
            assert!(entry.ids.is_empty());
        }
    }

    #[test]
    fn authors_and_chapters() {
        let path = Path::new("J.R.R. Tolkien/The Hobbit (1937)/Part 2.mp3");
        let entry = book(path, true).unwrap();
        assert_eq!(entry.creator.as_deref(), Some("J.R.R. Tolkien"));
        assert_eq!(
            (entry.title.as_str(), entry.year, entry.part),
            ("The Hobbit", Some(1937), Some(2))
        );
        let entry = book(
            Path::new("Frank Herbert/Dune (1965)/Dune - Frank Herbert.epub"),
            false,
        )
        .unwrap();
        assert_eq!(entry.creator.as_deref(), Some("Frank Herbert"));
        assert_eq!(entry.title, "Dune");
    }
}
