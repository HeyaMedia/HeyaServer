//! Decide whether a fingerprint candidate is the local song. A wrong match is
//! worse than no match, so every doubt keeps the track unmatched.
use crate::metadata::parts::same_title;
use heya_metadata_client::api::{
    FingerprintRecording, Hit,
    versions::{Rule, SAME_CUT_MS, words as version_words},
};
use std::collections::BTreeSet;
use uuid::Uuid;

const MIN_SCORE: f64 = 0.9;
const MAX_DELTA_MS: u64 = SAME_CUT_MS;

/// Version words that also count at the bare end of a title.
const SUFFIXES: &[&str] = &["remix", "mix", "edit"];
const AUDIO: &[&str] = &[
    "aac", "aif", "aiff", "alac", "ape", "dsf", "flac", "m4a", "m4b", "mp3", "oga", "ogg", "opus",
    "wav", "wma", "wv",
];

/// What the library knows about one track file.
#[derive(Default)]
pub(super) struct Local {
    pub title: Option<String>,
    /// File name without its directory and extension.
    pub stem: String,
    pub artist: Option<String>,
    pub duration_ms: i64,
    pub mbid: Option<Uuid>,
    pub album_title: String,
    /// The catalog title and release group of an album that is already bound.
    pub bound: Option<(String, Option<Uuid>)>,
}

pub(super) struct Assessment {
    pub score: f64,
    pub delta_ms: Option<u64>,
    pub agreed: Vec<&'static str>,
    pub held: Vec<&'static str>,
}

impl Assessment {
    /// The sound and the length agree. Only such a candidate is worth a review.
    pub fn plausible(&self) -> bool {
        self.score >= MIN_SCORE && self.delta_ms.is_some_and(|delta| delta <= MAX_DELTA_MS)
    }

    pub fn passes(&self) -> bool {
        self.plausible() && self.held.is_empty()
    }
}

pub(super) enum Verdict {
    /// No candidate has both the score and the length.
    Miss,
    Review,
    Accept {
        index: usize,
        alternatives: usize,
    },
}

/// Lowercase words, with the usual abbreviation of “remix” spelled out.
fn words(value: &str) -> Vec<String> {
    value
        .replace(['\'', '’'], "")
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| match word {
            "rmx" => "remix".to_owned(),
            word => word.to_owned(),
        })
        .collect()
}

fn credit_word(word: &str) -> bool {
    matches!(word, "feat" | "ft" | "featuring")
}

fn version_word(word: &str) -> bool {
    // "Sped" and "cappella" are halves of words that stand apart.
    matches!(word, "sped" | "cappella")
        || version_words(word)
            .iter()
            .any(|word| word.rule() != Rule::Prefer)
}

/// The base of a title and its bracketed parts.
fn brackets(value: &str) -> (String, Vec<String>) {
    let (mut base, mut inner, mut parts) = (String::new(), String::new(), Vec::new());
    let mut depth = 0u32;
    for c in value.chars() {
        match c {
            '(' | '[' | '{' => {
                depth += 1;
                if depth == 1 {
                    continue;
                }
            }
            ')' | ']' | '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    parts.push(std::mem::take(&mut inner));
                    base.push(' ');
                    continue;
                }
            }
            _ => {}
        }
        if depth == 0 {
            base.push(c);
        } else {
            inner.push(c);
        }
    }
    if !inner.is_empty() {
        parts.push(inner);
    }
    (base, parts)
}

/// A title without guest credits, which do not change the song.
fn bare_title(value: &str) -> String {
    let mut out = value.to_owned();
    for part in brackets(value).1 {
        let found = words(&part);
        if found.first().is_some_and(|w| credit_word(w)) && !found.iter().any(|w| version_word(w)) {
            for (open, close) in [('(', ')'), ('[', ']'), ('{', '}')] {
                out = out.replace(&format!("{open}{part}{close}"), " ");
            }
        }
    }
    let lower = out.to_ascii_lowercase();
    if let Some(at) = [" feat. ", " feat ", " ft. ", " featuring "]
        .iter()
        .filter_map(|mark| lower.find(mark))
        .min()
        // Keep a version that follows the guest names.
        && !words(&out[at..]).iter().any(|w| version_word(w))
    {
        out.truncate(at);
    }
    words(&out).join(" ")
}

fn year(word: &str) -> bool {
    word.len() == 4 && word.parse::<u16>().is_ok_and(|n| (1900..2100).contains(&n))
}

/// The versions that a title names. `anywhere` also counts words of the title
/// itself. Both sides of a comparison must then use it, so that a song whose
/// name holds such a word agrees with itself.
fn versions(value: &str, anywhere: bool, dashes: bool) -> BTreeSet<String> {
    let (mut base, mut parts) = brackets(value);
    if dashes
        && let Some((head, tail)) = [" - ", " – ", " — "]
            .iter()
            .filter_map(|mark| base.split_once(mark))
            .max_by_key(|(_, tail)| tail.len())
    {
        parts.push(tail.to_owned());
        base = head.to_owned();
    }
    let mut found = BTreeSet::new();
    for part in parts {
        let mut part = words(&part);
        if let Some(at) = part.iter().position(|w| credit_word(w))
            && !part[at..].iter().any(|w| version_word(w))
        {
            part.truncate(at);
        }
        // "Original Mix" says nothing, and a remaster or a clean cut is the
        // same recording.
        let said = version_words(&part.join(" "));
        let silent = !said.is_empty() && said.iter().all(|w| w.rule() == Rule::Prefer)
            || said.is_empty() && part.iter().any(|w| w == "original");
        if !silent && part.iter().any(|w| version_word(w) || year(w)) {
            found.extend(
                part.iter()
                    .filter(|w| version_word(w))
                    .map(|w| format!("word {w}")),
            );
            found.insert(format!("part {}", part.join(" ")));
        }
    }
    let base = words(&base);
    if anywhere {
        found.extend(
            base.iter()
                .filter(|w| version_word(w))
                .map(|w| format!("word {w}")),
        );
    } else if base.len() > 1
        && let Some(last) = base.last()
        && SUFFIXES.contains(&last.as_str())
    {
        found.insert(format!("word {last}"));
    }
    found
}

/// An empty title, a file name or a placeholder such as “Track 01”.
fn junk(title: &str, stem: &str) -> bool {
    let title = title.trim().to_lowercase();
    if title.is_empty()
        || title
            .rsplit_once('.')
            .is_some_and(|(_, ext)| AUDIO.contains(&ext))
    {
        return true;
    }
    let numbered = |rest: &str| {
        rest.chars()
            .all(|c| c.is_ascii_digit() || " ._-#".contains(c))
    };
    if [
        "track",
        "audiotrack",
        "audio track",
        "piste",
        "pista",
        "titel",
        "untitled",
        "unknown track",
        "unknown",
    ]
    .iter()
    .any(|label| title.strip_prefix(label).is_some_and(numbered))
    {
        return true;
    }
    if title.starts_with('0') && title.len() <= 3 && numbered(&title) {
        return true;
    }
    // A title copied from a file name keeps its number or its underscores.
    title == stem.trim().to_lowercase()
        && ((title.contains('_') && !title.contains(' '))
            || title
                .split_once([' ', '-', '.', '_'])
                .is_some_and(|(n, rest)| {
                    n.len() >= 2
                        && n.chars().all(|c| c.is_ascii_digit())
                        && (n.starts_with('0') || rest.trim_start().starts_with(['-', '.']))
                }))
}

fn name_words(value: &str) -> BTreeSet<String> {
    words(value)
        .into_iter()
        .filter(|w| !matches!(w.as_str(), "and" | "x" | "vs") && !credit_word(w))
        .collect()
}

fn artist_agrees(local: &str, credits: &[String]) -> bool {
    let all = name_words(&credits.join(" "));
    let whole = words(local);
    let main: Vec<_> = whole
        .iter()
        .take_while(|w| !credit_word(w))
        .cloned()
        .collect();
    !all.is_empty()
        && (name_words(local) == all
            || credits.iter().any(|credit| {
                let credit = words(credit);
                !credit.is_empty() && (credit == whole || credit == main)
            }))
}

/// The local artist, unless the library has only a placeholder.
fn known_artist(local: &Local) -> Option<&str> {
    local.artist.as_deref().filter(|name| {
        !matches!(
            words(name).join(" ").as_str(),
            "" | "various" | "various artists" | "unknown" | "unknown artist"
        )
    })
}

fn bound_group(local: &Local, recording: &FingerprintRecording) -> bool {
    local
        .bound
        .as_ref()
        .and_then(|(_, id)| *id)
        .is_some_and(|id| recording.release_groups.iter().any(|g| g.id == id))
}

pub(super) fn assess(local: &Local, hit: &Hit, recording: &FingerprintRecording) -> Assessment {
    let delta_ms = recording
        .duration_ms
        .map(|ms| ms.abs_diff(local.duration_ms));
    let title = local.title.as_deref().unwrap_or_default();
    let junk = junk(title, &local.stem);
    let artist = known_artist(local);
    let mut agreed = Vec::new();
    let mut held = Vec::new();
    if recording.score < MIN_SCORE {
        held.push("score");
    }
    match delta_ms {
        Some(delta) if delta <= MAX_DELTA_MS => agreed.push("duration"),
        _ => held.push("duration"),
    }
    if !junk {
        if same_title(&bare_title(title), &bare_title(&recording.title)) {
            agreed.push("title");
        } else {
            held.push("title");
        }
    }
    match artist.filter(|_| !recording.artists.is_empty()) {
        Some(name) if artist_agrees(name, &recording.artists) => agreed.push("artist"),
        Some(_) => held.push("artist"),
        // Without a title, the artist is the only name left to compare.
        None if junk => held.push("artist"),
        None => {}
    }
    let mut mine = versions(title, !junk, true);
    // The file name can say what the tag leaves out.
    mine.extend(versions(&local.stem, false, false));
    if mine != versions(&recording.title, !junk, true) {
        held.push("version");
    }
    if let Some(mbid) = local.mbid {
        if hit.musicbrainz == Some(mbid) {
            agreed.push("recording_id");
        } else {
            held.push("recording_id");
        }
    }
    let named = recording.release_groups.iter().any(|g| {
        same_title(&g.title, &local.album_title)
            || local
                .bound
                .as_ref()
                .is_some_and(|(title, _)| same_title(&g.title, title))
    });
    if bound_group(local, recording) || named {
        agreed.push("album");
    } else if local.bound.is_some() && !recording.release_groups.is_empty() {
        held.push("album");
    }
    Assessment {
        score: recording.score,
        delta_ms,
        agreed,
        held,
    }
}

/// How strongly the albums of a recording point at the local album.
fn album_rank(local: &Local, recording: &FingerprintRecording) -> u8 {
    if bound_group(local, recording) {
        0
    } else if recording
        .release_groups
        .iter()
        .any(|g| same_title(&g.title, &local.album_title))
    {
        1
    } else {
        2
    }
}

/// Judge all candidates together. Several recordings of one song are usual.
/// Two songs that both pass are not.
pub(super) fn judge(local: &Local, hits: &[Hit]) -> Verdict {
    let assessed: Vec<_> = hits
        .iter()
        .enumerate()
        .filter_map(|(index, hit)| {
            let recording = hit.recording.as_ref()?;
            Some((index, hit, recording, assess(local, hit, recording)))
        })
        .collect();
    let passing: Vec<_> = assessed.iter().filter(|row| row.3.passes()).collect();
    let songs: BTreeSet<_> = passing
        .iter()
        .map(|(_, _, recording, _)| {
            (
                bare_title(&recording.title),
                name_words(&recording.artists.join(" ")),
                versions(&recording.title, true, true),
            )
        })
        .collect();
    if songs.len() == 1
        && let Some(best) = passing.iter().min_by_key(|(_, hit, recording, result)| {
            (
                album_rank(local, recording),
                result.delta_ms,
                hit.musicbrainz,
            )
        })
    {
        return Verdict::Accept {
            index: best.0,
            alternatives: passing.len() - 1,
        };
    }
    if assessed.iter().any(|row| row.3.plausible()) {
        Verdict::Review
    } else {
        Verdict::Miss
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn differs(local: &str, remote: &str) -> bool {
        versions(local, true, true) != versions(remote, true, true)
    }

    #[test]
    fn versions_compare_both_sides() {
        for (local, remote) in [
            ("Song (Remix)", "Song"),
            ("Song", "Song (Live)"),
            ("Song - Radio Edit", "Song"),
            ("Song (2023 Rmx)", "Song (Remix)"),
            ("Song (Ada Remix)", "Song (Bo Remix)"),
            ("Song (Sped Up)", "Song"),
            ("Song Remix", "Song"),
            ("Song [Instrumental]", "Song"),
            ("Song (2011)", "Song (2019)"),
        ] {
            assert!(differs(local, remote), "{local} / {remote}");
        }
        for (local, remote) in [
            ("Live and Let Die", "Live and Let Die"),
            ("Cover Me", "Cover me"),
            ("Song (Radio Edit)", "Song - Radio Edit"),
            ("Song (Rmx)", "Song (Remix)"),
            ("Song (feat. Ada)", "Song"),
            ("Summer of 1969", "Summer of 1969"),
        ] {
            assert!(!differs(local, remote), "{local} / {remote}");
        }
    }

    #[test]
    fn placeholders_and_file_names_are_not_titles() {
        for (title, stem) in [
            ("", "a"),
            ("Track 01", "Track 01"),
            ("01", "01"),
            ("01 - Song", "01 - Song"),
            ("some_song_final", "some_song_final"),
            ("song.mp3", "song.mp3"),
        ] {
            assert!(junk(title, stem), "{title}");
        }
        for (title, stem) in [
            ("Song", "Song"),
            ("Song", "01 - Song"),
            ("22", "22"),
            ("7 Rings", "7 Rings"),
            ("99 Problems", "99 Problems"),
            ("Tracks of My Tears", "x"),
        ] {
            assert!(!junk(title, stem), "{title}");
        }
    }

    #[test]
    fn artists_agree_on_whole_names() {
        let both = ["Ada".to_owned(), "Bo Beats".to_owned()];
        for local in ["Ada", "Ada & Bo Beats", "Bo Beats, Ada", "Ada feat. Cy"] {
            assert!(artist_agrees(local, &both), "{local}");
        }
        for local in ["Bo", "Beats", "Cy"] {
            assert!(!artist_agrees(local, &both), "{local}");
        }
    }
}
