//! Read lyrics that say when each word is sung: TTML, LRC with words, and the
//! form in which LRCLIB keeps them.

use std::{borrow::Cow, collections::HashMap};

use roxmltree::{Document, Node};

use super::{Background, LyricLine, LyricWord, MAX_LINES, Romanized, timestamp};

const TTM: &str = "http://www.w3.org/ns/ttml#metadata";
/// The singers that a song can name.
const MAX_SINGERS: usize = 32;
const MAX_LANGUAGES: usize = 16;
const MAX_DEPTH: usize = 24;
/// All words of a song, sung in front and behind.
const MAX_WORDS: usize = 20_000;

fn attribute<'a>(node: &Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.attributes()
        .find(|a| a.name() == name)
        .map(|a| a.value())
}

/// `1:02:03.456`, `2:03.4`, `3.456` or `3.456s`, in milliseconds.
fn clock(text: &str) -> Option<i64> {
    let text = text.trim().trim_end_matches('s');
    let mut ms = 0f64;
    for part in text.split(':') {
        let sound = !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit() || c == b'.');
        ms = ms * 60.0 + part.parse::<f64>().ok().filter(|_| sound)?;
    }
    let ms = (ms * 1000.0).round();
    (ms <= 86_400_000.0).then_some(ms as i64)
}

/// The words below a line, in order. A space between two spans belongs to the
/// word before it, so that the words make the line.
///
/// None when it goes deeper than lyrics need. The count before the reader should
/// make sure of that already, but a mistake there must not end the server.
fn spans(
    node: Node,
    words: &mut Vec<LyricWord>,
    behind: &mut Vec<LyricWord>,
    back: bool,
    depth: usize,
) -> Option<()> {
    let depth = depth.checked_sub(1)?;
    for child in node.children() {
        let own: &mut Vec<LyricWord> = if back { &mut *behind } else { &mut *words };
        if child.is_text() {
            let text = child.text().unwrap_or_default();
            if let Some(last) = own.last_mut()
                && text.starts_with(char::is_whitespace)
                && !last.text.ends_with(' ')
            {
                last.text.push(' ');
            }
            continue;
        }
        if child.tag_name().name() != "span" {
            continue;
        }
        let role = child.attribute((TTM, "role")).unwrap_or_default();
        let at = attribute(&child, "begin").and_then(clock);
        let whole = child.children().all(|c| c.is_text());
        match at.filter(|_| whole) {
            Some(at_ms) if role.is_empty() => {
                let text: String = child.children().filter_map(|c| c.text()).collect();
                if !text.trim().is_empty() {
                    own.push(LyricWord {
                        at_ms,
                        end_ms: attribute(&child, "end").and_then(clock),
                        text,
                    });
                }
            }
            _ if role == "x-bg" => {
                // The gap before the voices behind belongs to neither.
                spans(child, words, behind, true, depth)?;
            }
            // Translations and spellings in other letters are not sung.
            _ if role.starts_with("x-") => {}
            _ => spans(child, words, behind, back, depth)?,
        }
    }
    Some(())
}

fn joined(words: &[LyricWord]) -> String {
    let text: String = words.iter().map(|word| word.text.as_str()).collect();
    text.trim().to_owned()
}

/// All that a line says, without translations and without the voices behind.
fn plain(node: Node, out: &mut String, depth: usize) -> Option<()> {
    let depth = depth.checked_sub(1)?;
    for child in node.children() {
        match child.tag_name().name() {
            _ if child.is_text() => out.push_str(child.text().unwrap_or_default()),
            "br" => out.push(' '),
            "span" if child.attribute((TTM, "role")).is_none() => plain(child, out, depth)?,
            _ => {}
        }
    }
    Some(())
}

/// Whether the elements lie in each other only as deep as lyrics need. A quoted
/// value can hold any sign, so quotes are followed. Comments, instructions and
/// other markup that could hide a level are refused.
fn shallow(data: &str) -> bool {
    let data = data.trim_start_matches('\u{feff}');
    let data = match data.strip_prefix("<?xml") {
        // The declaration, which has nothing but short values.
        Some(rest) => match rest.split_once("?>") {
            Some((inside, rest)) if !inside.contains(['<', '>']) => rest,
            _ => return false,
        },
        None => data,
    };
    let (mut depth, mut quote) = (0usize, None);
    // Where the open tag began, and the sign before this one.
    let (mut tag, mut before) = (None, b' ');
    let bytes = data.as_bytes();
    for (at, &c) in bytes.iter().enumerate() {
        match (tag, quote) {
            (Some(_), Some(open)) if c == open => quote = None,
            (Some(_), Some(_)) => {}
            (None, _) if c == b'<' => match bytes.get(at + 1) {
                None | Some(b'!' | b'?') => return false,
                Some(next) => tag = Some(*next == b'/'),
            },
            (None, _) => {}
            (Some(_), None) if c == b'<' => return false,
            (Some(_), None) if c == b'"' || c == b'\'' => quote = Some(c),
            (Some(closes), None) if c == b'>' => {
                if closes {
                    let Some(up) = depth.checked_sub(1) else {
                        return false;
                    };
                    depth = up;
                } else if before != b'/' {
                    depth += 1;
                }
                if depth > MAX_DEPTH {
                    return false;
                }
                tag = None;
            }
            _ => {}
        }
        before = c;
    }
    depth == 0 && tag.is_none()
}

/// Japanese lines in Latin letters by the key of their line, if the file has
/// them. Spellings of other languages are for their pronunciation only.
fn latin<'a>(document: &'a Document) -> Option<HashMap<&'a str, Vec<LyricWord>>> {
    let mut found = HashMap::new();
    for line in document
        .descendants()
        .filter(|node| node.tag_name().name() == "transliteration")
        .filter(|node| {
            attribute(node, "lang")
                .is_some_and(|lang| lang.starts_with("ja") && lang.contains("Latn"))
        })
        .flat_map(|node| node.children())
        .filter(|node| node.tag_name().name() == "text")
        .take(MAX_LINES)
    {
        let mut words = Vec::new();
        spans(line, &mut words, &mut Vec::new(), false, MAX_DEPTH)?;
        if words.is_empty() {
            words.push(LyricWord {
                at_ms: -1,
                end_ms: None,
                text: tidy(line)?,
            });
        }
        if let Some(key) = attribute(&line, "for")
            && words.len() <= MAX_WORDS
        {
            found.insert(key, words);
        }
    }
    Some(found)
}

/// Translations by the key of their line, each after its language.
fn translations<'a>(document: &'a Document) -> Option<HashMap<&'a str, Vec<(String, String)>>> {
    let mut found: HashMap<&str, Vec<(String, String)>> = HashMap::new();
    for (node, language) in document
        .descendants()
        .filter(|node| node.tag_name().name() == "translation")
        .filter_map(|node| Some((node, attribute(&node, "lang")?)))
        .take(MAX_LANGUAGES)
    {
        for line in node
            .children()
            .filter(|node| node.tag_name().name() == "text")
            .take(MAX_LINES)
        {
            let text = tidy(line)?;
            if let Some(key) = attribute(&line, "for")
                && !text.is_empty()
            {
                found
                    .entry(key)
                    .or_default()
                    .push((language.to_owned(), text));
            }
        }
    }
    Some(found)
}

/// The text of an element with single spaces.
fn tidy(node: Node) -> Option<String> {
    let mut text = String::new();
    plain(node, &mut text, MAX_DEPTH)?;
    Some(text.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// The spelling of the file. When the line has words, it must have the same.
fn romanized(spelled: &[LyricWord], words: &[LyricWord]) -> Option<Romanized> {
    let text = joined(spelled);
    let fits = words.is_empty()
        || spelled.len() == words.len()
            && spelled.iter().zip(words).all(|(a, b)| a.at_ms == b.at_ms);
    (fits && !text.is_empty()).then(|| Romanized {
        text,
        words: words
            .iter()
            .zip(spelled)
            .map(|(word, spelled)| LyricWord {
                at_ms: word.at_ms,
                end_ms: word.end_ms,
                text: spelled.text.clone(),
            })
            .collect(),
    })
}

pub(super) fn ttml(data: &str) -> Option<Vec<LyricLine>> {
    if !shallow(data) {
        return None;
    }
    // This reader knows no entities but those of XML itself, and opens nothing.
    let document = Document::parse(data).ok()?;
    let body = document
        .descendants()
        .find(|node| node.tag_name().name() == "body")?;
    // The head names the singers, the main one first.
    let mut singers: Vec<&str> = document
        .descendants()
        .filter(|node| node.tag_name().name() == "agent")
        .filter_map(|node| attribute(&node, "id"))
        .collect();
    let latin = latin(&document)?;
    let translations = translations(&document)?;
    let mut lines = Vec::new();
    for line in body
        .descendants()
        .filter(|node| node.tag_name().name() == "p")
    {
        let (mut words, mut behind) = (Vec::new(), Vec::new());
        spans(line, &mut words, &mut behind, false, MAX_DEPTH)?;
        let mut text = joined(&words);
        if words.is_empty() {
            text = tidy(line)?;
        }
        // A line with voices behind only is theirs.
        if text.is_empty() && !behind.is_empty() {
            words = std::mem::take(&mut behind);
            text = joined(&words);
        }
        if text.is_empty() {
            continue;
        }
        let singer = line
            .ancestors()
            .find_map(|node| node.attribute((TTM, "agent")))
            .and_then(|name| {
                singers.iter().position(|known| *known == name).or_else(|| {
                    singers.push(name);
                    Some(singers.len() - 1)
                })
            })
            .filter(|number| *number < MAX_SINGERS);
        let romanized = attribute(&line, "key")
            .and_then(|key| latin.get(key))
            .and_then(|spelled| romanized(spelled, &words));
        let mut given = attribute(&line, "key")
            .and_then(|key| translations.get(key))
            .cloned()
            .unwrap_or_default();
        for span in line
            .children()
            .filter(|node| node.attribute((TTM, "role")) == Some("x-translation"))
            .take(MAX_LANGUAGES)
        {
            let text = tidy(span)?;
            if let Some(language) = attribute(&span, "lang")
                && !text.is_empty()
            {
                given.push((language.to_owned(), text));
            }
        }
        lines.push(LyricLine {
            at_ms: attribute(&line, "begin")
                .and_then(clock)
                .or(words.first().map(|word| word.at_ms)),
            end_ms: attribute(&line, "end").and_then(clock),
            text,
            words,
            background: (!behind.is_empty()).then(|| Background {
                text: joined(&behind),
                words: behind,
                romanized: None,
                translation: None,
            }),
            romanized,
            translation: None,
            given,
            singer: singer.map(|number| number as u8 + 1),
        });
        if lines.len() > MAX_LINES {
            return None;
        }
    }
    finish(lines)
}

/// Lines in the order of time. When some have none, all are plain text: half
/// a timing would jump.
pub(super) fn finish(mut lines: Vec<LyricLine>) -> Option<Vec<LyricLine>> {
    let words: usize = lines
        .iter()
        .map(|line| line.words.len() + line.background.as_ref().map_or(0, |b| b.words.len()))
        .sum();
    if lines.is_empty() || lines.len() > MAX_LINES || words > MAX_WORDS {
        return None;
    }
    if lines.iter().any(|line| line.at_ms.is_none()) {
        for line in &mut lines {
            (line.at_ms, line.end_ms) = (None, None);
            line.words.clear();
            line.background = None;
            if let Some(romanized) = &mut line.romanized {
                romanized.words.clear();
            }
        }
    } else {
        lines.sort_by_key(|line| line.at_ms);
    }
    // One singer alone needs no side.
    if lines.iter().all(|line| line.singer == lines[0].singer) {
        for line in &mut lines {
            line.singer = None;
        }
    }
    Some(lines)
}

/// The words of a line such as `<00:01.20>Two <00:01.90>words`. The text before
/// the first time belongs to the line's own time.
pub(super) fn marked(line: &str, at: Option<i64>) -> Option<(String, Vec<LyricWord>)> {
    let mut words: Vec<LyricWord> = Vec::new();
    let mut next = at;
    let mut rest = line;
    let mut found = false;
    let mut add = |text: &str, at: Option<i64>| {
        if let Some(at_ms) = at.filter(|_| !text.trim().is_empty()) {
            words.push(LyricWord {
                at_ms,
                end_ms: None,
                text: text.to_owned(),
            });
        }
    };
    while let Some(open) = rest.find('<') {
        let Some((tag, after)) = rest[open + 1..].split_once('>') else {
            break;
        };
        let time = timestamp(tag)?;
        add(&rest[..open], next);
        (next, rest, found) = (Some(time), after, true);
    }
    add(rest, next);
    if !found || words.is_empty() {
        return None;
    }
    // An empty time at the end says when the last word ends.
    if rest.trim().is_empty()
        && let Some(last) = words.last_mut()
    {
        last.end_ms = next;
    }
    Some((joined(&words), words))
}

/// A value on one line of YAML: bare, or in either kind of quotes.
fn scalar(text: &str) -> Option<Cow<'_, str>> {
    let text = text.trim_matches(' ');
    if let Some(inner) = text.strip_prefix('\'') {
        return Some(inner.strip_suffix('\'')?.replace("''", "'").into());
    }
    if text.starts_with('"') {
        // The escapes that such a file uses are those of JSON.
        return serde_json::from_str::<String>(text).ok().map(Cow::from);
    }
    // Text over several lines is not read here.
    (!text.starts_with(['|', '>', '&', '*', '{', '['])).then_some(text.into())
}

/// The form of LRCLIB: a small file in YAML, always laid out the same way. Only
/// its lines are read. What looks different ends the reading.
pub(super) fn lyricsfile(data: &str) -> Option<Vec<LyricLine>> {
    let mut lines: Vec<LyricLine> = Vec::new();
    let mut inside = false;
    for raw in data.lines() {
        if raw.trim().is_empty() {
            continue;
        }
        if !raw.starts_with([' ', '-']) {
            inside = raw.trim_end() == "lines:";
            continue;
        }
        if !inside {
            continue;
        }
        let depth = raw.len() - raw.trim_start_matches(' ').len();
        let part = &raw[depth..];
        if let Some(value) = part.strip_prefix("- text:") {
            let text = scalar(value)?.into_owned();
            if depth == 0 {
                if lines.len() == MAX_LINES {
                    return None;
                }
                lines.push(LyricLine {
                    text: text.trim().to_owned(),
                    ..LyricLine::default()
                });
            } else {
                lines.last_mut()?.words.push(LyricWord {
                    at_ms: -1,
                    end_ms: None,
                    text,
                });
            }
            continue;
        }
        let (key, value) = part.split_once(':')?;
        let line = lines.last_mut()?;
        let time = || value.trim().parse::<i64>().ok().filter(|ms| *ms >= 0);
        match (depth, key) {
            (2, "start_ms") => line.at_ms = Some(time()?),
            (2, "end_ms") => line.end_ms = Some(time()?),
            (4, "start_ms") => line.words.last_mut()?.at_ms = time()?,
            (4, "end_ms") => line.words.last_mut()?.end_ms = Some(time()?),
            // Later versions can say more.
            _ => {}
        }
    }
    for line in &mut lines {
        if line.words.iter().any(|word| word.at_ms < 0) {
            line.words.clear();
        }
    }
    lines.retain(|line| !line.text.is_empty());
    finish(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(words: &[LyricWord]) -> Vec<(i64, Option<i64>, &str)> {
        words
            .iter()
            .map(|word| (word.at_ms, word.end_ms, word.text.as_str()))
            .collect()
    }

    const HEAD: &str =
        r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttm="http://www.w3.org/ns/ttml#metadata">"#;

    #[test]
    fn ttml_has_words_singers_and_voices_behind() {
        let lines = ttml(&format!(
            r#"{HEAD}<head><metadata><translations><text for="L1">Otro</text></translations></metadata></head>
            <body dur="0:09"><div>
              <p begin="0:05.0" end="0:06.5" ttm:agent="v2"><span begin="0:05.0" end="0:05.5">Later</span></p>
              <p begin="0:01.300" end="0:03.092" ttm:agent="v1"><span begin="0:01.300" end="0:01.725">fan</span><span begin="0:01.725" end="0:02">ta</span><span begin="0:02" end="0:02.5">sy</span> <span begin="0:02.5" end="0:03.092">&amp; you</span><span ttm:role="x-bg"><span begin="0:02.8" end="0:02.9">(Poor</span> <span begin="0:02.9" end="0:03.05">boy)</span></span><span ttm:role="x-translation">nada</span></p>
              <p begin="0:07"> </p>
            </div></body></tt>"#
        ))
        .unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "fantasy & you");
        assert_eq!((lines[0].at_ms, lines[0].end_ms), (Some(1300), Some(3092)));
        assert_eq!(
            said(&lines[0].words),
            [
                (1300, Some(1725), "fan"),
                (1725, Some(2000), "ta"),
                (2000, Some(2500), "sy "),
                (2500, Some(3092), "& you")
            ]
        );
        assert_eq!(
            said(&lines[0].background.as_ref().unwrap().words),
            [(2800, Some(2900), "(Poor "), (2900, Some(3050), "boy)")]
        );
        // Numbered in the order in which the file names them.
        assert_eq!((lines[0].singer, lines[1].singer), (Some(2), Some(1)));
    }

    #[test]
    fn ttml_with_times_of_lines_only_or_of_none() {
        let read = |body: &str| ttml(&format!("{HEAD}<body>{body}</body></tt>"));
        let lines = read(r#"<p begin="1:02:03.5">One<br/>two</p><p begin="4s">Three</p>"#).unwrap();
        assert_eq!(
            (lines[0].at_ms, lines[1].at_ms),
            (Some(4000), Some(3_723_500))
        );
        assert_eq!(lines[1].text, "One two");
        assert!(lines[0].words.is_empty() && lines[0].singer.is_none());
        let lines = read(r#"<p begin="0:04">One</p><p>Two</p>"#).unwrap();
        assert!(lines.iter().all(|line| line.at_ms.is_none()));
    }

    #[test]
    fn japanese_in_latin_letters_comes_from_the_file() {
        let read = |lang: &str, second: &str| {
            ttml(&format!(
                r#"{HEAD}<head><transliterations><transliteration xml:lang="{lang}"><text for="L1"><span begin="1" end="2">boku</span> <span begin="{second}" end="3">wa</span></text></transliteration></transliterations></head><body><p begin="1" key="L1"><span begin="1" end="2">僕</span><span begin="2" end="3">は</span></p></body></tt>"#
            ))
            .unwrap()
            .remove(0)
            .romanized
        };
        let found = read("ja-Latn", "2").unwrap();
        assert_eq!(found.text, "boku wa");
        assert_eq!(
            said(&found.words),
            [(1000, Some(2000), "boku "), (2000, Some(3000), "wa")]
        );
        // Other times or another language are not used.
        assert!(read("ja-Latn", "2.5").is_none() && read("en-Latn", "2").is_none());
    }

    #[test]
    fn translations_come_from_the_file() {
        let lines = ttml(&format!(
            r#"{HEAD}<head><translations><translation xml:lang="en-US"><text for="L1">I <span>love</span>
              you</text><text for="L9">Nobody</text></translation><translation><text for="L1">x</text></translation></translations></head><body><p begin="1" key="L1">Ich liebe dich</p><p begin="2" key="L2">Ja<span ttm:role="x-translation" xml:lang="en">Yes</span></p><p begin="3">Nein</p></body></tt>"#
        ))
        .unwrap();
        assert_eq!(lines[0].given, [("en-US".into(), "I love you".into())]);
        assert_eq!(lines[1].text, "Ja");
        assert_eq!(lines[1].given, [("en".into(), "Yes".into())]);
        assert!(lines[2].given.is_empty());
    }

    #[test]
    fn broken_or_hostile_ttml_is_refused() {
        let deep = |n: usize| {
            format!(
                "{HEAD}<body><p begin=\"1\">{}x{}</p></body></tt>",
                "<span>".repeat(n),
                "</span>".repeat(n)
            )
        };
        assert!(ttml(&deep(5)).is_some());
        assert!(ttml(&deep(100_000)).is_none());
        // Ways to hide a level from the count.
        let sly = |open: &str, n: usize| {
            format!(
                "{HEAD}<body><p begin=\"1\">{}x{}</p></body></tt>",
                open.repeat(n),
                "</span>".repeat(n)
            )
        };
        for open in [
            r#"<span x="/>">"#,
            r#"<span x='/>'>"#,
            r#"<span x="'/>">"#,
            r#"<span x="</a>">"#,
            "<?x > </a></a></a> ?><span>",
            "<?x > </a></a></a> ?><span x=\"/>\">",
            "<!-- </a></a> --><span>",
            "<![CDATA[</a></a>]]><span>",
        ] {
            for levels in [30, 50_000, 100_000] {
                let text = sly(open, levels);
                assert!(!shallow(&text) && ttml(&text).is_none(), "{open} {levels}");
            }
        }
        assert!(ttml(&sly(r#"<span x="/>">"#, 5)).is_some());
        let declared = format!("\u{feff}<?xml version=\"1.0\"?>{}", deep(3));
        assert!(shallow(&declared));
        // The readers stop by themselves too.
        let text = deep(40);
        let document = Document::parse(&text).unwrap();
        let line = document
            .descendants()
            .find(|n| n.tag_name().name() == "p")
            .unwrap();
        assert!(plain(line, &mut String::new(), MAX_DEPTH).is_none());
        assert!(spans(line, &mut Vec::new(), &mut Vec::new(), false, MAX_DEPTH).is_none());
        for bad in [
            "",
            "words",
            "<tt><body><p begin='1'>x</p>",
            "<tt><body></body></tt>",
            "<!DOCTYPE tt [<!ENTITY a 'aaaa'><!ENTITY b '&a;&a;'>]><tt><body><p>&b;</p></body></tt>",
            "<tt><body><p>&other;</p></body></tt>",
        ] {
            assert!(ttml(bad).is_none(), "{bad}");
        }
        let many = "<p begin='1'>x</p>".repeat(MAX_LINES + 2);
        assert!(ttml(&format!("{HEAD}<body>{many}</body></tt>")).is_none());
        for bad in [
            "",
            "1:",
            ":1",
            "-1",
            "1e3",
            "x",
            "99999999999999999999",
            "NaN",
            "inf",
        ] {
            assert_eq!(clock(bad), None, "{bad}");
        }
    }

    #[test]
    fn lrc_can_time_its_words() {
        let (text, words) = marked("<00:01.20>Two <00:01.90>words<00:02.50>", Some(1200)).unwrap();
        assert_eq!(text, "Two words");
        assert_eq!(
            said(&words),
            [(1200, None, "Two "), (1900, Some(2500), "words")]
        );
        let (_, words) = marked("One <00:03.00>two", Some(2000)).unwrap();
        assert_eq!(said(&words), [(2000, None, "One "), (3000, None, "two")]);
        assert!(marked("I <3 you", Some(0)).is_none());
        assert!(marked("a <b> c", Some(0)).is_none());
        assert!(marked("plain", Some(0)).is_none());
    }

    #[test]
    fn the_form_of_lrclib() {
        let lines = lyricsfile(concat!(
            "version: '1.0'\nmetadata:\n  title: 'lines:'\n  duration_ms: 200000\nlines:\n",
            "- text: I said, \"Ooh\"\n  start_ms: 2000\n  end_ms: 2500\n  words:\n",
            "  - text: 'I '\n    start_ms: 2039\n  - text: said, \"Ooh\"\n    start_ms: 2128\n",
            "- text: 'It''s'\n  start_ms: 1000\n  new: 1\n",
            "- text: \"\\u00e9t\\u00e9: 1\"\n  start_ms: 3000\n",
            "plain: |-\n  It's\n\n  - text: nothing\n",
        ))
        .unwrap();
        let texts: Vec<_> = lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(texts, ["It's", "I said, \"Ooh\"", "\u{e9}t\u{e9}: 1"]);
        assert_eq!(
            said(&lines[1].words),
            [(2039, None, "I "), (2128, None, "said, \"Ooh\"")]
        );
        assert_eq!(lines[1].end_ms, Some(2500));
        for bad in [
            "",
            "lines: []\n",
            "lines:\n  start_ms: 1\n",
            "lines:\n- text: &a x\n",
            "lines:\n- text: *a\n",
            "lines:\n- text: |-\n  start_ms: 1\n",
            "lines:\n- text: 'open\n",
            "lines:\n- text: x\n  start_ms: -5\n",
            "lines:\n- text: x\n  start_ms: many\n",
        ] {
            assert!(lyricsfile(bad).is_none(), "{bad}");
        }
        assert!(lyricsfile(&format!("lines:\n{}", "- text: x\n".repeat(MAX_LINES + 1))).is_none());
    }
}
