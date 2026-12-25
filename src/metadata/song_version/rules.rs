//! Whether another recording is clearly the file's, and the one it has is not.
//! A tag can carry the ID of another recording of the song, as some download
//! tools write the first one that a search by title gave.

use super::{letters, parts};
use heya_metadata_client::api::versions::{
    Agreement, Rule, Word, agreement, same_cut, same_names, words,
};
use std::collections::BTreeSet;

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

/// The version words in the brackets and after the dash of a title.
fn named(title: &str) -> BTreeSet<Word> {
    let stem = parts(title).0;
    title
        .trim()
        .get(stem.len()..)
        .map(words)
        .unwrap_or_default()
}

/// A record that says one of these, where the file does not, is no gain.
fn noted(text: &str) -> BTreeSet<Word> {
    let mut found = words(text);
    found.retain(|word| {
        matches!(
            word,
            Word::Clean | Word::Explicit | Word::Instrumental | Word::Live
        )
    });
    found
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
fn differ(file: &File, title: &str, note: &str) -> Agreement {
    let album = words(file.album);
    let mut ours = named(file.title);
    let mut theirs = named(title);
    theirs.extend(words(note));
    ours.retain(|word| !album.contains(word));
    theirs.retain(|word| !album.contains(word));
    agreement(&ours, &theirs)
}

impl File<'_> {
    /// Whether the record that the file has names another version.
    pub(super) fn disagrees(&self) -> bool {
        matches!(
            differ(self, self.record_title, self.record_note),
            Agreement::Other | Agreement::Unsure
        )
    }

    /// Whether the record is of another version, so that its place on an album
    /// is not the file's. A live recording has its place on a live album whose
    /// title does not say so.
    pub(super) fn holds_other(&self) -> bool {
        let ours = named(self.title);
        let known = words(&format!("{} {}", self.title, self.album));
        let mut theirs = named(self.record_title);
        theirs.extend(words(self.record_note));
        let (mine, held) = (mixes(self.title), mixes(self.record_title));
        let decides = |word: &Word| word.rule() != Rule::Prefer;
        theirs
            .iter()
            .any(|w| decides(w) && *w != Word::Live && !known.contains(w))
            || ours.iter().any(|w| decides(w) && !theirs.contains(w))
            || (!mine.is_empty() && !held.is_empty() && mine != held)
    }

    /// Whether a recording fits the file and is clearly better than the one it
    /// has: the same title, version and mix, a length that fits and is at
    /// least three seconds and half nearer.
    pub(super) fn better(&self, title: &str, note: &str, length_ms: i64) -> bool {
        if !same_cut(self.duration_ms, length_ms)
            || letters(parts(title).0) != letters(parts(self.title).0)
            || differ(self, title, note) != Agreement::Same
            || !same_names(self.title, &format!("{title} ({note})"), self.album)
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
        let theirs = noted(&format!("{title} {note}"));
        let ours = noted(&format!("{} {}", self.title, self.album));
        // A concert album whose file has another length than the concert's
        // recording: the file is probably not what the album says.
        theirs.is_subset(&ours) && !(self.concert && !theirs.contains(&Word::Live))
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
        // A bare title does not say extended, so it is not taken for one.
        let edit = file("MMIX (Extended Mix)", "MMIX (radio edit)", "");
        assert!(!edit.better("MMIX", "", 178_000));
        assert!(edit.better("MMIX (extended mix)", "", 178_000));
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
