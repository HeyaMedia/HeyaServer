use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{Legacy, Source};

fn milliseconds(value: &Value) -> Option<i64> {
    let seconds = value.as_f64().or_else(|| value.as_str()?.parse().ok())?;
    let ms = (seconds * 1000.0).round();
    (ms.is_finite() && (0.0..i64::MAX as f64).contains(&ms)).then_some(ms as i64)
}

fn title(tags: &Value) -> Option<String> {
    tags.as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("title"))
        .and_then(|(_, value)| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn embedded_id(file: Uuid, identity: &str, occurrence: usize) -> Uuid {
    let mut hash = Sha256::new();
    hash.update(b"heya audiobook chapter\0");
    hash.update(file.as_bytes());
    hash.update((occurrence as u64).to_be_bytes());
    hash.update(identity.as_bytes());
    let digest = hash.finalize();
    let mut bytes = [0; 16];
    bytes[..6].copy_from_slice(&file.as_bytes()[..6]);
    bytes[6..].copy_from_slice(&digest[..10]);
    bytes[6] = 0x80 | (bytes[6] & 0x0f);
    bytes[8] = 0x80 | (bytes[8] & 0x3f);
    Uuid::from_bytes(bytes)
}

#[derive(Clone, Serialize, JsonSchema)]
pub(in crate::http) struct Chapter {
    pub id: Uuid,
    pub file_id: Uuid,
    pub title: String,
    pub number: i32,
    pub start_ms: i64,
    pub duration_ms: Option<i64>,
    pub resume_position: i64,
    pub finished: bool,
    pub progress_fraction: Option<f64>,
}

impl Chapter {
    fn new(
        id: Uuid,
        file_id: Uuid,
        title: Option<String>,
        start: i64,
        duration: Option<i64>,
    ) -> Self {
        Self {
            id,
            file_id,
            title: title.unwrap_or_default(),
            number: 0,
            start_ms: start,
            duration_ms: duration,
            resume_position: 0,
            finished: false,
            progress_fraction: Some(0.0),
        }
    }

    fn relative(&self, absolute: i64) -> i64 {
        absolute
            .saturating_sub(self.start_ms)
            .clamp(0, self.duration_ms.unwrap_or(i64::MAX))
    }

    fn contains(&self, absolute: i64) -> bool {
        absolute >= self.start_ms
            && self
                .duration_ms
                .is_none_or(|duration| absolute - self.start_ms < duration)
    }
}

pub(super) fn file_chapters(file: Uuid, probe: &Value) -> Vec<Chapter> {
    let duration = milliseconds(&probe["format"]["duration"]).filter(|ms| *ms > 0);
    let mut chapters = Vec::new();
    let mut occurrences = HashMap::new();
    for (ordinal, chapter) in probe["chapters"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let identity = match &chapter["id"] {
            Value::Number(id) => format!("id:{id}"),
            Value::String(id) if !id.is_empty() => format!("id:{id}"),
            _ => format!("ordinal:{ordinal}"),
        };
        let count = occurrences.entry(identity.clone()).or_insert(0);
        let id = embedded_id(file, &identity, *count);
        *count += 1;
        let (Some(start), Some(end)) = (
            milliseconds(&chapter["start_time"]),
            milliseconds(&chapter["end_time"]),
        ) else {
            continue;
        };
        let end = duration.map_or(end, |duration| duration.min(end));
        if end > start {
            chapters.push(Chapter::new(
                id,
                file,
                title(&chapter["tags"]),
                start,
                Some(end - start),
            ));
        }
    }
    if chapters.is_empty() {
        chapters.push(Chapter::new(
            file,
            file,
            title(&probe["format"]["tags"]),
            0,
            duration,
        ));
    }
    chapters
}

pub(super) type Plays = BTreeMap<Uuid, Play>;

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Play {
    pub file: Uuid,
    pub absolute: i64,
    pub finished: bool,
    pub played: bool,
    pub stamp: DateTime<Utc>,
    pub revision: Uuid,
}

impl Play {
    pub(super) fn new(
        chapter: &Chapter,
        position: i64,
        finished: bool,
        played: bool,
        stamp: DateTime<Utc>,
    ) -> Self {
        let position = if finished {
            chapter.duration_ms.unwrap_or(position)
        } else {
            position.min(chapter.duration_ms.unwrap_or(i64::MAX))
        };
        Self {
            file: chapter.file_id,
            absolute: chapter.start_ms.saturating_add(position),
            finished,
            played,
            stamp,
            revision: Uuid::new_v4(),
        }
    }
}

pub(super) struct Audio {
    pub chapters: Vec<Chapter>,
    by_id: HashMap<Uuid, usize>,
    by_file: HashMap<Uuid, Vec<usize>>,
    offsets: Vec<i64>,
    pub duration: Option<i64>,
}

pub(super) struct Summary<'a> {
    pub next: Option<&'a Chapter>,
    pub position: i64,
    pub finished: bool,
    pub watched: i64,
    pub started: i64,
    pub fraction: Option<f64>,
}

impl Summary<'_> {
    pub fn active(&self) -> bool {
        self.watched > 0 || self.started > 0 || self.position > 0
    }
}

impl Audio {
    pub fn new(sources: &[Source]) -> Self {
        let mut book = Self {
            chapters: Vec::new(),
            by_id: HashMap::new(),
            by_file: HashMap::new(),
            offsets: Vec::new(),
            duration: Some(0),
        };
        let mut offset = 0i64;
        for source in sources {
            for mut chapter in file_chapters(source.id, &source.probe) {
                let index = book.chapters.len();
                chapter.number = index as i32 + 1;
                if chapter.title.is_empty() {
                    chapter.title = format!("Chapter {}", chapter.number);
                }
                book.by_id.insert(chapter.id, index);
                book.by_file.entry(chapter.file_id).or_default().push(index);
                book.offsets.push(offset);
                offset = offset.saturating_add(chapter.duration_ms.unwrap_or_default());
                if chapter.duration_ms.is_none() {
                    book.duration = None;
                }
                book.chapters.push(chapter);
            }
        }
        book.duration = book
            .duration
            .filter(|_| !book.chapters.is_empty())
            .map(|_| offset);
        book
    }

    pub fn find(&self, id: Uuid) -> Option<&Chapter> {
        self.by_id.get(&id).map(|&index| &self.chapters[index])
    }

    pub fn at(&self, position: i64) -> Option<(&Chapter, i64)> {
        let last = self.chapters.len().checked_sub(1)?;
        let (index, chapter) = self.chapters.iter().enumerate().find(|&(index, chapter)| {
            index == last
                || chapter
                    .duration_ms
                    .is_none_or(|duration| position < self.offsets[index].saturating_add(duration))
        })?;
        Some((chapter, position - self.offsets[index]))
    }

    pub fn legacy(&self, prior: &Legacy) -> Plays {
        let mut plays = Plays::new();
        if prior.finished {
            for c in &self.chapters {
                plays.insert(c.id, Play::new(c, 0, true, true, prior.updated_at));
            }
        } else if prior.position > 0
            && let Some((c, relative)) = self.at(prior.position)
        {
            plays.insert(c.id, Play::new(c, relative, false, true, prior.updated_at));
        }
        plays
    }

    // Use the physical position when chapter boundaries move or an ID disappears.
    // A known finished chapter keeps its completion through a boundary edit.
    pub fn reanchor(&self, plays: &mut Plays) {
        let mut reanchored = Plays::new();
        for (id, play) in std::mem::take(plays) {
            let original = self.find(id);
            let anchor = original.filter(|c| {
                play.finished
                    || c.contains(play.absolute)
                    || c.duration_ms
                        .is_some_and(|d| play.absolute == c.start_ms.saturating_add(d))
            });
            let replacement = if play.played && anchor.is_none() {
                self.by_file.get(&play.file).and_then(|indexes| {
                    indexes
                        .iter()
                        .map(|&i| &self.chapters[i])
                        .find(|c| c.contains(play.absolute))
                })
            } else {
                None
            };
            let Some(chapter) = replacement.or(original) else {
                // A missing file may reappear. Keep its saved state for that event.
                reanchored.insert(id, play);
                continue;
            };
            let mut play = play;
            if chapter.id != id && play.finished {
                play.finished = false;
            }
            if reanchored
                .get(&chapter.id)
                .is_none_or(|prior: &Play| prior.stamp < play.stamp)
            {
                reanchored.insert(chapter.id, play);
            }
        }
        *plays = reanchored;
    }

    pub fn project(&mut self, plays: &Plays) -> Summary<'_> {
        let mut latest = None;
        let mut watched = 0;
        let mut started = 0;
        let mut read_ms = 0i64;
        for (index, chapter) in self.chapters.iter_mut().enumerate() {
            let Some(play) = plays.get(&chapter.id) else {
                continue;
            };
            chapter.finished = play.finished;
            let position = chapter.relative(play.absolute);
            chapter.resume_position = if play.finished { 0 } else { position };
            chapter.progress_fraction = if play.finished {
                watched += 1;
                read_ms = read_ms.saturating_add(chapter.duration_ms.unwrap_or_default());
                Some(1.0)
            } else if position > 0 {
                started += 1;
                read_ms = read_ms.saturating_add(position);
                chapter
                    .duration_ms
                    .map(|duration| position as f64 / duration as f64)
            } else {
                Some(0.0)
            };
            if play.played && latest.is_none_or(|(_, stamp)| stamp <= play.stamp) {
                latest = Some((index, play.stamp));
            }
        }
        let finished = !self.chapters.is_empty() && watched == self.chapters.len() as i64;
        let start = latest.map_or(0, |(index, _)| {
            index + usize::from(self.chapters[index].finished)
        });
        let next = if finished {
            self.chapters.first()
        } else {
            self.chapters[start..]
                .iter()
                .chain(&self.chapters[..start])
                .find(|c| !c.finished)
        };
        let position = if finished {
            self.duration.unwrap_or(read_ms)
        } else {
            next.map_or(0, |c| {
                self.offsets[(c.number - 1) as usize].saturating_add(c.resume_position)
            })
        };
        let fraction = if finished {
            Some(1.0)
        } else if watched == 0 && started == 0 {
            Some(0.0)
        } else {
            self.duration
                .filter(|&d| d > 0)
                .map(|d| (read_ms as f64 / d as f64).min(1.0))
        };
        Summary {
            next,
            position,
            finished,
            watched,
            started,
            fraction,
        }
    }
}
