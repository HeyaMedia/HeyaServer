use schemars::JsonSchema;
use serde::Serialize;
use uuid::Uuid;

use super::{Source, state::Cursor};

#[derive(Clone, sqlx::FromRow)]
pub(super) struct Segment {
    pub id: Uuid,
    pub file_id: Uuid,
    pub title: Option<String>,
    pub start_ms: i64,
    pub end_ms: i64,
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

pub(super) struct Audio {
    pub chapters: Vec<Chapter>,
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
        self.watched > 0 || self.position > 0
    }
}

impl Audio {
    pub fn new(sources: &[Source]) -> Self {
        let mut book = Self {
            chapters: Vec::new(),
            offsets: Vec::new(),
            duration: Some(0),
        };
        let mut offset = 0i64;
        for source in sources {
            let segment_count = source.segments.len().max(1);
            for index in 0..segment_count {
                let segment = source.segments.get(index);
                let number = book.chapters.len() as i32 + 1;
                let duration_ms = match segment {
                    Some(segment) => Some(segment.end_ms - segment.start_ms),
                    None => source.duration_ms.filter(|&duration| duration > 0),
                };
                let title = segment
                    .and_then(|segment| segment.title.as_deref())
                    .or_else(|| {
                        if segment.is_none() {
                            source.probe["format"]["tags"]["title"].as_str()
                        } else {
                            None
                        }
                    })
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                    .map_or_else(|| format!("Chapter {number}"), str::to_owned);
                book.chapters.push(Chapter {
                    id: segment.map_or(source.id, |segment| segment.id),
                    file_id: source.id,
                    title,
                    number,
                    start_ms: segment.map_or(0, |segment| segment.start_ms),
                    duration_ms,
                    resume_position: 0,
                    finished: false,
                    progress_fraction: Some(0.0),
                });
                book.offsets.push(offset);
                offset = offset.saturating_add(duration_ms.unwrap_or_default());
                if duration_ms.is_none() {
                    book.duration = None;
                }
            }
        }
        book.duration = book
            .duration
            .filter(|_| !book.chapters.is_empty())
            .map(|_| offset);
        book
    }

    pub fn find(&self, id: Uuid) -> Option<usize> {
        self.chapters.iter().position(|chapter| chapter.id == id)
    }

    pub fn at(&self, position: i64) -> Option<usize> {
        let last = self.chapters.len().checked_sub(1)?;
        self.chapters
            .iter()
            .enumerate()
            .position(|(index, chapter)| {
                index == last
                    || chapter.duration_ms.is_none_or(|duration| {
                        position < self.offsets[index].saturating_add(duration)
                    })
            })
    }

    pub fn index(&self, cursor: &Cursor) -> Option<usize> {
        if let Some(index) = cursor.audiobook_chapter_id.and_then(|id| self.find(id)) {
            return Some(index);
        }
        if let Some(file) = cursor.reading_file_id {
            return self
                .at(cursor.position)
                .filter(|&index| self.chapters[index].file_id == file)
                .or_else(|| {
                    self.chapters
                        .iter()
                        .position(|chapter| chapter.file_id == file)
                });
        }
        self.at(cursor.position)
    }

    pub fn relative(&self, index: usize, position: i64) -> i64 {
        position
            .saturating_sub(self.offsets[index])
            .clamp(0, self.chapters[index].duration_ms.unwrap_or(i64::MAX))
    }

    pub fn cursor(&self, index: usize, relative: i64, finished: bool) -> Cursor {
        let chapter = &self.chapters[index];
        let position = self.offsets[index]
            .saturating_add(relative.min(chapter.duration_ms.unwrap_or(i64::MAX)));
        Cursor {
            position,
            position_unit: "ms".into(),
            finished,
            reading_file_id: Some(chapter.file_id),
            reading_spine_item: None,
            reading_page: None,
            reading_progression: None,
            audiobook_chapter_id: (chapter.id != chapter.file_id).then_some(chapter.id),
        }
    }

    pub fn finish_chapter(&self, index: usize, relative: i64) -> Cursor {
        if index + 1 < self.chapters.len() {
            self.cursor(index + 1, 0, false)
        } else {
            self.cursor(
                index,
                self.chapters[index].duration_ms.unwrap_or(relative),
                true,
            )
        }
    }

    pub fn project(&mut self, cursor: Option<&Cursor>) -> Summary<'_> {
        let current = cursor.and_then(|cursor| self.index(cursor));
        let finished = current.is_some() && cursor.is_some_and(|cursor| cursor.finished);
        let position = cursor
            .filter(|_| current.is_some())
            .map_or(0, |cursor| cursor.position);
        let mut started = 0;
        if finished {
            for chapter in &mut self.chapters {
                chapter.finished = true;
                chapter.progress_fraction = Some(1.0);
            }
        } else if let Some(index) = current {
            let relative = self.relative(index, position);
            started = i64::from(relative > 0);
            // A book has one position, so the chapters before it are played.
            for chapter in &mut self.chapters[..index] {
                chapter.finished = true;
                chapter.progress_fraction = Some(1.0);
            }
            let chapter = &mut self.chapters[index];
            chapter.resume_position = relative;
            chapter.progress_fraction = if relative > 0 {
                chapter
                    .duration_ms
                    .map(|duration| relative as f64 / duration as f64)
            } else {
                Some(0.0)
            };
        }
        let fraction = if finished {
            Some(1.0)
        } else if position == 0 {
            Some(0.0)
        } else {
            self.duration
                .filter(|&duration| duration > 0)
                .map(|duration| (position as f64 / duration as f64).min(1.0))
        };
        Summary {
            next: self
                .chapters
                .get(if finished { 0 } else { current.unwrap_or(0) }),
            position,
            finished,
            watched: if finished {
                self.chapters.len() as i64
            } else {
                current.unwrap_or(0) as i64
            },
            started,
            fraction,
        }
    }
}
