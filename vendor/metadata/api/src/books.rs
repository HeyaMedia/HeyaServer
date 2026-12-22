//! Evidence for one published edition. No filenames, chapter lists or account state.
use super::{Claims, Discovery, Hints};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BookFormat {
    Print,
    Ebook,
    Audiobook,
}

impl BookFormat {
    pub fn kind(self) -> &'static str {
        match self {
            Self::Print | Self::Ebook => "book",
            Self::Audiobook => "audiobook",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct BookIdentifiers {
    pub isbn: Option<String>,
    /// Open Library edition key (OL...M). Work keys never identify an edition.
    pub openlibrary: Option<String>,
    pub asin: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BookDetails {
    pub format: BookFormat,
    pub openlibrary_work: Option<String>,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default)]
    pub narrators: Vec<String>,
    /// Language of the edition or performance, independent of the catalog locale.
    pub language: Option<String>,
    pub publisher: Option<String>,
    /// Publication date of this edition, at year, month or day precision.
    pub published: Option<String>,
    pub edition: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BookLookup {
    pub title: Option<String>,
    #[serde(default)]
    pub ids: BookIdentifiers,
    pub details: BookDetails,
}

impl BookLookup {
    pub fn discovery(&self) -> Option<Discovery> {
        let ids = self.ids.claims()?;
        if !self.details.valid()
            || self.title.as_deref().is_some_and(|s| !book_text(s))
            || (self.title.is_none() && ids.is_empty())
        {
            return None;
        }
        Some(Discovery {
            kind: self.details.format.kind().into(),
            language: Some("en-US".into()),
            ids,
            query: self.title.clone(),
            hints: Some(Hints {
                book: Some(self.details.clone()),
                ..Default::default()
            }),
            ..Default::default()
        })
    }
}

/// Reject paths, URLs, control characters and oversized values at both boundaries.
pub fn book_text(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= 256
        && !value.contains(['/', '\\', '@'])
        && !value.chars().any(char::is_control)
}

impl BookDetails {
    pub fn valid(&self) -> bool {
        self.authors.len() <= 16
            && self.narrators.len() <= 16
            && (self.format == BookFormat::Audiobook || self.narrators.is_empty())
            && self
                .authors
                .iter()
                .chain(&self.narrators)
                .chain(&self.publisher)
                .chain(&self.edition)
                .all(|s| book_text(s))
            && self
                .openlibrary_work
                .as_deref()
                .is_none_or(|s| library_key(s, 'W'))
            && self.language.as_deref().is_none_or(|s| {
                s.len() <= 35
                    && s.split('-').enumerate().all(|(i, part)| {
                        (1..=8).contains(&part.len())
                            && part
                                .bytes()
                                .all(|b| b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
                    })
            })
            && self.published.as_deref().is_none_or(publication_date)
    }
}

pub fn publication_date(value: &str) -> bool {
    if !matches!(value.len(), 4 | 7 | 10) {
        return false;
    }
    let parts: Vec<_> = value.split('-').collect();
    if parts.len() > 3
        || !parts.iter().enumerate().all(|(i, s)| {
            s.len() == (if i == 0 { 4 } else { 2 }) && s.bytes().all(|b| b.is_ascii_digit())
        })
    {
        return false;
    }
    let year = parts[0].parse::<u32>().unwrap_or_default();
    let month = parts
        .get(1)
        .map_or(1, |s| s.parse::<u32>().unwrap_or_default());
    let day = parts
        .get(2)
        .map_or(1, |s| s.parse::<u32>().unwrap_or_default());
    let days = match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return false,
    };
    year > 0 && (1..=days).contains(&day)
}

fn library_key(s: &str, suffix: char) -> bool {
    s.strip_prefix("OL")
        .and_then(|s| s.strip_suffix(suffix))
        .is_some_and(|n| {
            (1..=18).contains(&n.len())
                && !n.starts_with('0')
                && n.bytes().all(|b| b.is_ascii_digit())
        })
}

impl BookIdentifiers {
    pub fn claims(&self) -> Option<Claims> {
        let mut ids = Claims::new();
        if let Some(value) = &self.isbn {
            ids.insert("isbn".into(), isbn13(value)?);
        }
        if let Some(value) = &self.openlibrary {
            let key = value.trim().to_ascii_uppercase();
            if !library_key(&key, 'M') {
                return None;
            }
            ids.insert("openlibrary".into(), key);
        }
        if let Some(value) = &self.asin {
            let key = value.trim().to_ascii_uppercase();
            if key.len() != 10 || !key.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return None;
            }
            ids.insert("asin".into(), key);
        }
        Some(ids)
    }

    pub fn normalize(ids: &Claims) -> Option<Claims> {
        let typed = Self {
            isbn: ids.get("isbn").cloned(),
            openlibrary: ids.get("openlibrary").cloned(),
            asin: ids.get("asin").cloned(),
        };
        typed
            .claims()
            .filter(|normalized| normalized.len() == ids.len())
    }
}

/// Check the original check digit before converting an ISBN-10 to its ISBN-13.
pub fn isbn13(value: &str) -> Option<String> {
    if value.len() > 128 {
        return None;
    }
    let text = value.trim().to_ascii_uppercase();
    let number = [
        "URN:ISBN:",
        "ISBN-13:",
        "ISBN-10:",
        "ISBN:",
        "ISBN-13 ",
        "ISBN-10 ",
        "ISBN ",
    ]
    .iter()
    .find_map(|prefix| text.strip_prefix(*prefix))
    .unwrap_or(&text);
    let mut digits = number.replace([' ', '-'], "");
    if digits.len() == 10 {
        let (body, check) = digits.split_at_checked(9)?;
        let last = if check == "X" {
            10
        } else {
            check.parse::<u32>().ok()?
        };
        let sum = body.chars().enumerate().try_fold(last, |sum, (i, c)| {
            Some(sum + (10 - i as u32) * c.to_digit(10)?)
        })?;
        if sum % 11 != 0 {
            return None;
        }
        digits = format!("978{body}");
    } else if digits.len() != 13 || !(digits.starts_with("978") || digits.starts_with("979")) {
        return None;
    }
    let body = digits.get(..12)?;
    let sum = body.chars().enumerate().try_fold(0u32, |sum, (i, c)| {
        Some(sum + (if i % 2 == 0 { 1 } else { 3 }) * c.to_digit(10)?)
    })?;
    let canonical = format!("{body}{}", (10 - sum % 10) % 10);
    (digits.len() == 12 || digits == canonical).then_some(canonical)
}
