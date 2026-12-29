use heya_metadata_client::api::versions::only_fit;
pub fn name(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('’', "'")
        .to_lowercase()
}

// “Anubis, Part 2” and “Anubis (2)” are the same title. Keep all digits,
// including part numbers, and never drop edition words such as “special”.
pub fn episode_words(value: &str) -> Vec<&str> {
    let mut words: Vec<_> = value.split_whitespace().collect();
    if words.len() > 1 && matches!(words[0], "a" | "an") {
        words.remove(0);
    }
    if words.len() >= 3 && words.last().is_some_and(|n| n.parse::<u16>().is_ok()) {
        let part = words.len() - 2;
        if matches!(words[part], "part" | "pt") {
            words.remove(part);
        }
    }
    for word in &mut words {
        if *word == "grey" {
            *word = "gray";
        }
    }
    words
}

pub fn episode_title(value: &str) -> String {
    // A crossover may be labelled “(III)” in TMDb and “(3)” on disk.
    // Convert only a trailing parenthesized numeral and preserve its value.
    const PARTS: [&str; 10] = ["I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X"];
    let normalized = if let Some((title, part)) = value
        .trim()
        .strip_suffix(')')
        .and_then(|text| text.rsplit_once(" ("))
        && !title.is_empty()
        && let Some(index) = PARTS.iter().position(|&roman| roman == part)
    {
        name(&format!("{title} {}", index + 1))
    } else {
        name(value)
    };
    normalized
        .strip_prefix("the ")
        .unwrap_or(&normalized)
        .replace(['\'', '’'], "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether two lengths can belong to one song, once its title or code and its
/// place on the album agree. Rips add silence, and sources measure differently.
pub fn near(a: i64, b: i64) -> bool {
    only_fit(a, b)
}
