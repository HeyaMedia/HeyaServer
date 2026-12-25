//! Which version of a song a title names, and which lengths are the same.
//! Both services compare with these, so that they cannot disagree. Each number
//! was measured on MusicBrainz and store data; see `notes/MATCH-RULES-AUDIT.md`.

use std::collections::BTreeSet;

/// Lengths this close are one cut. 92% of store and MusicBrainz entries with
/// one ISRC are within it. Other versions of a title are too, in 16% of pairs,
/// so the words have to tell them apart.
pub const SAME_CUT_MS: u64 = 3_000;
/// Two catalog entries within this are one recording. A wrong join is hard to
/// see, so it is stricter.
pub const SAME_ENTRY_MS: u64 = 1_500;
/// Title and place on an album's own list agree, so the length says less.
pub const LISTED_MS: u64 = 5_000;

/// Whether a length is near enough to the list's where title and place agree:
/// `LISTED_MS`, or 2 % of a long song.
#[must_use]
pub fn listed_length(ours: i64, theirs: i64) -> bool {
    ours > 0 && theirs > 0 && ours.abs_diff(theirs) <= (ours.unsigned_abs() / 50).max(LISTED_MS)
}

/// Whether two titles differ in no version word but those that the same
/// recording is listed with and without: "radio" and "edit".
#[must_use]
pub fn only_edit_differs(ours: &BTreeSet<Word>, theirs: &BTreeSet<Word>) -> bool {
    ours.symmetric_difference(theirs)
        .all(|word| matches!(word, Word::Radio | Word::Edit) || word.rule() == Rule::Prefer)
}

/// The British spelling of a few words that titles spell both ways.
fn respelled(word: String) -> String {
    match word.as_str() {
        "center" => "centre".into(),
        "theater" => "theatre".into(),
        "color" => "colour".into(),
        "favorite" => "favourite".into(),
        _ => word,
    }
}
/// The part of a length by which the only fitting entry may differ, when none
/// is closer and the words agree.
const ONLY_FIT_PART: u64 = 10;
/// Stores round to seconds.
pub const STORE_CLOCK_MS: u64 = 1_000;
/// A tag can be wrong when its record is further off than this and than a
/// tenth. Under 5% of entries with one ISRC are.
pub const FAR_MS: u64 = 10_000;
/// A film's files and its listed runtime, which is in minutes.
pub const FILM_MS: u64 = 120_000;

/// Whether two lengths can be one cut.
#[must_use]
pub fn same_cut(a: i64, b: i64) -> bool {
    a > 0 && b > 0 && a.abs_diff(b) <= SAME_CUT_MS
}

/// Whether the only entry that fits by title and words is near enough.
#[must_use]
pub fn only_fit(ours: i64, theirs: i64) -> bool {
    ours > 0
        && theirs > 0
        && ours.abs_diff(theirs) <= (ours.unsigned_abs() / ONLY_FIT_PART).max(SAME_CUT_MS)
}

/// A word that says something about the version.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Word {
    Acappella,
    Acoustic,
    Bootleg,
    Clean,
    Club,
    Cover,
    Demo,
    Dub,
    Edit,
    Explicit,
    Extended,
    Flip,
    Instrumental,
    Interview,
    Karaoke,
    Live,
    Mix,
    Nightcore,
    Orchestral,
    Radio,
    Reconstruction,
    Refix,
    Rehearsal,
    Remaster,
    Reprise,
    Reverb,
    Rework,
    Session,
    Slowed,
    SpedUp,
    Unplugged,
    Vip,
}

/// How much a word decides.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rule {
    /// Another recording, or the same length with another sound: both sides
    /// say it, or neither.
    Strict,
    /// Catalogs keep these as one recording, or files name them unevenly. They
    /// choose between entries and never refuse one.
    Prefer,
    /// "Radio" and "edit" are often left out. One side may, when the length
    /// fits the same cut and no other version by the artist fits.
    Cut,
    /// Too few pairs were measured to judge. A difference goes to review.
    Unsure,
}

impl Word {
    #[must_use]
    pub const fn rule(self) -> Rule {
        match self {
            Self::Acappella
            | Self::Acoustic
            | Self::Club
            | Self::Demo
            | Self::Dub
            | Self::Extended
            | Self::Instrumental
            | Self::Karaoke
            | Self::Live
            | Self::Mix
            | Self::Slowed => Rule::Strict,
            Self::Clean | Self::Cover | Self::Explicit | Self::Remaster => Rule::Prefer,
            Self::Edit | Self::Radio => Rule::Cut,
            Self::Bootleg
            | Self::Flip
            | Self::Interview
            | Self::Nightcore
            | Self::Orchestral
            | Self::Reconstruction
            | Self::Refix
            | Self::Rehearsal
            | Self::Reprise
            | Self::Reverb
            | Self::Rework
            | Self::Session
            | Self::SpedUp
            | Self::Unplugged
            | Self::Vip => Rule::Unsure,
        }
    }
}

/// One word, as titles spell it. Other languages are those that MusicBrainz
/// shows in more than one of 10,000 recordings.
fn word(text: &str) -> Option<Word> {
    Some(match text {
        "acappella" | "acapella" => Word::Acappella,
        "acoustic" | "acústico" | "acústica" | "acustico" | "acustica" | "acoustique"
        | "akustik" => Word::Acoustic,
        "bootleg" => Word::Bootleg,
        "clean" | "censored" => Word::Clean,
        "club" => Word::Club,
        "cover" => Word::Cover,
        "demo" | "demos" => Word::Demo,
        "dub" => Word::Dub,
        "edit" | "edited" | "cut" => Word::Edit,
        "explicit" => Word::Explicit,
        "extended" => Word::Extended,
        "flip" => Word::Flip,
        "instrumental" | "inst" | "instrumentale" => Word::Instrumental,
        "interview" => Word::Interview,
        "karaoke" => Word::Karaoke,
        "live" => Word::Live,
        "mix" | "remix" | "remixed" | "remixes" | "rmx" => Word::Mix,
        "nightcore" => Word::Nightcore,
        "orchestral" => Word::Orchestral,
        "radio" => Word::Radio,
        "reconstruction" => Word::Reconstruction,
        "refix" => Word::Refix,
        "rehearsal" => Word::Rehearsal,
        "reprise" => Word::Reprise,
        "reverb" => Word::Reverb,
        "rework" => Word::Rework,
        "session" | "sessions" => Word::Session,
        "slowed" => Word::Slowed,
        "spedup" => Word::SpedUp,
        "unplugged" => Word::Unplugged,
        "vip" => Word::Vip,
        _ if text.starts_with("remaster") => Word::Remaster,
        _ => return None,
    })
}

/// Written without spaces between words.
const UNSPACED: [(&str, Word); 5] = [
    ("ライブ", Word::Live),
    ("カラオケ", Word::Karaoke),
    ("インスト", Word::Instrumental),
    ("リミックス", Word::Mix),
    ("アコースティック", Word::Acoustic),
];

/// Spellings of more than one word, as one.
const PHRASES: [(&str, &str); 16] = [
    (" a cappella ", " acappella "),
    (" a capella ", " acappella "),
    (" sped up ", " spedup "),
    (" speed up ", " spedup "),
    (" en vivo ", " live "),
    (" en directo ", " live "),
    (" ao vivo ", " live "),
    (" album version ", " "),
    // "Mix" after such a word names the same thing again.
    (" extended mix ", " extended "),
    (" club remix ", " club "),
    (" club mix ", " club "),
    (" radio mix ", " radio "),
    (" instrumental mix ", " instrumental "),
    // These name no other version. "Original club mix" is still a club mix.
    (" original mix ", " "),
    (" original version ", " "),
    // A part of a DJ mix is the song itself; the takes rule handles it.
    (" dj mix ", " "),
];

/// Words in a bracket that name no version and no person.
const SILENT: [&str; 25] = [
    "a",
    "album",
    "an",
    "and",
    "by",
    "dj",
    "from",
    "full",
    "inch",
    "length",
    "long",
    "main",
    "of",
    "original",
    "s",
    "short",
    "single",
    "the",
    "tv",
    "ver",
    "version",
    "versus",
    "video",
    "vs",
    "バージョン",
];

fn katakana(c: char) -> bool {
    ('\u{30a1}'..='\u{30fa}').contains(&c) || c == 'ー'
}

/// Lower case, without the names in curly quotes, which are of other records.
fn unquoted(text: &str) -> String {
    let mut text = text
        .to_lowercase()
        .replace("ヴァージョン", " ")
        .replace("バージョン", " ");
    while let Some(open) = text.find('“')
        && let Some(length) = text[open..].find('”')
    {
        text.replace_range(open..open + length + '”'.len_utf8(), " ");
    }
    text
}

/// The title, then each of its notes, as spaced words.
fn parts(text: &str) -> Vec<String> {
    text.split(['(', ')', '[', ']', '{', '}', '（', '）', '【', '】'])
        .flat_map(|part| part.split(" - "))
        .map(|part| {
            let mut spaced = String::from(" ");
            for one in part
                .split(|c: char| !c.is_alphanumeric() && !katakana(c))
                .filter(|one| !one.is_empty())
            {
                spaced.push_str(one);
                spaced.push(' ');
            }
            // "Part of a DJ-mix" names the mix it is in, not a version.
            if spaced.contains(" dj mix ")
                && let Some(at) = spaced.find(" part of ")
            {
                spaced.truncate(at + 1);
            }
            for (written, meant) in PHRASES {
                spaced = spaced.replace(written, meant);
            }
            spaced
        })
        .collect()
}

/// Words of a language without spaces, where no more of its script is beside.
fn unspaced(text: &str) -> impl Iterator<Item = Word> {
    UNSPACED.into_iter().filter_map(|(written, meant)| {
        text.match_indices(written)
            .any(|(at, _)| {
                !text[..at].chars().next_back().is_some_and(katakana)
                    && !text[at + written.len()..]
                        .chars()
                        .next()
                        .is_some_and(katakana)
            })
            .then_some(meant)
    })
}

/// The version words of a title, a note or a part of either. "Version" says
/// nothing, and so does "original mix".
#[must_use]
pub fn words(text: &str) -> BTreeSet<Word> {
    let text = unquoted(text);
    let mut found: BTreeSet<Word> = unspaced(&text).collect();
    // Each note is read by itself, so that no phrase spans two.
    for part in parts(&text) {
        found.extend(part.split(' ').filter_map(word));
    }
    found
}

/// Latin letters without their accents, which titles write and leave out.
fn folded(word: &str) -> String {
    word.chars()
        .map(|c| match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => 'a',
            'ç' => 'c',
            'è' | 'é' | 'ê' | 'ë' => 'e',
            'ì' | 'í' | 'î' | 'ï' => 'i',
            'ñ' => 'n',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' => 'o',
            'ù' | 'ú' | 'û' | 'ü' => 'u',
            _ => c,
        })
        .collect()
}

/// The words of each part of a title, the title first, without guests.
fn spelled_parts(text: &str) -> impl Iterator<Item = Vec<String>> {
    parts(&unquoted(text)).into_iter().map(|part| {
        part.split_whitespace()
            .take_while(|one| !matches!(*one, "feat" | "ft" | "featuring"))
            .map(folded)
            .map(respelled)
            .collect()
    })
}

/// What else a note that names a version says, such as who remixed it.
fn names(text: &str) -> BTreeSet<String> {
    spelled_parts(text)
        .skip(1)
        .filter(|note| {
            note.iter().any(|one| {
                unspaced(one).next().is_some()
                    || word(one).is_some_and(|word| word.rule() != Rule::Prefer)
            })
        })
        .flatten()
        .filter(|one| {
            word(one).is_none() && unspaced(one).next().is_none() && !SILENT.contains(&one.as_str())
        })
        .collect()
}

/// Every word of a title and its notes. A length that is far off is only
/// accepted when both sides have the same words.
#[must_use]
pub fn spelled(text: &str) -> BTreeSet<String> {
    spelled_parts(text).flatten().collect()
}

/// Whether neither title names a person or a variant that the other lacks, as
/// "Dark Remix" and "White Remix" do. How a title brackets it does not matter.
/// A word of the album's title tells no versions apart.
#[must_use]
pub fn same_names(a: &str, b: &str, album: &str) -> bool {
    let album = spelled(album);
    let lacks =
        |name: &str, other: &BTreeSet<String>| !other.contains(name) && !album.contains(name);
    let (words_a, words_b) = (spelled(a), spelled(b));
    !names(a).iter().any(|name| lacks(name, &words_b))
        && !names(b).iter().any(|name| lacks(name, &words_a))
}

/// Whether both titles name who made or remixed their version, and name
/// different ones. A name on one side only says nothing, and neither does a
/// name that is written another way, shortened to its initials or in another
/// script. A word of the album's title names nobody.
#[must_use]
pub fn other_names(a: &str, b: &str, album: &str) -> bool {
    let album = spelled(album);
    let named = |text: &str| -> Vec<String> {
        let held = names(text);
        spelled_parts(text)
            .skip(1)
            .filter(|note| of_a_mix(note))
            .flatten()
            .filter(|one| held.contains(one) && !album.contains(one))
            // A name in another script cannot be compared.
            .filter(|one| one.chars().all(|c| c.is_ascii() || !c.is_alphabetic()))
            .filter(|one| one.chars().any(|c| c.is_ascii_alphanumeric()))
            .collect()
    };
    let (ours, theirs) = (named(a), named(b));
    if ours.is_empty() || theirs.is_empty() {
        return false;
    }
    let (words_a, words_b) = (spelled(a), spelled(b));
    // "Dream Dance Alliance" and "DDA". Words that name nobody count here, as
    // the "A" of "A Tribe Called Red".
    let shortened = |long: &str, short: &[String]| {
        spelled_parts(long).skip(1).any(|note| {
            let initials: Vec<char> = note.iter().filter_map(|one| one.chars().next()).collect();
            short.iter().any(|one| {
                let one: Vec<char> = one.chars().collect();
                one.len() > 1 && initials.windows(one.len()).any(|run| run == one)
            })
        })
    };
    !(ours.iter().any(|one| words_b.contains(one))
        || theirs.iter().any(|one| words_a.contains(one))
        || ours.concat() == theirs.concat()
        || ours
            .iter()
            .any(|one| theirs.iter().any(|other| nearly(one, other)))
        || shortened(a, &theirs)
        || shortened(b, &ours))
}

/// Whether a note tells of a mix. One of a concert or a demo names places.
fn of_a_mix(note: &[String]) -> bool {
    let words: Vec<Word> = note.iter().filter_map(|one| word(one)).collect();
    let mixed = words.iter().any(|word| {
        use Word::{Bootleg, Club, Dub, Edit, Extended, Flip, Mix, Radio, Refix, Rework, Vip};
        matches!(
            word,
            Bootleg | Club | Dub | Edit | Extended | Flip | Mix | Radio | Refix | Rework | Vip
        )
    });
    mixed
        && !words.iter().any(|word| {
            matches!(
                word,
                Word::Live | Word::Demo | Word::Session | Word::Rehearsal
            )
        })
}

/// One letter apart, or two in a long word, as a slip of the pen is.
fn nearly(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let short = a.len().min(b.len());
    let allowed = match short {
        0..=2 => return false,
        3..=6 => 1,
        _ => 2,
    };
    if a.len().abs_diff(b.len()) > allowed {
        return false;
    }
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut before = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let here = (before + usize::from(x != y))
                .min(row[j] + 1)
                .min(row[j + 1] + 1);
            before = row[j + 1];
            row[j + 1] = here;
        }
    }
    row[b.len()] <= allowed
}

/// What the words of two titles say about each other.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Agreement {
    /// One version.
    Same,
    /// One side left out "radio" or "edit". It holds when the length fits the
    /// same cut and no other version fits.
    IfAlone,
    /// They differ in a word that was not measured: for a person to see.
    Unsure,
    /// Two versions.
    Other,
}

/// Compare the words of two sides.
#[must_use]
pub fn agreement(ours: &BTreeSet<Word>, theirs: &BTreeSet<Word>) -> Agreement {
    let differs = |rule| {
        ours.symmetric_difference(theirs)
            .any(|word| word.rule() == rule)
    };
    if differs(Rule::Strict) {
        return Agreement::Other;
    }
    if differs(Rule::Unsure) {
        return Agreement::Unsure;
    }
    if !differs(Rule::Cut) {
        return Agreement::Same;
    }
    let cuts = |side: &BTreeSet<Word>| -> BTreeSet<Word> {
        side.iter()
            .copied()
            .filter(|word| word.rule() == Rule::Cut)
            .collect()
    };
    let (ours, theirs) = (cuts(ours), cuts(theirs));
    // "Radio Edit" and "Edit" leave a word out. "Radio" and "Edit" do not.
    if ours.is_subset(&theirs) || theirs.is_subset(&ours) {
        Agreement::IfAlone
    } else {
        Agreement::Other
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Agreement, Word, agreement, listed_length, only_edit_differs, only_fit, other_names,
        same_names, spelled, words,
    };

    fn compare(a: &str, b: &str) -> Agreement {
        agreement(&words(a), &words(b))
    }

    #[test]
    fn reads_the_words_that_name_a_version() {
        for silent in [
            "Song (Original Mix)",
            "Song (Original Version)",
            "Song, part of a DJ‐mix",
            "Song - Album Version",
            "Song (Version) [feat. Someone]",
        ] {
            assert!(!words(silent).contains(&Word::Mix), "{silent}");
        }
        assert!(words("Song (Original Mix) [Remix]").contains(&Word::Mix));
        assert_eq!(
            compare("Song (Original Club Mix)", "Song (Club Mix)"),
            Agreement::Same
        );
        for (title, word) in [
            ("Song (A Cappella)", Word::Acappella),
            ("Song (en vivo)", Word::Live),
            ("Song（カラオケ）", Word::Karaoke),
            ("Song (Sped-Up)", Word::SpedUp),
            ("Song (Remastered 2011)", Word::Remaster),
        ] {
            assert!(words(title).contains(&word), "{title}");
        }
    }

    #[test]
    fn allows_more_where_title_and_place_agree() {
        assert!(listed_length(200_000, 205_000) && !listed_length(200_000, 205_001));
        assert!(listed_length(600_000, 612_000) && !listed_length(600_000, 612_001));
        let alike = |a: &str, b: &str| only_edit_differs(&words(a), &words(b));
        assert!(alike("Song (Radio Edit)", "Song"));
        for other in [
            "Extended Mix",
            "Live",
            "Instrumental",
            "Acoustic",
            "A Remix",
        ] {
            assert!(!alike(&format!("Song ({other})"), "Song"), "{other}");
        }
        assert_eq!(
            spelled("Center (Color Mix)"),
            spelled("Centre (Colour Mix)")
        );
    }

    #[test]
    fn two_different_names_are_a_conflict() {
        for (a, b) in [
            (
                "Night Is Young (Manhattan Clique Remix)",
                "Night Is Young (Burns vocal remix)",
            ),
            (
                "Fever (Ian Carey Remix)",
                "Fever (Zac McCrack bootleg radio edit)",
            ),
            ("Blame (Champagne Drip remix)", "Blame (Nebbra remix)"),
            ("Alive (Hardwell Remix)", "Alive (Moore remix)"),
        ] {
            assert!(other_names(a, b, ""), "{a} / {b}");
        }
        for (a, b) in [
            ("Song (Extended Mix)", "Song"),
            ("Song (live at Woodstock 1994)", "Song (live, Winston Farm)"),
            ("Song (4 track demo)", "Song (demo, 47 Cypress Ave.)"),
            ("Song (Club 69 Future mix)", "Song (Club 69 Phunk mix)"),
            ("Song (X Remix)", "Song"),
            (
                "Song (Sound of Arrows remix)",
                "Song (Sounds of Arrow remix)",
            ),
            ("Song (VIMALAVONG Remix)", "Song (Vimalavong remix)"),
            (
                "Song (Mowgli And Bagheera Remix)",
                "Song (Mowgli & Bagheera remix)",
            ),
            ("Song (Mann & Meer remix)", "Song (Man & Sea remix)"),
            ("Song (Dream Dance Alliance Remix Edit)", "Song (DDA remix)"),
            ("Song (A Tribe Called Red remix)", "Song (ATCR Remix)"),
            ("Song (PvD Club Mix)", "Song (Paul van Dyk club mix)"),
            ("Song (Marasy Remix)", "Song (まらしぃ Remix)"),
            ("Song [GIGAP REMIX]", "Song (ギガP REMIX)"),
        ] {
            assert!(!other_names(a, b, ""), "{a} / {b}");
        }
    }

    #[test]
    fn keeps_the_names_in_a_note() {
        let same = |a, b| same_names(a, b, "");
        assert!(!same("Song (A Dark Remix)", "Song (A White rmx)"));
        assert!(!same("Song (Cazzette Radio Mix)", "Song"));
        for (a, b) in [
            ("2 Times Gamba Club", "2 Times (Gamba Club)"),
            ("Get Loose - Tiësto Remix", "Get Loose (Tiesto Remix)"),
            (
                "Song (Sympho (A, B) Remix)",
                "Song (feat. A) (Sympho A, B Remix)",
            ),
            ("Song (Short Cut) [feat. Someone]", "Song"),
            (
                "Song (Remix) (part of “The Mix, Volume 3” DJ-mix)",
                "Song (RMX)",
            ),
        ] {
            assert!(same(a, b), "{a} / {b}");
        }
        assert_eq!(
            spelled("Single Girl - Married Girl"),
            spelled("Single Girl, Married Girl")
        );
        assert_ne!(spelled("Song (Single Short Version)"), spelled("SONG"));
        assert!(words("Song (part of “The Mix, Volume 3” DJ-mix)").is_empty());
        assert!(words("インストップデート").is_empty());
        for title in ["Song (インスト)", "Song (インストバージョン)"] {
            assert!(words(title).contains(&Word::Instrumental), "{title}");
        }
        assert_eq!(compare("Song (Short Cut)", "Song"), Agreement::IfAlone);
        assert_eq!(
            compare("Song (Club Remix)", "Song (Club Mix)"),
            Agreement::Same
        );
    }

    #[test]
    fn refuses_only_for_words_that_decide() {
        assert_eq!(compare("Song (Remix)", "Song (RMX)"), Agreement::Same);
        assert_eq!(
            compare("Song (Extended Mix)", "Song (Extended)"),
            Agreement::Same
        );
        assert_eq!(compare("Song (Club Mix)", "Song"), Agreement::Other);
        assert_eq!(compare("Song (2011 Remaster)", "Song"), Agreement::Same);
        assert_eq!(compare("Song (Clean)", "Song (Explicit)"), Agreement::Same);
        assert_eq!(compare("Song (Instrumental)", "Song"), Agreement::Other);
        assert_eq!(compare("Song (Radio Edit)", "Song"), Agreement::IfAlone);
        assert_eq!(
            compare("Song (Edit)", "Song (Radio Edit)"),
            Agreement::IfAlone
        );
        assert_eq!(compare("Song (Edit)", "Song (Radio)"), Agreement::Other);
        assert_eq!(compare("Song (VIP)", "Song"), Agreement::Unsure);
        assert_eq!(compare("Song (VIP Remix)", "Song"), Agreement::Other);
        assert!(only_fit(400_000, 430_000) && !only_fit(400_000, 441_000));
    }
}
