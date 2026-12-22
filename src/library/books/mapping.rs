//! Select only bibliographic fields. Keep source IDs, reader state and chapter order local.
use heya_metadata_client::api::{
    BookDetails, BookFormat, BookIdentifiers, BookLookup, Claims, Discovery, book_text, isbn13,
    publication_date,
};
use serde_json::Value;

pub(in crate::library) struct Evidence {
    book: BookLookup,
    conflict: bool,
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| book_text(s))
}

fn agree(slot: &mut Option<String>, value: Option<&str>, conflict: &mut bool) {
    if let Some(value) = value {
        if let Some(saved) = slot {
            *conflict |= saved.to_lowercase() != value.to_lowercase();
        } else {
            *slot = Some(value.to_owned());
        }
    }
}

fn credits(slot: &mut Vec<String>, values: Vec<String>, conflict: &mut bool) {
    if !values.is_empty() {
        if slot.is_empty() {
            *slot = values;
        } else {
            *conflict |= values
                .iter()
                .any(|name| !slot.iter().any(|s| s.eq_ignore_ascii_case(name)));
        }
    }
}

impl Evidence {
    pub(in crate::library) fn new(kind: &str) -> Self {
        Self {
            book: BookLookup {
                title: None,
                ids: BookIdentifiers::default(),
                details: BookDetails {
                    format: if kind == "audiobook" {
                        BookFormat::Audiobook
                    } else {
                        BookFormat::Ebook
                    },
                    authors: Vec::new(),
                    narrators: Vec::new(),
                    openlibrary_work: None,
                    language: None,
                    publisher: None,
                    published: None,
                    edition: None,
                },
            },
            conflict: false,
        }
    }

    pub(in crate::library) fn observe(
        &mut self,
        title: &str,
        creator: Option<&str>,
        year: Option<i32>,
        ids: &Claims,
        data: &Value,
    ) {
        let b = &mut self.book;
        let details = &mut b.details;
        let audio = details.format == BookFormat::Audiobook;
        let conflict = &mut self.conflict;

        // A track title often names a chapter. Only album tags can name its parent.
        let embedded = text(&data[if audio { "album" } else { "title" }]);
        agree(
            &mut b.title,
            Some(title.trim()).filter(|s| book_text(s)),
            conflict,
        );
        agree(&mut b.title, embedded, conflict);
        let mut authors: Vec<_> = data["authors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(text)
            .take(16)
            .map(str::to_owned)
            .collect();
        if authors.is_empty()
            && let Some(name) = text(&data["author"]).or_else(|| text(&data["albumartist"]))
        {
            authors.push(name.to_owned());
        }
        credits(&mut details.authors, authors, conflict);
        if let Some(name) = creator.map(str::trim).filter(|s| book_text(s)) {
            credits(&mut details.authors, vec![name.to_owned()], conflict);
        }
        if audio && let Some(name) = text(&data["narrator"]) {
            credits(&mut details.narrators, vec![name.to_owned()], conflict);
        }
        for (field, key) in [
            (&mut details.publisher, "publisher"),
            (&mut details.edition, "edition"),
            (&mut details.language, "language"),
            (&mut details.openlibrary_work, "openlibrary_work"),
        ] {
            agree(field, text(&data[key]), conflict);
        }
        if details
            .language
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("und"))
        {
            details.language = None;
        }
        let date = text(&data["date"])
            .or_else(|| text(&data["year"]))
            .and_then(|s| s.split('T').next())
            .filter(|s| publication_date(s));
        if let Some(date) = date {
            if let Some(saved) = &details.published {
                *conflict |= !(saved.starts_with(date) || date.starts_with(saved));
            }
            if details
                .published
                .as_ref()
                .is_none_or(|s| s.len() < date.len())
            {
                details.published = Some(date.to_owned());
            }
        }
        if let Some(year) = year.filter(|y| (1..=9999).contains(y)) {
            let prefix = format!("{year:04}");
            let saved = details.published.get_or_insert_with(|| prefix.clone());
            *conflict |= !saved.starts_with(&prefix);
        }

        for key in ["isbn", "isbn10", "isbn13", "asin", "openlibrary"] {
            for raw in [ids.get(key).map(String::as_str), text(&data[key])]
                .into_iter()
                .flatten()
            {
                match key {
                    "asin" => agree(&mut b.ids.asin, Some(raw), conflict),
                    "openlibrary" => agree(&mut b.ids.openlibrary, Some(raw), conflict),
                    _ => match isbn13(raw) {
                        Some(value) => agree(&mut b.ids.isbn, Some(&value), conflict),
                        None => *conflict = true,
                    },
                }
            }
        }
        for raw in data["identifiers"]
            .as_array()
            .into_iter()
            .flatten()
            .take(16)
            .chain(std::iter::once(&data["identifier"]))
            .filter_map(text)
        {
            if let Some(value) = isbn13(raw) {
                agree(&mut b.ids.isbn, Some(&value), conflict);
            } else if raw.starts_with("OL") && raw.ends_with('M') {
                agree(&mut b.ids.openlibrary, Some(raw), conflict);
            } else if raw.starts_with("OL") && raw.ends_with('W') {
                agree(&mut details.openlibrary_work, Some(raw), conflict);
            }
        }
    }

    pub(in crate::library) fn discovery(&self) -> Option<Discovery> {
        let mut book = self.book.clone();
        let mut conflict = self.conflict;
        if book.ids.claims().is_none() {
            book.ids = BookIdentifiers::default();
            conflict = true;
        }
        if !book.details.valid() {
            conflict = true;
            book.details.language = None;
            book.details.openlibrary_work = None;
        }
        let mut evidence = book.discovery()?;
        // Keep a valid ID available for review even if the embedded and local titles differ.
        evidence.hints.as_mut()?.book_conflict = conflict;
        Some(evidence)
    }
}
