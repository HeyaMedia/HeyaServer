use super::super::sidecar::Hints;
use super::{Entry, Path, Value, stem};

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

#[cfg(test)]
mod tests {
    use super::*;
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
}
