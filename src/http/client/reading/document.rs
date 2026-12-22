use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{Source, invalid, state::Cursor};
use crate::http::{ApiError, client::display::ReaderFormat};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(in crate::http::client) struct Locator {
    href: String,
    progression: f64,
}

#[derive(Deserialize)]
pub(super) struct Saved {
    pub file: Uuid,
    pub locator: Option<Locator>,
}

pub(super) struct Book<'a> {
    pub source: &'a Source,
    pub format: ReaderFormat,
}

pub(super) struct Place {
    pub position: i64,
    pub unit: &'static str,
    pub fraction: Option<f64>,
    pub finished: bool,
    pub locator: Option<Locator>,
}

impl Place {
    pub fn active(&self) -> bool {
        self.position > 0 || self.locator.as_ref().is_some_and(|l| l.progression > 0.0)
    }

    pub fn into_cursor(self, file: Uuid) -> Result<Cursor, ApiError> {
        let (position, unit, page) = if self.unit == "chapter" {
            (
                (self.fraction.unwrap_or_default() * 100.0).ceil() as i64,
                "percent",
                None,
            )
        } else {
            (
                self.position,
                "page",
                Some(i32::try_from(self.position).map_err(|_| invalid())?),
            )
        };
        let (spine_item, progression) = match self.locator {
            Some(locator) => (Some(locator.href), Some(locator.progression as f32)),
            None => (None, None),
        };
        Ok(Cursor {
            position,
            position_unit: unit.into(),
            finished: self.finished,
            reading_file_id: Some(file),
            reading_spine_item: spine_item,
            reading_page: page,
            reading_progression: progression,
            audiobook_chapter_id: None,
        })
    }
}

impl<'a> Book<'a> {
    pub fn select(sources: &'a [Source], preferred: Option<Uuid>) -> Option<Self> {
        let preferred = preferred.and_then(|id| sources.iter().find(|source| source.id == id));
        preferred.into_iter().chain(sources).find_map(|source| {
            let format = ReaderFormat::select(source.size_bytes, &source.probe)?;
            Some(Self { source, format })
        })
    }

    pub fn pages(&self) -> Option<i64> {
        self.source.probe["pages"].as_i64().filter(|&n| n > 0)
    }

    fn spine(&self) -> &[Value] {
        self.source.probe["spine"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn default_unit(&self) -> &'static str {
        match self.format {
            ReaderFormat::Epub => "chapter",
            ReaderFormat::Pdf | ReaderFormat::Cbz => "page",
        }
    }

    fn place(&self, position: i64, finished: bool, locator: Option<Locator>) -> Place {
        let unit = self.default_unit();
        let fraction = if finished {
            Some(1.0)
        } else if let Some(locator) = &locator {
            let weight = |section: &Value| section["chars"].as_u64().unwrap_or(1) as f64;
            let index = position as usize;
            let total: f64 = self.spine().iter().map(weight).sum();
            let prefix: f64 = self.spine().iter().take(index).map(weight).sum();
            let section = self.spine().get(index).map_or(0.0, weight);
            let fraction = if total > 0.0 {
                (prefix + locator.progression * section) / total
            } else {
                (position as f64 + locator.progression) / self.spine().len() as f64
            };
            Some(fraction.clamp(0.0, 1.0))
        } else if position == 0 {
            Some(0.0)
        } else {
            self.pages()
                .map(|total| (position as f64 / total as f64).min(1.0))
        };
        Place {
            position,
            unit,
            fraction,
            finished,
            locator,
        }
    }

    fn character_locator(&self, position: i64) -> Option<(i64, Locator)> {
        let mut remaining = u64::try_from(position).ok()?;
        let lengths: Vec<_> = self
            .spine()
            .iter()
            .map(|section| section["chars"].as_u64())
            .collect::<Option<_>>()?;
        let last = lengths.iter().rposition(|&length| length > 0)?;
        for (index, length) in lengths.into_iter().enumerate() {
            if remaining < length || (index == last && remaining == length) {
                let href = self.spine()[index]["href"].as_str()?.to_owned();
                let progression = remaining as f64 / length as f64;
                return Some((index as i64, Locator { href, progression }));
            }
            remaining = remaining.checked_sub(length)?;
        }
        None
    }

    pub fn validate(
        &self,
        position: i64,
        unit: &str,
        finished: bool,
        locator: Option<Locator>,
    ) -> Result<Place, ApiError> {
        if unit == "character" && locator.is_none() && matches!(self.format, ReaderFormat::Epub) {
            let (index, locator) = self.character_locator(position).ok_or_else(invalid)?;
            return Ok(self.place(index, finished, Some(locator)));
        }
        if position < 0 || unit != self.default_unit() {
            return Err(invalid());
        }
        let locator = match self.format {
            ReaderFormat::Epub => {
                let href = self
                    .spine()
                    .get(position as usize)
                    .and_then(|section| section["href"].as_str())
                    .filter(|href| !href.is_empty())
                    .ok_or_else(invalid)?;
                match locator {
                    Some(locator)
                        if href == locator.href && (0.0..=1.0).contains(&locator.progression) =>
                    {
                        Some(locator)
                    }
                    Some(_) => return Err(invalid()),
                    None => Some(Locator {
                        href: href.into(),
                        progression: 0.0,
                    }),
                }
            }
            ReaderFormat::Pdf | ReaderFormat::Cbz => {
                if locator.is_some() || self.pages().is_some_and(|total| position > total) {
                    return Err(invalid());
                }
                None
            }
        };
        Ok(self.place(position, finished, locator))
    }

    pub fn project(
        &self,
        position: Option<i64>,
        unit: Option<&str>,
        finished: bool,
        saved: Option<&Saved>,
    ) -> Place {
        if saved.is_none_or(|saved| saved.file == self.source.id) {
            let locator = saved.and_then(|saved| saved.locator.clone());
            let index = locator
                .as_ref()
                .and_then(|locator| {
                    self.spine()
                        .iter()
                        .position(|section| section["href"] == locator.href)
                })
                .map(|index| index as i64);
            if let Some(position) = index.or(position.filter(|_| unit == Some("page")))
                && let Ok(place) = self.validate(position, self.default_unit(), finished, locator)
            {
                return place;
            }
            if finished && saved.is_none() {
                return self.place(0, true, None);
            }
        }
        self.place(0, false, None)
    }
}
