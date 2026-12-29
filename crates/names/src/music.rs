use super::{Entry, LazyLock, Path, Regex, Value, dated, name, pattern, stem};

/// ID3v1 stores 30 bytes of title and has no disc field. A numbered
/// filename may complete the exact prefix. Never rewrite the probe or file.
pub(super) fn complete_legacy(entry: &mut Entry, path: &Entry, probe: &Value) {
    let Some(formats) = probe["music"]["formats"].as_array() else {
        return;
    };
    if !formats.iter().any(|f| f == "id3v1")
        || formats.iter().any(|f| f == "id3v2")
        || entry.track.is_none()
        || entry.track != path.track
        || entry.album != path.album
    {
        return;
    }
    if entry.title.is_ascii()
        && entry.title.len() == 30
        && path.title.len() > entry.title.len()
        && path.title.len() <= 256
        && path.title.starts_with(&entry.title)
        && !path.title.chars().any(char::is_control)
    {
        entry.title.clone_from(&path.title);
    }
    if entry.title == path.title
        && path.disc.is_some_and(|d| d > 1)
        && entry.disc == Some(1)
        && ![&probe["music"]["tags"], &probe["format"]["tags"]]
            .iter()
            .filter_map(|tags| tags.as_object())
            .flat_map(|tags| tags.keys())
            .any(|k| k.eq_ignore_ascii_case("disc") || k.eq_ignore_ascii_case("discnumber"))
    {
        entry.disc = path.disc;
    }
}

static DISC: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^(?:disc|disk|cd)\s*([0-9]+)$"));

/// Where a song lies: its album folder, the artist folder above it, and the
/// artist that they name.
pub struct Folders {
    pub album: String,
    pub artist: String,
    pub name: String,
}

pub fn folders(path: &str) -> Option<Folders> {
    let path = Path::new(path);
    let mut album = path.parent()?;
    if DISC.is_match(name(album)) {
        album = album.parent()?;
    }
    let artist = album.parent()?.to_str().filter(|dir| !dir.is_empty())?;
    let creator = track(path)?.creator?;
    (!super::generic(&creator)).then(|| Folders {
        album: album.to_string_lossy().into_owned(),
        artist: artist.to_owned(),
        name: creator.trim().to_owned(),
    })
}

pub fn track(path: &Path) -> Option<Entry> {
    // Two folder habits that are common beyond one library: "Artist - type -
    // year - Title" of download managers, and the names of release groups.
    // Folders are read only when the tags do not name the song.
    static ALBUM: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)^(.+) - (?:album|ep|single|compilation|live|soundtrack) - ([12][0-9]{3}) - (.+)$",
        )
    });
    static SCENE: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)^(?:\[[^\]]+\][ ._-]*)?(.+?) - (.+?)(?:[-_]\([a-z0-9-]+\))?[-_.](?:single|ep|album)[-_.].*?[-_.]((?:19|20)[0-9]{2})(?:[-_.].*)?$",
        )
    });
    static YEAR_FIRST: LazyLock<Regex> = LazyLock::new(|| pattern(r"^([12][0-9]{3}) - (.+)$"));
    static TRACK: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)^([0-9]{1,4}|[a-z][0-9]{1,2})[ ._-]+(.+)$"));

    static DISC_TRACK: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"^([0-9]{1,2})-([0-9]{2,3}) - (.+)$"));
    let mut parent = path.parent()?;
    let disc = DISC.captures(name(parent)).and_then(|c| c[1].parse().ok());
    if disc.is_some() || name(parent).eq_ignore_ascii_case("bonus disc") {
        parent = parent.parent()?;
    }
    // A folder that names artist, year and title is an album by itself. What
    // lies in a folder below it belongs to it, whatever that one is called.
    let album_folder = |folder: &str| ALBUM.is_match(folder) || SCENE.is_match(folder);
    if !album_folder(name(parent))
        && let Some(above) = parent.parent()
        && album_folder(name(above))
    {
        parent = above;
    }
    let folder = name(parent);
    let artist_dir = name(parent.parent().unwrap_or(Path::new("")));
    let mut creator = artist_dir.split(" (").next()?.to_owned();
    let (album, year) = if let Some(c) = ALBUM.captures(folder) {
        creator = c[1].to_owned();
        (c[3].to_owned(), c[2].parse().ok())
    } else if let Some(c) = SCENE.captures(folder) {
        creator = c[1].to_owned();
        (c[2].to_owned(), c[3].parse().ok())
    } else if let Some(c) = YEAR_FIRST.captures(folder) {
        (c[2].to_owned(), c[1].parse().ok())
    } else {
        let (raw, year) = dated(folder);
        let album = match raw.split_once(" - ") {
            Some((artist, title)) => {
                creator = artist.to_owned();
                title
            }
            None => raw,
        };
        (album.to_owned(), year)
    };
    // Release folders can end in where the files came from. Capitals joined by
    // a hyphen or underscore, so that a title such as "Spider-Web" stays.
    static SOURCE: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"^(.*[^-_ ])[-_](?:WEB|CD|CDM|CDS)$"));
    let album = SOURCE
        .captures(&album)
        .map_or(album.clone(), |c| c[1].to_owned());
    if creator.is_empty() || album.is_empty() {
        return None;
    }
    let file = stem(path);
    let mut title = file.to_owned();
    let mut track = None;
    let mut disc = disc.unwrap_or(1);
    if let Some(c) = DISC_TRACK.captures(file)
        && let (Ok(d), Ok(n)) = (c[1].parse::<i32>(), c[2].parse::<i32>())
        && d > 0
        && n > 0
    {
        disc = d;
        track = Some(n);
        title = c[3].replace('_', " ");
    } else if let Some(c) = TRACK.captures(file) {
        title = c[2].replace('_', " ");
        if let Ok(n) = c[1].parse::<i32>() {
            if c[1].len() == 4 && n >= 100 {
                disc = n / 100;
                track = Some(n % 100);
            } else {
                track = Some(n);
            }
        }
    }
    let mut artist = creator.clone();
    if let Some((credit, song)) = title.split_once(" - ")
        && (creator.eq_ignore_ascii_case("various artists")
            || credit.eq_ignore_ascii_case(&creator))
    {
        artist = credit.to_owned();
        title = song.to_owned();
    } else if !title.contains(" - ")
        && file.contains('_')
        && let Some((_, song)) = title.split_once('-')
    {
        title = song.to_owned();
    }
    Some(Entry {
        title,
        year,
        creator: Some(creator),
        artist: Some(artist),
        album: Some(album),
        disc: Some(disc),
        track,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn any_folder_inside_an_album_folder_belongs_to_the_album() {
        let album = "/m/Daft Punk/Daft Punk - Album - 2001 - Discovery";
        for inner in ["alternative quality", "Scans and more", "CD2"] {
            let path = format!("{album}/{inner}/01 - One More Time.flac");
            let read = track(Path::new(&path)).unwrap();
            assert_eq!(read.creator.as_deref(), Some("Daft Punk"), "{inner}");
            assert_eq!(read.album.as_deref(), Some("Discovery"), "{inner}");
            assert_eq!(read.year, Some(2001), "{inner}");
        }
        // An album folder inside another one is its own album.
        let path = format!("{album}/Daft Punk - Single - 2000 - One More Time/01 - A.flac");
        let read = track(Path::new(&path)).unwrap();
        assert_eq!(read.album.as_deref(), Some("One More Time"));
    }

    #[test]
    fn track_and_album_artists_stay_distinct() {
        let e = track(Path::new("Various Artists/Various Artists - Compilation - 1996 - Trainspotting/0101 - Iggy Pop - Lust for Life.flac")).unwrap();
        assert_eq!(e.artist.as_deref(), Some("Iggy Pop"));
        assert_eq!(e.creator.as_deref(), Some("Various Artists"));
        assert_eq!(
            (e.title.as_str(), e.disc, e.track),
            ("Lust for Life", Some(1), Some(1))
        );
    }
}
