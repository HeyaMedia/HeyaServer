//! Whether a candidate names the same thing as the local item. A wrong match is
//! worse than none, so anything that is not clearly the same differs.

use std::collections::BTreeSet;

use heya_metadata_client::api::Hit;
use unicode_normalization::UnicodeNormalization;

// Words that change nothing about which edition a bracket names.
const FILLER: [&str; 5] = ["a", "an", "by", "of", "the"];
// A part after a dash is an edition note only with one of these.
const EDITION: [&str; 10] = [
    "cut",
    "edit",
    "instrumental",
    "live",
    "mix",
    "remaster",
    "remastered",
    "remix",
    "rmx",
    "version",
];
const FEATURING: [&str; 3] = ["feat", "featuring", "ft"];

/// Fold case, width, Latin accents and punctuation into single-spaced words.
fn fold(text: &str) -> String {
    let plain: String = text
        .nfkd()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .nfc()
        .flat_map(char::to_lowercase)
        .collect();
    let mut words = String::with_capacity(plain.len());
    for c in plain.chars() {
        match c {
            '&' => words.push_str(" and "),
            'ø' => words.push('o'),
            'ł' => words.push('l'),
            'đ' => words.push('d'),
            'ß' => words.push_str("ss"),
            'æ' => words.push_str("ae"),
            'œ' => words.push_str("oe"),
            '\'' | '’' | '‘' => {}
            c if c.is_alphanumeric() => words.push(c),
            _ => words.push(' '),
        }
    }
    words.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn key(text: &str) -> String {
    fold(text).replace(' ', "")
}

/// A title as its name and the words of its bracketed edition notes.
fn parts(title: &str) -> (String, BTreeSet<String>) {
    // Width folding first, so that wide brackets are brackets too.
    let title: String = title.nfkc().collect();
    let mut base = String::new();
    let mut notes = Vec::new();
    let mut note = String::new();
    let mut depth = 0;
    for c in title.chars() {
        match c {
            '(' | '[' | '【' => {
                depth += 1;
                note.push(' ');
                base.push(' ');
            }
            ')' | ']' | '】' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    notes.push(std::mem::take(&mut note));
                }
            }
            c if depth > 0 => note.push(c),
            c => base.push(c),
        }
    }
    notes.push(note);
    if let Some((name, last)) = base.rsplit_once(" - ")
        && fold(last).split(' ').any(|word| EDITION.contains(&word))
    {
        notes.push(last.to_owned());
        base = name.to_owned();
    }
    let base = fold(&base);
    let mut name: Vec<_> = base.split(' ').collect();
    if let Some(at) = name.iter().position(|w| FEATURING.contains(w))
        && at > 0
    {
        name.truncate(at);
    }
    let mut name = name.concat();
    let mut words = BTreeSet::new();
    for note in notes {
        let note = fold(&note);
        let mut list = note.split(' ').filter(|w| !w.is_empty()).peekable();
        // A featured artist says nothing about the edition.
        if list.peek().is_some_and(|w| FEATURING.contains(w)) {
            continue;
        }
        words.extend(list.filter(|w| !FILLER.contains(w)).map(|w| {
            match w {
                "rmx" => "remix",
                "ver" => "version",
                w => w,
            }
            .to_owned()
        }));
    }
    if name.is_empty() {
        name = key(&title);
    }
    (name, words)
}

pub(super) fn same_title(ours: &str, theirs: &str) -> bool {
    let ours = parts(ours);
    !ours.0.is_empty() && ours == parts(theirs)
}

/// The title and artists that a candidate names. Some recording candidates
/// carry both in one "Artist — Title" label.
pub(super) fn named(hit: &Hit) -> (String, Vec<String>) {
    if let Some(found) = &hit.recording {
        return (found.title.clone(), found.artists.clone());
    }
    if let Some(found) = &hit.store {
        return (found.title.clone(), found.artists.clone());
    }
    if hit.kind == "recording"
        && let Some((credit, title)) = hit.title.split_once(" — ")
    {
        let artist = hit.artist.clone().unwrap_or_else(|| credit.to_owned());
        return (title.to_owned(), vec![artist]);
    }
    (hit.title.clone(), hit.artist.clone().into_iter().collect())
}

/// The first name of a credit such as "A & B" or "A feat. B".
fn first(credit: &str) -> String {
    let words = credit.to_lowercase();
    let end = [
        " & ", ", ", "; ", " x ", " × ", " / ", " and ", " feat", " ft. ", " vs ", " vs. ",
    ]
    .iter()
    .filter_map(|split| words.find(split))
    .min()
    .unwrap_or(words.len());
    key(&words[..end])
}

/// Whether two credits name the same artist. The full credit of one side must
/// equal the full or first name of the other, or the metadata service must
/// list both spellings for one artist. `None` when a side has no artist.
pub(super) fn same_artist(ours: &str, theirs: &[String], known: &[Vec<String>]) -> Option<bool> {
    let full = key(ours);
    let all = key(&theirs.join(" & "));
    let one = key(theirs.first().map_or("", String::as_str));
    if ours.trim().is_empty() || theirs.iter().all(|name| name.trim().is_empty()) {
        return None;
    }
    // A name of symbols only, such as "¥$", folds to nothing. Only the same
    // symbols name the same artist.
    if full.is_empty() || all.is_empty() {
        let exact = |name: &str| -> String {
            name.nfkc()
                .filter(|c| !c.is_whitespace())
                .flat_map(char::to_lowercase)
                .collect()
        };
        return Some(theirs.iter().any(|name| exact(name) == exact(ours)));
    }
    let lead = first(ours);
    let their_lead = first(theirs.first().map_or("", String::as_str));
    let direct = full == all || full == one || full == their_lead || lead == all || lead == one;
    Some(
        direct
            || known.iter().any(|names| {
                let names: Vec<_> = names.iter().map(|name| key(name)).collect();
                (names.contains(&full) || names.contains(&lead))
                    && [&all, &one].iter().any(|k| names.contains(k))
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::same_artist;

    #[test]
    fn a_name_of_symbols_is_an_artist_of_its_own() {
        let theirs = |name: &str| vec![name.to_owned()];
        assert_eq!(same_artist("¥$", &theirs("GeL"), &[]), Some(false));
        assert_eq!(same_artist("GeL", &theirs("¥$"), &[]), Some(false));
        assert_eq!(same_artist("¥$", &theirs("!!!"), &[]), Some(false));
        assert_eq!(same_artist("¥$", &theirs("¥$"), &[]), Some(true));
        assert_eq!(same_artist("¥$", &[], &[]), None);
        assert_eq!(same_artist("", &theirs("GeL"), &[]), None);
    }
}
