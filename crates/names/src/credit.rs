/// Text that can stand between two artists. "AC/DC" and "W&W" have no spaces.
pub const SEPARATORS: [&str; 11] = [
    " & ",
    " / ",
    ", ",
    " feat. ",
    " feat ",
    " ft. ",
    " ft ",
    " featuring ",
    " x ",
    " vs. ",
    " vs ",
];

/// Words that join artists but also stand inside many names, so the text alone
/// never cuts at them. Tags or a matched credit must name both sides.
const WORDS: [&str; 5] = [" and ", " with ", " presents ", " pres. ", " pres "];

/// The separators of a credit as byte ranges.
pub fn separators(credit: &str, words: bool) -> Vec<(usize, usize)> {
    let words = if words { &WORDS[..] } else { &[] };
    let lower = credit.to_ascii_lowercase();
    let mut found = Vec::new();
    let mut at = 0;
    while at < lower.len() {
        let here = SEPARATORS.iter().chain(words).find(|s| {
            lower.as_bytes()[at..].starts_with(s.as_bytes()) && credit.is_char_boundary(at)
        });
        match here {
            Some(separator) => {
                found.push((at, at + separator.len()));
                at += separator.len();
            }
            None => at += 1,
        }
    }
    found
}

/// The credit cut at every separator that is not a word of its own.
pub fn pieces(credit: &str) -> Vec<(&str, &str)> {
    let mut result = Vec::new();
    let mut start = 0;
    let cuts = separators(credit, false);
    for (from, to) in cuts.into_iter().chain([(credit.len(), credit.len())]) {
        let name = credit[start..from].trim();
        if name.is_empty() {
            return Vec::new();
        }
        result.push((name, &credit[from..to]));
        start = to;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_complete_credit_splits_without_other_evidence() {
        assert_eq!(
            pieces("First & Second feat. Third"),
            [("First", " & "), ("Second", " feat. "), ("Third", "")]
        );
        assert_eq!(pieces("First and Second"), [("First and Second", "")]);
        assert!(pieces("First & ").is_empty());
    }
}
