use super::{Entry, Hints, LazyLock, Path, Regex, Value, dated, name, pattern, stem};

fn number(value: &Value) -> Option<i32> {
    value
        .as_str()?
        .split('/')
        .next()?
        .trim()
        .parse()
        .ok()
        .filter(|n| *n > 0)
}

pub(super) fn embedded(probe: &Value) -> Option<Entry> {
    // Vorbis comments can be on the audio stream. ID3 and MP4 tags are
    // usually on the container. FFprobe preserves the original key casing.
    let audio = probe["streams"]
        .as_array()
        .and_then(|streams| streams.iter().find(|s| s["codec_type"] == "audio"));
    let mut tags = serde_json::Map::new();
    for source in [audio.map(|s| &s["tags"]), Some(&probe["format"]["tags"])]
        .into_iter()
        .flatten()
    {
        if let Some(fields) = source.as_object() {
            for (key, value) in fields {
                tags.insert(key.to_ascii_lowercase(), value.clone());
            }
        }
    }
    // Fill container-specific gaps (notably ID3 UFID and MP4 freeform
    // MusicBrainz atoms) without replacing the credited display string.
    let rich = &probe["music"]["tags"];
    for (field, key) in [
        ("title", "title"),
        ("artist", "artist"),
        ("albumartist", "album_artist"),
        ("album", "album"),
        ("tracknumber", "track"),
        ("discnumber", "disc"),
        ("date", "date"),
        ("year", "date"),
        ("releasedate", "date"),
    ] {
        if let Some(value) = rich[field][0].as_str() {
            tags.entry(key).or_insert_with(|| Value::from(value));
        }
    }
    // A repeated identifier is not necessarily a single artist. Never use
    // just the first one or turn a release-track ID into a recording ID.
    for field in [
        "musicbrainz_albumartistid",
        "musicbrainz_artistid",
        "musicbrainz_albumid",
        "musicbrainz_releasegroupid",
        "musicbrainz_trackid",
    ] {
        if let Some(values) = rich[field].as_array() {
            let first = values.first().and_then(Value::as_str);
            let one = first
                .filter(|id| values.iter().all(|v| v.as_str() == Some(id)))
                .and_then(|id| uuid::Uuid::parse_str(id.trim()).ok())
                .filter(|id| !id.is_nil());
            tags.insert(
                field.into(),
                Value::from(one.map(|id| id.to_string()).unwrap_or_default()),
            );
        }
    }
    let tags = Value::Object(tags);
    let mut hints = Hints::default();
    let mut album_artist_id = None;
    let mut track_artist_id = None;
    for (key, value) in tags.as_object()? {
        if let Some(value) = value.as_str() {
            match key.replace(['_', ' '], "").as_str() {
                "musicbrainzalbumartistid" => album_artist_id = Some(value),
                "musicbrainzartistid" => track_artist_id = Some(value),
                _ => hints.field(key, value),
            }
        }
    }
    // The catalog groups tracks by album artist. A guest's recording credit
    // cannot identify that artist. Keep multi-credit tags in the raw probe.
    let same_artist = hints.album_artist.as_ref().is_none_or(|album| {
        hints
            .artist
            .as_ref()
            .is_some_and(|track| album.eq_ignore_ascii_case(track))
    });
    let owner = album_artist_id.or(track_artist_id.filter(|_| same_artist));
    if let Some(id) = owner
        .and_then(|s| uuid::Uuid::parse_str(s.trim()).ok())
        .filter(|id| !id.is_nil())
    {
        hints
            .ids
            .insert("musicbrainz_artist".into(), id.to_string());
    }
    let track = number(&tags["track"]);
    // A generic encoder title and album are weak evidence without a track or an ID.
    if track.is_none() && hints.ids.is_empty() {
        return None;
    }
    Some(Entry {
        title: hints.title?,
        year: hints.year,
        owner_guessed: hints.album_artist.is_none(),
        creator: Some(hints.album_artist.or_else(|| hints.artist.clone())?),
        artist: hints.artist,
        album: Some(tags["album"].as_str()?.to_owned()),
        track,
        disc: number(&tags["disc"]).or(Some(1)),
        ids: hints.ids,
        ..Default::default()
    })
}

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

/// A loose, tagged file can have neither an album folder nor a numbered
/// slot. Require the filename to corroborate its title before using it.
pub(super) fn loose(path: &Path, probe: &Value) -> Option<Entry> {
    let tags = &probe["music"]["tags"];
    let text = |key: &str| {
        tags[key][0]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
    };
    let title = text("title")?;
    let creator = text("albumartist").or_else(|| text("artist"))?;
    if super::generic(title) || super::generic(creator) {
        return None;
    }
    let file = stem(path);
    let name = file
        .split_once(" - ")
        .filter(|(prefix, _)| {
            prefix.parse::<u16>().is_ok()
                || prefix.eq_ignore_ascii_case(creator)
                || text("artist").is_some_and(|artist| prefix.eq_ignore_ascii_case(artist))
        })
        .map_or(file, |(_, name)| name);
    if !super::equal_title(name, title) {
        return None;
    }
    let mut hints = Hints::default();
    if let Some(date) = text("date").or_else(|| text("year")) {
        hints.field("date", date);
    }
    Some(Entry {
        title: title.into(),
        creator: Some(creator.into()),
        artist: text("artist").map(String::from),
        album: text("album").map(String::from),
        disc: number(&tags["discnumber"][0]),
        track: number(&tags["tracknumber"][0]),
        year: hints.year,
        ..Default::default()
    })
}

static DISC: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^(?:disc|disk|cd)\s*([0-9]+)$"));

/// Where a song lies: its album folder, the artist folder above it, and the
/// artist that they name.
pub(in crate::library) struct Folders {
    pub album: String,
    pub artist: String,
    pub name: String,
}

pub(in crate::library) fn folders(path: &str) -> Option<Folders> {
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
    fn extended_tags_complete_identities_without_changing_the_credit() {
        let first = "11111111-1111-4111-8111-111111111111";
        let second = "22222222-2222-4222-8222-222222222222";
        let mut probe = serde_json::json!({"format":{"tags":{"artist":"A feat. B"}},
            "music":{"tags":{"title":["A song"], "artist":["A","B"], "album":["Record"],
            "tracknumber":["4"],"discnumber":["2"], "musicbrainz_trackid":[first],
            "musicbrainz_releasetrackid":[second], "musicbrainz_artistid":[first,second]}}});
        let item = embedded(&probe).unwrap();
        assert_eq!(item.artist.as_deref(), Some("A feat. B"));
        assert_eq!((item.track, item.disc), (Some(4), Some(2)));
        assert_eq!(item.ids["musicbrainz_track"], first);
        assert!(!item.ids.contains_key("musicbrainz_artist"));
        probe["music"]["tags"]["musicbrainz_trackid"] = Value::Null;
        assert!(
            !embedded(&probe)
                .unwrap()
                .ids
                .contains_key("musicbrainz_track")
        );
    }

    #[test]
    fn loose_track_needs_an_artist_and_a_matching_filename() {
        let probe = serde_json::json!({"music":{"tags":{
            "title":["Rain (Remix)"],"artist":["Guest & Band"],"albumartist":["Band"],
            "tracknumber":["00"],"date":["2023"]
        }}});
        let entry = loose(Path::new("00 - Rain (Remix).flac"), &probe).unwrap();
        assert_eq!(entry.creator.as_deref(), Some("Band"));
        assert_eq!(entry.artist.as_deref(), Some("Guest & Band"));
        assert!(entry.album.is_none() && entry.track.is_none());
        assert!(loose(Path::new("00 - Another track.flac"), &probe).is_none());
    }

    #[test]
    fn album_artist_id_wins_over_the_guest_list() {
        let owner = "11111111-1111-4111-8111-111111111111";
        let guest = "22222222-2222-4222-8222-222222222222";
        let mut probe = serde_json::json!({"format":{"tags":{
            "TITLE":"Example", "ALBUM":"Dawn", "TRACK":"1",
            "ALBUM_ARTIST":"Solo", "ARTIST":"Solo & Guest",
            "MUSICBRAINZ_ALBUMARTISTID":owner, "MUSICBRAINZ_ARTISTID":format!("{owner};{guest}")
        }}});
        let item = embedded(&probe).unwrap();
        assert_eq!(item.ids["musicbrainz_artist"], owner);
        assert_eq!(item.artist.as_deref(), Some("Solo & Guest"));
        probe["format"]["tags"]["MUSICBRAINZ_ALBUMARTISTID"] = Value::Null;
        probe["format"]["tags"]["MUSICBRAINZ_ARTISTID"] = guest.into();
        assert!(
            !embedded(&probe)
                .unwrap()
                .ids
                .contains_key("musicbrainz_artist")
        );
        probe["format"]["tags"]["ARTIST"] = "Solo".into();
        probe["format"]["tags"]["MUSICBRAINZ_ARTISTID"] = owner.into();
        assert_eq!(embedded(&probe).unwrap().ids["musicbrainz_artist"], owner);
        probe["format"]["tags"]["MUSICBRAINZ_ALBUMARTISTID"] = format!("{owner};{guest}").into();
        assert!(
            !embedded(&probe)
                .unwrap()
                .ids
                .contains_key("musicbrainz_artist")
        );
    }

    #[test]
    fn stream_tags_are_case_insensitive() {
        let probe = serde_json::json!({"streams":[{"codec_type":"audio","tags":{
            "TITLE":"Takk", "ALBUM":"Live", "ARTIST":"Example", "TRACK":"4/10", "DISC":"2/2"
        }}]});
        let item = embedded(&probe).unwrap();
        assert_eq!(
            (item.title.as_str(), item.track, item.disc),
            ("Takk", Some(4), Some(2))
        );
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
