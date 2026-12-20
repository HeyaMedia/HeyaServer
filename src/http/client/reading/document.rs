use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{Legacy, Source, invalid};
use crate::http::{ApiError, client::display::ReaderFormat};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(in crate::http::client) struct Locator {
    href: String,
    progression: f64,
}

#[derive(Deserialize, Serialize, PartialEq)]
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
}

impl<'a> Book<'a> {
    pub fn select(sources: &'a [Source]) -> Option<Self> {
        sources.iter().find_map(|source| {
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

    fn sections(&self) -> Option<i64> {
        if self.spine().is_empty() {
            self.source.probe["sections"].as_i64().filter(|&n| n > 0)
        } else {
            Some(self.spine().len() as i64)
        }
    }

    fn default_unit(&self) -> &'static str {
        match self.format {
            ReaderFormat::Epub => "chapter",
            ReaderFormat::Pdf | ReaderFormat::Cbz => "page",
        }
    }

    fn place(
        &self,
        position: i64,
        unit: &'static str,
        finished: bool,
        locator: Option<Locator>,
    ) -> Place {
        let fraction = if finished {
            Some(1.0)
        } else if unit == "chapter" && !self.spine().is_empty() {
            let weight = |section: &Value| section["chars"].as_u64().unwrap_or(1) as f64;
            let index = position as usize;
            let total: f64 = self.spine().iter().map(weight).sum();
            let prefix: f64 = self.spine().iter().take(index).map(weight).sum();
            let section = self.spine().get(index).map_or(0.0, weight);
            let within = locator.as_ref().map_or(0.0, |l| l.progression);
            Some(if total > 0.0 {
                ((prefix + within * section) / total).clamp(0.0, 1.0)
            } else {
                (position as f64 + within) / self.spine().len() as f64
            })
        } else if position == 0 {
            Some(0.0)
        } else {
            match unit {
                "page" => self.pages(),
                "chapter" => self.sections(),
                _ => None,
            }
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

    pub fn validate(
        &self,
        position: i64,
        unit: &str,
        finished: bool,
        locator: Option<Locator>,
    ) -> Result<Place, ApiError> {
        if unit == "character" && locator.is_none() {
            return Ok(self.place(position, "character", finished, None));
        }
        let expected = self.default_unit();
        if unit != expected {
            return Err(invalid());
        }
        let locator = match self.format {
            ReaderFormat::Epub => {
                if self.sections().is_some_and(|total| position >= total) {
                    return Err(invalid());
                }
                let href = self
                    .spine()
                    .get(position as usize)
                    .and_then(|section| section["href"].as_str());
                match locator {
                    Some(locator)
                        if href == Some(locator.href.as_str())
                            && (0.0..=1.0).contains(&locator.progression) =>
                    {
                        Some(locator)
                    }
                    Some(_) => return Err(invalid()),
                    None => href.map(|href| Locator {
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
        Ok(self.place(position, expected, finished, locator))
    }

    pub fn project(&self, prior: Option<&Legacy>, saved: Option<&Saved>) -> Place {
        if let Some(prior) =
            prior.filter(|_| saved.is_none_or(|saved| saved.file == self.source.id))
        {
            let locator = saved.and_then(|saved| saved.locator.clone());
            let position = locator
                .as_ref()
                .and_then(|locator| {
                    let mut sections = self.spine().iter();
                    if sections
                        .nth(prior.position as usize)
                        .is_some_and(|s| s["href"] == locator.href)
                    {
                        Some(prior.position)
                    } else {
                        self.spine()
                            .iter()
                            .position(|section| section["href"] == locator.href)
                            .map(|p| p as i64)
                    }
                })
                .unwrap_or(prior.position);
            if let Ok(place) = self.validate(position, &prior.unit, prior.finished, locator) {
                return place;
            }
        }
        self.place(0, self.default_unit(), false, None)
    }
}
