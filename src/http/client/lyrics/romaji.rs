//! Japanese text in Latin letters, as people who learn the language type it.
//! A dictionary gives the reading of each word. Readings in songs are often
//! special, so a wrong word now and then is expected.
use std::{borrow::Cow, ops::Range, path::Path};

use lindera::{dictionary::load_dictionary, mode::Mode, segmenter::Segmenter};
use unicode_normalization::UnicodeNormalization;

pub(super) struct Reader(Segmenter);

/// Latin letters for the text that begins at `at`.
#[derive(Debug)]
struct Piece {
    at: usize,
    text: String,
}

/// One word of the dictionary.
struct Word<'a> {
    at: usize,
    surface: &'a str,
    kind: String,
    detail: String,
    /// In katakana, as it is spoken. None for what is not Japanese.
    reading: Option<String>,
}

/// Whether a text has kana. Chinese has none.
pub(super) fn is_japanese(text: &str) -> bool {
    text.chars().any(is_kana)
}

fn is_kana(c: char) -> bool {
    matches!(c, 'ぁ'..='ゖ' | 'ァ'..='ヺ')
}

/// Kana and the signs that are read as words, unlike `%`.
fn is_letter(c: char) -> bool {
    is_kana(c)
        || matches!(c, 'ー' | '々' | '〆' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}')
}

fn katakana(c: char) -> char {
    match c {
        'ぁ'..='ゖ' => char::from_u32(c as u32 + 0x60).unwrap_or(c),
        _ => c,
    }
}

/// A text whose Japanese is kana only, in Latin letters. It needs no dictionary,
/// so words run on as they are written. Other signs stay.
pub(crate) fn spelled(text: &str) -> String {
    let mut out = Vec::new();
    let mut run = Vec::new();
    for (at, c) in text.char_indices() {
        if is_kana(c) || c == 'ー' {
            run.push((at, katakana(c)));
            continue;
        }
        latin(&std::mem::take(&mut run), &mut out);
        out.push(Piece {
            at,
            text: foreign(c.encode_utf8(&mut [0; 4])),
        });
    }
    latin(&run, &mut out);
    out.into_iter().map(|piece| piece.text).collect()
}

impl Reader {
    pub(super) fn open(folder: &Path) -> anyhow::Result<Self> {
        let folder = folder
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("dictionary folder is not text"))?;
        let dictionary = load_dictionary(folder).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(Self(Segmenter::new(Mode::Normal, dictionary, None)))
    }

    /// The text of these parts of one line, in order. They keep their number,
    /// so each keeps its time. A part can be empty when the one before it has
    /// the reading of a word that both share.
    pub(super) fn parts(&self, parts: &[&str]) -> Option<Vec<String>> {
        let line = parts.concat();
        let pieces = pieces(&self.words(&line)?);
        let mut out = vec![String::new(); parts.len()];
        let (mut number, mut end) = (0, parts.first()?.len());
        for piece in pieces {
            while piece.at >= end && number + 1 < parts.len() {
                number += 1;
                end += parts[number].len();
            }
            out[number].push_str(&piece.text);
        }
        if let Some(last) = out.iter_mut().rev().find(|part| !part.is_empty()) {
            last.truncate(last.trim_end().len());
        }
        if let Some(first) = out.iter_mut().find(|part| !part.is_empty()) {
            *first = first.trim_start().to_owned();
        }
        Some(out)
    }

    fn words<'a>(&self, line: &'a str) -> Option<Vec<Word<'a>>> {
        let mut words = Vec::new();
        for mut token in self.0.segment(Cow::Borrowed(line)).ok()? {
            let range: Range<usize> = token.byte_start..token.byte_end;
            let surface = line.get(range.clone())?;
            let details = token.details();
            let of = |n: usize| details.get(n).copied().unwrap_or_default().to_owned();
            let reading = match (details.get(7), details.get(8)) {
                (Some(read), Some(said)) if *read != "*" => Some(spoken(read, said)),
                _ => surface
                    .chars()
                    .all(|c| is_kana(c) || c == 'ー')
                    .then(|| surface.chars().map(katakana).collect()),
            };
            words.push(Word {
                at: range.start,
                surface,
                kind: of(0),
                detail: of(1),
                // Signs stand for themselves, and Latin words too.
                reading: reading.filter(|_| surface.chars().any(is_letter)),
            });
        }
        // What the dictionary leaves out, such as spaces, stands for itself.
        let mut all = Vec::with_capacity(words.len());
        let mut at = 0;
        let gap = |from: usize, to: usize| Word {
            at: from,
            surface: &line[from..to],
            kind: String::new(),
            detail: String::new(),
            reading: None,
        };
        for word in words {
            if word.at > at {
                all.push(gap(at, word.at));
            }
            at = word.at + word.surface.len();
            all.push(word);
        }
        if at < line.len() {
            all.push(gap(at, line.len()));
        }
        Some(all)
    }
}

/// The reading, with the sounds of the particles wa and e.
fn spoken(reading: &str, said: &str) -> String {
    if reading.chars().count() != said.chars().count() {
        return reading.to_owned();
    }
    reading
        .chars()
        .zip(said.chars())
        .map(|pair| match pair {
            ('ハ', 'ワ') => 'ワ',
            ('ヘ', 'エ') => 'エ',
            (read, _) => read,
        })
        .collect()
}

/// Whether this word is written as the ending of the one before it.
fn joins(before: &Word, word: &Word) -> bool {
    let changes = |word: &Word| matches!(word.kind.as_str(), "動詞" | "形容詞" | "助動詞");
    let starts = |all: &[&str]| all.iter().any(|start| word.surface.starts_with(start));
    match (word.kind.as_str(), word.detail.as_str()) {
        _ if before.kind == "接頭詞" => true,
        // No word begins like this: nikotto, saisaisaa.
        _ if starts(&["っ", "ッ", "ー"]) => true,
        ("助動詞", _) => changes(before),
        ("動詞", "接尾") | ("名詞", "接尾") => true,
        // Short forms: tabeteru, tabechau, tabetoku, tabeteku, itterasshai.
        ("動詞", "非自立") => {
            changes(before) && starts(&["て", "で", "ち", "じゃ", "と", "ど"])
                || word.surface == "く"
                || starts(&["らっしゃ"])
        }
        ("助詞", "接続助詞" | "並立助詞") => {
            changes(before)
                && [
                    "て",
                    "で",
                    "ば",
                    "ちゃ",
                    "じゃ",
                    "ながら",
                    "つつ",
                    "たり",
                    "だり",
                ]
                .contains(&word.surface)
        }
        _ => false,
    }
}

fn pieces(words: &[Word]) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::new();
    let mut at = 0;
    while at < words.len() {
        let Some(first) = &words[at].reading else {
            let text = foreign(words[at].surface);
            let other = |c: char| !c.is_ascii() && c.is_alphanumeric();
            // Latin letters and numbers right behind a Japanese word.
            let after = at > 0
                && words[at - 1].reading.is_some()
                && text.starts_with(|c: char| c.is_alphanumeric() || matches!(c, '(' | '['));
            if after || words[at].surface.contains(other) {
                space(&mut out);
            }
            if !(text.trim().is_empty() && out.last().is_none_or(|p| p.text.ends_with(' '))) {
                out.push(Piece {
                    at: words[at].at,
                    text,
                });
            }
            at += 1;
            continue;
        };
        // A word with its endings, so that a small tsu sees what follows.
        let mut kana = placed(&words[at], first);
        while let Some(next) = words.get(at + 1).filter(|next| joins(&words[at], next))
            && let Some(reading) = &next.reading
        {
            kana.extend(placed(next, reading));
            at += 1;
        }
        at += 1;
        space(&mut out);
        latin(&kana, &mut out);
    }
    out
}

/// A space before a word, unless the line begins or a bracket opens.
fn space(out: &mut [Piece]) {
    if let Some(last) = out.last_mut()
        && !last.text.ends_with([' ', '(', '[', '"', '-', '~', '/'])
    {
        last.text.push(' ');
    }
}

/// Signs and letters of other scripts, in their usual width.
fn foreign(text: &str) -> String {
    text.chars()
        .flat_map(|c| match c {
            '、' | '，' => ", ".chars().collect::<Vec<_>>(),
            '。' => ". ".chars().collect(),
            '・' | '\u{3000}' => vec![' '],
            '「' | '『' => " \"".chars().collect(),
            '」' | '』' => "\" ".chars().collect(),
            '（' => " (".chars().collect(),
            '）' => ") ".chars().collect(),
            '〜' | '～' => vec!['~'],
            '…' => "...".chars().collect(),
            c => std::iter::once(c).nfkc().collect(),
        })
        .collect()
}

/// Each kana of a reading with the place in the line that it belongs to. Kana
/// at both ends of the word stand for themselves. All else belongs to the first
/// sign between them.
fn placed(word: &Word, reading: &str) -> Vec<(usize, char)> {
    let signs: Vec<(usize, char)> = word
        .surface
        .char_indices()
        .map(|(at, c)| (word.at + at, katakana(c)))
        .collect();
    let kana: Vec<char> = reading.chars().collect();
    let same = |a: char, b: char| {
        a == b || matches!((a, b), ('ハ', 'ワ') | ('ヘ', 'エ')) && signs.len() == kana.len()
    };
    let head = signs
        .iter()
        .zip(&kana)
        .take_while(|(sign, kana)| same(sign.1, **kana))
        .count();
    let tail = signs[head..]
        .iter()
        .rev()
        .zip(kana[head..].iter().rev())
        .take_while(|(sign, kana)| same(sign.1, **kana))
        .count();
    let middle = signs
        .get(head)
        .filter(|_| head < signs.len() - tail)
        .or(signs.last())
        .map_or(word.at, |sign| sign.0);
    kana.iter()
        .enumerate()
        .map(|(n, c)| {
            let at = if n < head {
                signs[n].0
            } else if n >= kana.len() - tail {
                signs[signs.len() - (kana.len() - n)].0
            } else {
                middle
            };
            (at, *c)
        })
        .collect()
}

fn latin(kana: &[(usize, char)], out: &mut Vec<Piece>) {
    let mut n = 0;
    // A small tsu that waits for the sound it doubles.
    let mut double: Option<usize> = None;
    while n < kana.len() {
        let (at, c) = kana[n];
        n += 1;
        if c == 'ッ' {
            double = Some(at);
            continue;
        }
        if c == 'ー' {
            let vowel = out
                .last()
                .and_then(|piece| piece.text.chars().last())
                .filter(|c| "aiueo".contains(*c));
            out.extend(vowel.map(|vowel| Piece {
                at,
                text: vowel.into(),
            }));
            continue;
        }
        let next = kana.get(n).map(|next| next.1);
        let pair = next.and_then(|next| two(c, next));
        n += usize::from(pair.is_some());
        let text = match pair {
            Some(text) => text.into_owned(),
            None if c == 'ン' => match next {
                Some('ア' | 'イ' | 'ウ' | 'エ' | 'オ' | 'ヤ' | 'ユ' | 'ヨ') => "n'".into(),
                _ => "n".into(),
            },
            None => one(c).map_or_else(|| c.to_string(), str::to_owned),
        };
        if let Some(at) = double.take()
            && let Some(first) = text.chars().next().filter(|c| !"aiueon".contains(*c))
        {
            let first = if text.starts_with("ch") { 't' } else { first };
            out.push(Piece {
                at,
                text: first.into(),
            });
        }
        out.push(Piece { at, text });
    }
}

/// A kana with a small one behind it.
fn two(c: char, small: char) -> Option<Cow<'static, str>> {
    let vowel = match small {
        'ャ' => "a",
        'ュ' => "u",
        'ョ' => "o",
        'ァ' => "a",
        'ィ' => "i",
        'ゥ' => "u",
        'ェ' => "e",
        'ォ' => "o",
        _ => return None,
    };
    let start = match (c, small) {
        ('シ', 'ィ') | ('チ', 'ィ') | ('ジ', 'ィ') => return None,
        ('シ', _) => "sh",
        ('チ', _) => "ch",
        ('ジ' | 'ヂ', _) => "j",
        ('キ' | 'ギ' | 'ニ' | 'ヒ' | 'ビ' | 'ピ' | 'ミ' | 'リ', 'ャ' | 'ュ' | 'ョ') => {
            let start = one(c)?.trim_end_matches('i');
            return Some(format!("{start}y{vowel}").into());
        }
        ('フ', 'ュ') => "fy",
        ('フ', _) => "f",
        ('ヴ', _) => "v",
        ('ウ', 'ィ' | 'ェ' | 'ォ') => "w",
        ('ツ', _) => "ts",
        ('テ', 'ィ') | ('ト', 'ゥ') => "t",
        ('デ', 'ィ') | ('ド', 'ゥ') => "d",
        ('デ', 'ュ') => "dy",
        ('テ', 'ュ') => "ty",
        ('イ', 'ェ') => "y",
        ('ク', 'ァ' | 'ィ' | 'ェ' | 'ォ') => "kw",
        ('グ', 'ァ') => "gw",
        _ => return None,
    };
    Some(format!("{start}{vowel}").into())
}

fn one(c: char) -> Option<&'static str> {
    const ROWS: [(&str, &str); 5] = [
        (
            "アカサタナハマヤラワガザダバパァャヮ",
            "a ka sa ta na ha ma ya ra wa ga za da ba pa a ya wa",
        ),
        (
            "イキシチニヒミリヰギジヂビピィ",
            "i ki shi chi ni hi mi ri i gi ji ji bi pi i",
        ),
        (
            "ウクスツヌフムユルグズヅブプヴゥュ",
            "u ku su tsu nu fu mu yu ru gu zu zu bu pu vu u yu",
        ),
        (
            "エケセテネヘメレヱゲゼデベペェ",
            "e ke se te ne he me re e ge ze de be pe e",
        ),
        (
            "オコソトノホモヨロヲゴゾドボポォョ",
            "o ko so to no ho mo yo ro o go zo do bo po o yo",
        ),
    ];
    ROWS.iter().find_map(|(kana, latin)| {
        let n = kana.chars().position(|k| k == c)?;
        latin.split(' ').nth(n)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(surface: &'static str, kind: &str, detail: &str, reading: &str) -> Word<'static> {
        Word {
            at: 0,
            surface,
            kind: kind.into(),
            detail: detail.into(),
            reading: (!reading.is_empty()).then(|| reading.into()),
        }
    }

    fn said(mut words: Vec<Word>) -> String {
        let mut at = 0;
        for word in &mut words {
            word.at = at;
            at += word.surface.len();
        }
        let text: String = pieces(&words).into_iter().map(|piece| piece.text).collect();
        text.trim().to_owned()
    }

    fn kana(text: &str) -> String {
        let kana: Vec<_> = text.chars().enumerate().collect();
        let mut out = Vec::new();
        latin(&kana, &mut out);
        out.into_iter().map(|piece| piece.text).collect()
    }

    #[test]
    fn every_kana_has_its_letters() {
        for c in 'ァ'..='ヴ' {
            if !matches!(c, 'ッ' | 'ン') {
                assert!(one(c).is_some(), "{c}");
            }
        }
        for (text, latin) in [
            ("キャット", "kyatto"),
            ("マッチャ", "matcha"),
            ("ザッシ", "zasshi"),
            ("ホンヤ", "hon'ya"),
            ("コンナ", "konna"),
            ("トウキョウ", "toukyou"),
            ("パーティー", "paatii"),
            ("ジュワ", "juwa"),
            ("ファン", "fan"),
            ("アッ", "a"),
            ("ツヅク", "tsuzuku"),
            ("ヴァイオリン", "vaiorin"),
        ] {
            assert_eq!(kana(text), latin);
        }
    }

    #[test]
    fn endings_join_and_particles_follow_the_sound() {
        assert_eq!(spoken("ハ", "ワ"), "ワ");
        assert_eq!(
            said(vec![
                word("ニコ", "名詞", "一般", "ニコ"),
                word("っと", "助詞", "格助詞", "ット"),
                word("いっ", "動詞", "自立", "イッ"),
                word("て", "助詞", "接続助詞", "テ"),
                word("く", "動詞", "非自立", "ク"),
                word("さ", "助詞", "終助詞", "サ"),
                word("ー", "名詞", "一般", "ー"),
            ]),
            "nikotto itteku saa"
        );
        assert_eq!(spoken("コンニチハ", "コンニチワ"), "コンニチワ");
        assert_eq!(spoken("トウキョウ", "トーキョー"), "トウキョウ");
        assert_eq!(
            said(vec![
                word("動け", "動詞", "自立", "ウゴケ"),
                word("なく", "助動詞", "*", "ナク"),
                word("なっ", "動詞", "自立", "ナッ"),
                word("て", "助詞", "接続助詞", "テ"),
            ]),
            "ugokenaku natte"
        );
        assert_eq!(
            said(vec![
                word("One", "名詞", "固有名詞", ""),
                word(" ", "", "", ""),
                word("up", "名詞", "固有名詞", ""),
                word("僕", "名詞", "代名詞", "ボク"),
                word("は", "助詞", "係助詞", "ワ"),
                word("、", "記号", "読点", ""),
            ]),
            "One up boku wa,"
        );
    }

    #[test]
    fn a_space_stands_where_japanese_meets_latin_letters() {
        let latin = |text| word(text, "名詞", "固有名詞", "");
        let me = || word("僕", "名詞", "代名詞", "ボク");
        for (words, text) in [
            (
                vec![me(), latin("I"), latin(" "), latin("love")],
                "boku I love",
            ),
            (vec![latin("My"), me()], "My boku"),
            (
                vec![me(), latin(" "), latin("My"), latin(" "), me()],
                "boku My boku",
            ),
            (vec![me(), latin("\u{3000}"), latin("Ｍｙ")], "boku My"),
            (vec![me(), latin("2")], "boku 2"),
            (vec![me(), latin("(yeah)")], "boku (yeah)"),
            (vec![me(), latin("!"), latin("Hey")], "boku!Hey"),
            (vec![me(), latin("...")], "boku..."),
            (vec![latin("100"), latin("%")], "100%"),
        ] {
            assert_eq!(said(words), text);
        }
        // The word before it carries the space, as everywhere.
        let mut words = vec![me(), latin("I")];
        words[1].at = "僕".len();
        let pieces: Vec<String> = pieces(&words).into_iter().map(|piece| piece.text).collect();
        assert_eq!(pieces, ["bo", "ku ", "I"]);
    }
}
