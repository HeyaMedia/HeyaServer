//! The recording that a file holds, when its record is part of a DJ mix or the
//! same version at another length. A length that fits proves little: many songs
//! are called `Intro`. So the file has to name a version that the recording
//! has too, or else the record has to say that it is a cut of the song.

use super::{super::storefront::plain, parts, rules::File};
use heya_metadata_client::api::RecordingVersion;
use std::collections::BTreeSet;

/// How far the record is off before a tag can be wrong: both must hold.
const FAR_MS: i64 = 10_000;
const FAR_PART: i64 = 10;
/// Lengths of one take.
const NEAR_MS: i64 = 3_000;
/// Two entries of one recording differ by no more than this.
const TWICE_MS: i64 = 1_500;
/// Words that make a bracket a version and not a subtitle.
const VERSIONS: [&str; 17] = [
    "remixed",
    "remixes",
    "rmx",
    "edit",
    "version",
    "dub",
    "vip",
    "bootleg",
    "rework",
    "reconstruction",
    "instrumental",
    "acoustic",
    "demo",
    "flip",
    "refix",
    "extended",
    "radio",
];
/// A recording that says one of these, where the file does not, is another one.
const OTHERS: [&str; 15] = [
    "part of",
    "dj mix",
    "live",
    "instrumental",
    "karaoke",
    "a cappella",
    "acapella",
    "a capella",
    "demo",
    "acoustic",
    "cover",
    "session",
    "rehearsal",
    "interview",
    "video",
];

/// Words that make a bracket of an album's title another album.
const SOUNDS: [&str; 4] = ["live", "acoustic", "instrumental", "demos"];

/// The words of a text, each between spaces.
fn words(text: &str) -> String {
    let mut words = String::from(" ");
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        words.extend(word.chars().flat_map(char::to_lowercase));
        words.push(' ');
    }
    words
}

fn says(text: &str, phrase: &str) -> bool {
    text.contains(&format!(" {phrase} "))
}

/// Whether a text names a version, such as a remix.
fn names_version(text: &str) -> bool {
    words(text)
        .split(' ')
        .any(|word| word.ends_with("mix") || VERSIONS.contains(&word))
}

fn versions(title: &str) -> BTreeSet<String> {
    parts(title).1.iter().map(|name| plain(name)).collect()
}

/// Titles, versions and note of a recording as one entry of it has them.
fn entry(one: &RecordingVersion) -> (String, String) {
    (
        plain(&one.title),
        plain(one.disambiguation.as_deref().unwrap_or_default()),
    )
}

/// Join the entries of each recording, as one can be entered more than once.
pub(super) fn joined(mut found: Vec<&RecordingVersion>) -> Vec<Vec<&RecordingVersion>> {
    found.sort_by_cached_key(|one| (entry(one), one.length_ms, one.id));
    let mut takes: Vec<Vec<&RecordingVersion>> = Vec::new();
    for one in found {
        let same = |last: &&RecordingVersion| {
            entry(last) == entry(one)
                && last
                    .length_ms
                    .zip(one.length_ms)
                    .is_some_and(|(a, b)| b - a <= TWICE_MS)
        };
        match takes.last_mut() {
            Some(take) if take.last().is_some_and(same) => take.push(one),
            _ => takes.push(vec![one]),
        }
    }
    takes
}

/// An album's title without the brackets at its end, and those of them that say
/// what it sounds like. "(Deluxe)" is the same album, "(Remixes)" is another.
fn album(title: &str) -> (String, BTreeSet<String>) {
    let mut stem = title.trim();
    let mut sounds = BTreeSet::new();
    loop {
        let open = match stem.chars().last() {
            Some(')') => stem.rfind('('),
            Some(']') => stem.rfind('['),
            _ => None,
        };
        let Some(at) = open.filter(|at| !stem[..*at].trim().is_empty()) else {
            return (plain(stem), sounds);
        };
        let sound = words(&stem[at..]).split(' ').any(|word| {
            word.ends_with("mix") || word.starts_with("remix") || SOUNDS.contains(&word)
        });
        if sound {
            sounds.insert(plain(&stem[at..]));
        }
        stem = stem[..at].trim_end();
    }
}

/// Whether a recording is on an album with this title.
pub(super) fn on_album(one: &RecordingVersion, title: &str) -> bool {
    let wanted = album(title);
    one.albums.iter().any(|a| album(a) == wanted)
}

/// The same, where the titles need only agree before a dash or a bracket.
pub(super) fn near_album(one: &RecordingVersion, title: &str) -> bool {
    let wanted = plain(parts(title).0);
    on_album(one, title) || one.albums.iter().any(|a| plain(parts(a).0) == wanted)
}

/// Where a recording stands: on the compared edition of the file's album, and on
/// an album with its title. The second is not known of each recording.
#[derive(Clone, Copy)]
pub(super) struct Place {
    pub listed: bool,
    pub titled: Option<bool>,
}

/// Whether a song would leave the album of its file. What is not known speaks
/// against the move.
pub(super) fn leaves(from: Place, to: Place) -> bool {
    let stays = to.listed || to.titled == Some(true);
    !stays && (from.listed || from.titled != Some(false))
}

/// The one take of the song that the file names. Of several entries, one on
/// an album with the title of the file's album comes first.
pub(super) fn take<'a>(
    file: &File,
    others: &'a [RecordingVersion],
) -> Option<&'a RecordingVersion> {
    let off = (file.duration_ms - file.record_ms).abs();
    let ours = words(&format!("{} {}", file.title, file.album));
    let record = words(&format!("{} {}", file.record_title, file.record_note));
    if off < FAR_MS
        || off * FAR_PART < file.record_ms
        || file.concert
        || says(&ours, "live")
        || says(&record, "live")
    {
        return None;
    }
    let part = says(&record, "part of") || says(&record, "dj mix");
    let wanted = versions(file.title);
    let (stem, _) = parts(file.title);
    let named = !wanted.is_empty() && names_version(file.title.trim().get(stem.len()..)?);
    if !part && !named && !(wanted.is_empty() && says(&record, "extended")) {
        return None;
    }
    // On the single of a remix, a bare title can be that remix.
    let (single, mixes) = parts(file.album);
    if wanted.is_empty()
        && plain(single) == plain(stem)
        && mixes.iter().any(|name| name.ends_with("mix"))
    {
        return None;
    }
    let fitting = others
        .iter()
        .filter(|one| {
            let note = one.disambiguation.as_deref().unwrap_or_default();
            let theirs = words(&format!("{} {note}", one.title));
            let mut has = versions(&one.title);
            if names_version(note) {
                has.insert(plain(note));
            }
            one.length_ms
                .is_some_and(|ms| (ms - file.duration_ms).abs() <= NEAR_MS)
                && plain(parts(&one.title).0) == plain(stem)
                && has == wanted
                && OTHERS
                    .iter()
                    .all(|word| !says(&theirs, word) || says(&ours, word))
        })
        .collect();
    let takes = joined(fitting);
    let [only] = takes.as_slice() else {
        return None;
    };
    only.iter()
        .copied()
        .max_by_key(|one| (on_album(one, file.album), one.albums.len(), one.id))
}

#[cfg(test)]
mod tests {
    use super::{File, Place, RecordingVersion, joined, leaves, near_album, on_album, take};

    fn other(title: &str, note: &str, length_ms: i64) -> RecordingVersion {
        RecordingVersion {
            title: title.into(),
            disambiguation: Some(note.into()).filter(|note: &String| !note.is_empty()),
            length_ms: Some(length_ms),
            ..Default::default()
        }
    }

    fn file<'a>(title: &'a str, record: &'a str, note: &'a str) -> File<'a> {
        File {
            title,
            album: "Out of Control",
            duration_ms: 428_000,
            record_title: record,
            record_note: note,
            record_ms: 310_000,
            concert: false,
        }
    }

    /// Which of the recordings is taken.
    fn at(file: &File, found: &[RecordingVersion]) -> Option<usize> {
        let one = take(file, found)?;
        found.iter().position(|other| std::ptr::eq(other, one))
    }

    const PART: &str = "part of “Playa, Vol. 3” DJ‐mix";

    #[test]
    fn takes_the_whole_song_for_a_part_of_a_dj_mix() {
        let named = file("Sandstorm (Club Mix)", "Sandstorm (club mix)", PART);
        let found = [
            other("Sandstorm (Club mix)", "", 428_500),
            other("Sandstorm", "", 428_000),
        ];
        assert_eq!(at(&named, &found), Some(0));
        let bare = file("Sandstorm", "Sandstorm", PART);
        assert_eq!(at(&bare, &found), Some(1));
        let single = File {
            album: "Sandstorm (Dan Stone Remix)",
            ..file("Sandstorm", "Sandstorm", PART)
        };
        assert_eq!(at(&single, &found), None);
        // Another part of a mix is no whole song.
        assert_eq!(at(&bare, &[other("Sandstorm", PART, 428_000)]), None);
    }

    #[test]
    fn takes_the_same_version_with_the_length_of_the_file() {
        let song = file("Café (Marco V Remix)", "Café (Marco V remix)", "");
        let fitting = other("Cafe (Marco V remix)", "", 427_000);
        assert_eq!(at(&song, &[fitting]), Some(0));
        for (title, length) in [
            ("Café (Marco V remix)", 424_000),
            ("Café (Marco V dub)", 428_000),
            ("Café", 428_000),
        ] {
            assert_eq!(at(&song, &[other(title, "", length)]), None);
        }
        // A subtitle is no version.
        let song = file("Quiet Nights (Corcovado)", "Quiet Nights (Corcovado)", "");
        let found = [other("Quiet Nights (Corcovado)", "", 428_000)];
        assert_eq!(at(&song, &found), None);
    }

    #[test]
    fn takes_none_of_two_different_recordings() {
        let song = file("Sandstorm (Remix)", "Sandstorm (remix)", "");
        let mut found = vec![
            other("Sandstorm (remix)", "", 428_000),
            other("Sandstorm (remix)", "2001 mix", 428_000),
            other("Sandstorm (remix)", "", 430_900),
        ];
        assert_eq!(at(&song, &found), None);
        // The same recording entered twice counts once, whatever is between.
        found[2].length_ms = Some(429_000);
        found[2].albums = vec!["Out of Control (Deluxe)".into()];
        assert!(on_album(&found[2], song.album));
        assert_eq!(joined(found.iter().collect()).len(), 2);
        assert_eq!(at(&song, &found), Some(2));
    }

    #[test]
    fn leaves_a_song_with_nothing_but_a_length() {
        let intro = file("Intro", "Intro", "");
        assert_eq!(at(&intro, &[other("Intro", "", 428_000)]), None);
        let near = File {
            record_ms: 420_000,
            ..file("Sandstorm (Remix)", "Sandstorm (remix)", "")
        };
        let found = [other("Sandstorm (Remix)", "", 428_000)];
        assert_eq!(at(&near, &found), None);
    }

    #[test]
    fn leaves_live_songs() {
        let found = [
            other("Sandstorm (Live)", "", 428_000),
            other("Sandstorm", "live, 2001", 428_000),
        ];
        assert_eq!(
            at(&file("Sandstorm (Live)", "Sandstorm", PART), &found),
            None
        );
        assert_eq!(at(&file("Sandstorm", "Sandstorm", PART), &found[1..]), None);
        let concert = File {
            concert: true,
            ..file("Sandstorm", "Sandstorm", PART)
        };
        assert_eq!(at(&concert, &[other("Sandstorm", "", 428_000)]), None);
    }

    #[test]
    fn tells_an_album_from_another_that_starts_like_it() {
        let on = |album: &str, title| {
            let one = RecordingVersion {
                albums: vec![album.into()],
                ..Default::default()
            };
            (on_album(&one, title), near_album(&one, title))
        };
        let part = "Foo Fighters - Toronto FM Broadcast";
        assert_eq!(on("Foo Fighters", part), (false, true));
        assert_eq!(on(part, part), (true, true));
        let remixed = "Warm on a Cold Night (Remixed)";
        assert_eq!(on("Warm on a Cold Night", remixed), (false, true));
        assert_eq!(on("Warm on a Cold Night (remixed)", remixed), (true, true));
        assert_eq!(
            on("Lover", "Lover (Deluxe Edition) [Remastered]"),
            (true, true)
        );
        assert_eq!(on("Lover (Live)", "Lover"), (false, true));
        assert_eq!(on("Evermore", "Lover"), (false, false));
    }

    #[test]
    fn keeps_a_live_broadcast_on_its_album() {
        // The studio take fits to the second.
        let song = File {
            album: "Toronto Broadcast",
            ..file("Everlong", "Everlong", "live, 1996-04-03: Toronto")
        };
        assert!(song.better("Everlong", "", 428_000));
        assert!(!song.holds_other());
        let place = |listed, titled| Place { listed, titled };
        let studio = place(false, Some(false));
        assert!(leaves(place(false, Some(true)), studio));
        // The title is written in another way, but the edition lists it.
        assert!(leaves(place(true, Some(false)), studio));
        assert!(leaves(place(false, None), studio));
        // It was on no album of the file, or the other is there too.
        assert!(!leaves(studio, studio));
        assert!(!leaves(place(true, Some(true)), place(true, None)));
        assert!(!leaves(place(true, Some(true)), place(false, Some(true))));
        // A record of another version has no place to keep.
        assert!(file("Everlong (Acoustic)", "Everlong", "").holds_other());
        assert!(file("Everlong", "Everlong (Dub remix)", "").holds_other());
        assert!(!file("Everlong (Dub mix)", "Everlong (dub mix)", PART).holds_other());
    }
}
