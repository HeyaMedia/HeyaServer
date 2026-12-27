//! The writing system of a name.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Script {
    Latin,
    Greek,
    Cyrillic,
    Hebrew,
    Arabic,
    /// Chinese characters and kana: one title often has both.
    Chinese,
    Hangul,
    Other,
}

/// The script of a name. Many names add Latin words to another script, so any
/// other script counts before Latin. None without letters, as in "1999".
pub fn script(name: &str) -> Option<Script> {
    let mut latin = false;
    for c in name.chars().filter(|c| c.is_alphabetic()) {
        let script = match c as u32 {
            ..0x250 | 0x1e00..=0x1eff | 0x2c60..=0x2c7f | 0xa720..=0xa7ff | 0xff21..=0xff5a => {
                latin = true;
                continue;
            }
            // Letters of the phonetic alphabet and marks stand in any script.
            0x250..=0x36f => continue,
            0x370..=0x3ff | 0x1f00..=0x1fff => Script::Greek,
            0x400..=0x52f => Script::Cyrillic,
            0x590..=0x5ff => Script::Hebrew,
            0x600..=0x6ff | 0x750..=0x77f => Script::Arabic,
            0x1100..=0x11ff | 0x3130..=0x318f | 0xac00..=0xd7af => Script::Hangul,
            0x3005..=0x30ff
            | 0x31f0..=0x31ff
            | 0x3400..=0x9fff
            | 0xf900..=0xfaff
            | 0xff66..=0xff9f
            | 0x20000..=0x3ffff => Script::Chinese,
            _ => Script::Other,
        };
        return Some(script);
    }
    latin.then_some(Script::Latin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latin_words_do_not_hide_another_script() {
        assert_eq!(script("LOVE LETTER 愛"), Some(Script::Chinese));
        assert_eq!(script("Voilà (feat. Émile)"), Some(Script::Latin));
        assert_eq!(script("Кино - Kino"), Some(Script::Cyrillic));
        assert_eq!(script("4′33″"), None);
    }
}
