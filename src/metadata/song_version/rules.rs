//! Whether another recording is clearly the file's, and the one it has is not.
//! A tag can carry the ID of another recording of the song, as some download
//! tools write the first one that a search by title gave.

use super::{fits, letters, parts};
use std::collections::BTreeSet;

/// Words that tell one version of a song from another.
const WORDS: [&str; 6] = ["live", "remix", "acoustic", "instrumental", "demo", "radio"];
/// A record that names one of these, where the file does not, is no gain.
const NOTED: [&str; 5] = ["clean", "explicit", "censored", "instrumental", "live"];

/// What is known of a file and of the record it has.
pub(super) struct File<'a> {
    pub title: &'a str,
    pub album: &'a str,
    pub duration_ms: i64,
    pub record_title: &'a str,
    pub record_note: &'a str,
    pub record_ms: i64,
    /// Most songs of the album are live recordings, or its title says so.
    pub concert: bool,
}

fn among<const N: usize>(text: &str, words: &[&'static str; N]) -> BTreeSet<&'static str> {
    let text = text.to_lowercase();
    let said: BTreeSet<&str> = text.split(|c: char| !c.is_alphanumeric()).collect();
    words
        .iter()
        .copied()
        .filter(|word| said.contains(word))
        .collect()
}

/// The version words in the brackets and after the dash of a title.
fn named(title: &str) -> BTreeSet<&'static str> {
    let stem = parts(title).0;
    title
        .trim()
        .get(stem.len()..)
        .map(|rest| among(rest, &WORDS))
        .unwrap_or_default()
}

/// The mixes that a title names, each as a whole.
fn mixes(title: &str) -> BTreeSet<String> {
    parts(title)
        .1
        .into_iter()
        .filter(|mix| !mix.contains("remaster"))
        .collect()
}

/// Whether the file and a record name different versions. Words of the album's
/// title and of the file's title count as the file's.
fn differ(file: &File, title: &str, note: &str) -> bool {
    let album = among(file.album, &WORDS);
    let ours = among(file.title, &WORDS);
    let mut theirs = named(title);
    theirs.extend(among(note, &WORDS));
    theirs
        .iter()
        .any(|w| !ours.contains(w) && !album.contains(w))
        || named(file.title)
            .iter()
            .any(|w| !album.contains(w) && !theirs.contains(w))
}

impl File<'_> {
    /// Whether the record that the file has names another version.
    pub(super) fn disagrees(&self) -> bool {
        differ(self, self.record_title, self.record_note)
    }

    /// Whether the record is of another version, so that its place on an album
    /// is not the file's. A live recording has its place on a live album whose
    /// title does not say so.
    pub(super) fn holds_other(&self) -> bool {
        let ours = named(self.title);
        let known = among(&format!("{} {}", self.title, self.album), &WORDS);
        let mut theirs = named(self.record_title);
        theirs.extend(among(self.record_note, &WORDS));
        let (mine, held) = (mixes(self.title), mixes(self.record_title));
        theirs.iter().any(|w| *w != "live" && !known.contains(w))
            || ours.iter().any(|w| !theirs.contains(w))
            || (!mine.is_empty() && !held.is_empty() && mine != held)
    }

    /// Whether a recording fits the file and is clearly better than the one it
    /// has: the same title, version and mix, a length that fits and is at
    /// least three seconds and half nearer.
    pub(super) fn better(&self, title: &str, note: &str, length_ms: i64) -> bool {
        if !fits(self.duration_ms, length_ms)
            || letters(parts(title).0) != letters(parts(self.title).0)
            || differ(self, title, note)
        {
            return false;
        }
        let (mine, theirs, held) = (mixes(self.title), mixes(title), mixes(self.record_title));
        if !mine.is_empty() && !theirs.is_empty() && mine != theirs {
            return false;
        }
        // The file and its record name a mix that this one drops: the sound
        // and the tag disagree.
        if theirs.is_empty() && !mine.is_disjoint(&held) && !mine.contains(&letters(note)) {
            return false;
        }
        let old = (self.duration_ms - self.record_ms).abs();
        let new = (self.duration_ms - length_ms).abs();
        if old - new < 3_000 || new * 2 > old {
            return false;
        }
        let theirs = among(&format!("{title} {note}"), &NOTED);
        let ours = among(&format!("{} {}", self.title, self.album), &NOTED);
        // A concert album whose file has another length than the concert's
        // recording: the file is probably not what the album says.
        theirs.is_subset(&ours) && !(self.concert && !theirs.contains("live"))
    }
}

#[cfg(test)]
mod tests {
    use super::File;

    fn file<'a>(title: &'a str, record: &'a str, note: &'a str) -> File<'a> {
        File {
            title,
            album: "Lover",
            duration_ms: 178_000,
            record_title: record,
            record_note: note,
            record_ms: 229_000,
            concert: false,
        }
    }

    #[test]
    fn takes_only_a_clear_gain_of_the_same_version() {
        let wrong = file("Cruel Summer", "Cruel Summer", "live, 2023");
        assert!(wrong.disagrees());
        assert!(wrong.better("Cruel Summer", "", 178_400));
        // Another version, another song, or not near enough.
        assert!(!wrong.better("Cruel Summer", "live, 2024", 178_000));
        assert!(!wrong.better("Cruel Summer (LP Giobbi remix)", "", 178_000));
        assert!(!wrong.better("Lover", "", 178_000));
        assert!(!wrong.better("Cruel Summer", "", 200_000));
        assert!(!wrong.better("Cruel Summer", "clean", 178_000));
        let near = File {
            record_ms: 182_000,
            ..file("Cruel Summer", "Cruel Summer", "")
        };
        assert!(!near.better("Cruel Summer", "", 180_000));
    }

    #[test]
    fn keeps_the_mix_that_the_file_names() {
        let club = file(
            "Got to Get It (Club to House Mix)",
            "Got to Get It (radio remix)",
            "",
        );
        assert!(!club.better("Got to Get It (club mix)", "", 178_000));
        let extended = file("DLMD (extended mix)", "DLMD (extended mix)", "");
        assert!(!extended.better("DLMD", "", 178_000));
        let edit = file("MMIX (Extended Mix)", "MMIX (radio edit)", "");
        assert!(edit.better("MMIX", "", 178_000));
    }

    #[test]
    fn leaves_a_concert_album_alone() {
        let concert = File {
            concert: true,
            ..file("Ride the Lightning", "Ride the Lightning", "live, 2012")
        };
        assert!(!concert.better("Ride the Lightning", "", 178_000));
    }
}
