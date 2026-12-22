//! What a subtitle title says about how much of the film the track covers.
//!
//! Releases seldom flag a signs and songs track as forced, so its title has to
//! say it. Only the title is read.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Coverage {
    /// Signs, songs, karaoke or foreign parts only. The dialogue is missing.
    Partial,
    /// The title says that the dialogue is there.
    Full,
}

const PARTIAL: &[&str] = &[
    "sign",
    "signs",
    "song",
    "songs",
    "karaoke",
    "lyrics",
    // French, German, Dutch.
    "panneaux",
    "chansons",
    "schilder",
    "lieder",
    // Spanish, Italian, Portuguese.
    "carteles",
    "canciones",
    "cartelli",
    "canzoni",
    "letreiros",
    "placas",
    "canções",
    "músicas",
    // Russian.
    "надписи",
    "песни",
];
const FORCED: &[&str] = &[
    "forced",
    "forcé",
    "forcés",
    "forciert",
    "forcierte",
    "erzwungen",
    "erzwungene",
    "forzado",
    "forzados",
    "forzato",
    "forzati",
    "forçado",
    "forçados",
    "forçada",
    "forçadas",
    "geforceerd",
    "wymuszone",
    "форсированные",
];
const FULL: &[&str] = &[
    "full",
    "complete",
    "complet",
    "completa",
    "completo",
    "completos",
    "completas",
    "vollständig",
    "полные",
    "sdh",
    "cc",
];
const DIALOGUE: &[&str] = &[
    "dialogue",
    "dialogues",
    "dialog",
    "dialoge",
    "diálogo",
    "diálogos",
    "dialoghi",
    "диалоги",
];
const NEGATIONS: &[&str] = &[
    "no", "non", "without", "sans", "sin", "sem", "senza", "ohne",
];
// Scripts without spaces between words.
const CJK_PARTIAL: &[&str] = &["看板", "歌詞", "歌词", "挿入歌", "強制", "强制", "강제"];
const CJK_FULL: &[&str] = &["完整", "全部", "对白", "對白", "台詞", "セリフ", "フル"];

/// `None` when the title says neither.
pub(super) fn coverage(title: &str) -> Option<Coverage> {
    let title = title.to_lowercase();
    // Words, keeping `&` for S&S.
    let mut words = Vec::new();
    for part in title.split(|c: char| !c.is_alphanumeric() && c != '&') {
        for (index, word) in part.split('&').enumerate() {
            if index > 0 {
                words.push("&");
            }
            if !word.is_empty() {
                words.push(word);
            }
        }
    }
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    let negated = words.windows(2).any(|pair| {
        NEGATIONS.contains(&pair[0]) && (PARTIAL.contains(&pair[1]) || FORCED.contains(&pair[1]))
    });
    let forced = has(FORCED) || title.contains("foreign parts") || title.contains("foreign only");
    let partial = forced
        || has(PARTIAL)
        || words
            .windows(3)
            .any(|w| w == ["s", "&", "s"] || w == ["op", "&", "ed"])
        || words.windows(2).any(|w| w == ["op", "ed"])
        || CJK_PARTIAL.iter().any(|word| title.contains(word));
    // "Full Subtitles + Signs & Songs" and "Dialogue & Signs" are whole tracks.
    let full = has(FULL) || CJK_FULL.iter().any(|word| title.contains(word));
    if full || (has(DIALOGUE) && !forced) {
        Some(Coverage::Full)
    } else if partial && !negated {
        Some(Coverage::Partial)
    } else {
        None
    }
}
