//! Select chapters and reader positions from the published catalog.
mod audio;
mod document;
mod references;
mod state;

use super::*;
use crate::http::bulk::{Change, Restored};
use axum::response::Response;
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, QueryBuilder};
use std::collections::HashMap;

pub(in crate::http) use audio::Chapter;
use audio::{Audio, Segment};
pub(super) use document::Locator;
use document::{Book, Saved};
pub(in crate::http) use references::resolve_chapters;
use state::{Cursor, prior};

#[derive(Default)]
pub(super) struct Selection {
    pub parents: HashMap<Uuid, Uuid>,
    pub records: Vec<ResolvedChapter>,
    pub playback: Option<ChapterSequence>,
}

#[derive(Default)]
pub(in crate::http) struct ChapterSequence {
    pub chapters: Vec<Chapter>,
    pub next: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ResolvedChapter {
    kind: &'static str,
    parent_id: Uuid,
    #[serde(flatten)]
    chapter: Chapter,
}

impl ResolvedChapter {
    pub(super) fn id(&self) -> Uuid {
        self.chapter.id
    }
}

#[derive(sqlx::FromRow)]
struct Source {
    item_id: Uuid,
    id: Uuid,
    size_bytes: i64,
    duration_ms: Option<i64>,
    audio: bool,
    #[sqlx(skip)]
    probe: Value,
    #[sqlx(skip)]
    segments: Vec<Segment>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct NextChapter {
    playable: bool,
    id: Uuid,
    file_id: Uuid,
    kind: &'static str,
    title: String,
    pub(super) position: i64,
    unit: &'static str,
    number: i32,
    start_ms: i64,
    duration_ms: Option<i64>,
}

// The item projection assembles this wire shape from the typed progress columns.
#[derive(Deserialize)]
pub(super) struct ReadingState {
    reader: Option<Saved>,
}

async fn sources(
    db: &mut PgConnection,
    account: Uuid,
    ids: &[Uuid],
    lock: bool,
) -> sqlx::Result<Vec<Source>> {
    let mut sql = QueryBuilder::new(
        "SELECT s.entity_id AS item_id,f.id,f.size_bytes,f.duration_ms,i.kind='audiobook' AS audio
         FROM entities i JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
         JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
         JOIN entity_files s ON s.entity_id=i.id JOIN library_files f ON f.id=s.file_id
         JOIN library_paths root ON root.id=f.library_path_id AND root.library_id=l.id
         WHERE i.id=ANY($2) AND i.available AND f.class='primary'
           AND f.status='ok' AND f.probed_at IS NOT NULL
         ORDER BY s.entity_id,s.part_number,f.id",
    );
    if lock {
        sql.push(" FOR SHARE OF f,s");
    }
    let mut rows: Vec<Source> = sql
        .build_query_as()
        .bind(account)
        .bind(ids)
        .fetch_all(&mut *db)
        .await?;
    if rows.is_empty() {
        return Ok(rows);
    }
    let files: Vec<_> = rows.iter().map(|source| source.id).collect();
    let facts = crate::library::inventory::facts::load(db, &files)
        .await
        .map_err(|error| sqlx::Error::Protocol(format!("load reader facts: {error:#}")))?;
    let files: Vec<_> = rows
        .iter()
        .filter(|source| source.audio)
        .map(|source| source.id)
        .collect();
    let mut segments = HashMap::<_, Vec<Segment>>::new();
    if !files.is_empty() {
        let mut sql = QueryBuilder::new(
            "SELECT chapter.id,chapter.file_id,chapter.title,chapter.start_ms,
                    least(chapter.end_ms,nullif(f.duration_ms,0)) AS end_ms
             FROM file_segments chapter JOIN library_files f ON f.id=chapter.file_id
             WHERE chapter.file_id=ANY($1) AND chapter.start_ms<coalesce(nullif(f.duration_ms,0),chapter.end_ms)
               AND (chapter.kind='audiobook_chapter' OR (chapter.kind='chapter' AND NOT EXISTS (
                   SELECT FROM file_segments preferred WHERE preferred.file_id=chapter.file_id
                       AND preferred.kind='audiobook_chapter'
                       AND preferred.start_ms<coalesce(nullif(f.duration_ms,0),preferred.end_ms))))
             ORDER BY chapter.file_id,chapter.ordinal,chapter.id",
        );
        if lock {
            sql.push(" FOR SHARE OF chapter");
        }
        for segment in sql
            .build_query_as::<Segment>()
            .bind(files)
            .fetch_all(db)
            .await?
        {
            segments.entry(segment.file_id).or_default().push(segment);
        }
    }
    for source in &mut rows {
        source.probe = facts
            .get(&source.id)
            .map(|facts| facts.probe.clone())
            .unwrap_or_default();
        source.segments = segments.get(&source.id).cloned().unwrap_or_default();
    }
    Ok(rows)
}

async fn target(
    tx: &mut PgConnection,
    account: Uuid,
    id: Uuid,
    kind: &str,
    write: bool,
) -> Result<(), ApiError> {
    let mut sql = QueryBuilder::new(
        "SELECT a.id FROM accounts a JOIN entities i ON i.id=$2
         JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
         JOIN library_access g ON g.library_id=l.id AND g.account_id=a.id
         WHERE a.id=$1 AND NOT a.disabled AND i.kind=$3 AND i.available",
    );
    sql.push(if write {
        " FOR UPDATE OF a FOR SHARE OF l,g,i"
    } else {
        " FOR SHARE OF a,l,g,i"
    });
    sql.build_query_scalar::<Uuid>()
        .bind(account)
        .bind(id)
        .bind(kind)
        .fetch_one(tx)
        .await?;
    Ok(())
}

fn status(row: &mut Item, active: bool, finished: bool) {
    row.finished = Some(finished);
    row.watch_state = Some(
        if finished {
            "watched"
        } else if active {
            "in_progress"
        } else {
            "unwatched"
        }
        .into(),
    );
    row.viewed_at = if active || finished {
        row.progress_at
    } else {
        None
    };
}

// Keep the document's format separate from the edition format. The snapshot can
// fill or replace bibliographic fields later, even if a reader is unavailable.
fn local_book(row: &mut Item, source: Option<&Source>, readable: bool) {
    use heya_metadata_client::api::{book_text, isbn13};
    use serde_json::json;

    let audio = row.kind == "audiobook";
    let probe = source.map(|s| &s.probe).unwrap_or(&Value::Null);
    let tags = if audio { &probe["book"] } else { probe };
    let text = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|s| book_text(s))
            .map(str::to_owned)
    };
    let info = &mut row.display.details;
    if !info.is_object() {
        *info = json!({});
    }
    info["format"] = json!(if audio { "audiobook" } else { "ebook" });
    if !audio {
        if let Some(format) = text(&probe["format"]) {
            info["document_format"] = json!(format);
        }
        if !readable && let Some(src) = source {
            let reason = if src.size_bytes > 256 * 1024 * 1024 {
                "file_too_large"
            } else {
                "unsupported_format"
            };
            info["reader_unavailable"] =
                json!(probe["reader_unavailable"].as_str().unwrap_or(reason));
        }
        for key in ["pages", "sections", "fixed_layout", "direction"] {
            if !probe[key].is_null() {
                info[key] = probe[key].clone();
            }
        }
    }
    let mut authors: Vec<_> = tags["authors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(text)
        .take(16)
        .collect();
    if authors.is_empty()
        && let Some(name) = text(&tags["author"])
            .or_else(|| text(&probe["music"]["tags"]["albumartist"][0]))
            .or_else(|| text(&probe["albumartist"]))
            .or_else(|| row.creator.clone())
    {
        authors.push(name);
    }
    if !authors.is_empty() {
        row.creator.get_or_insert_with(|| authors.join(", "));
        info["authors"] = json!(authors);
    }
    if let Some(name) = text(&tags["narrator"]) {
        info["narrators"] = json!([name]);
    }
    for key in ["publisher", "language", "edition", "openlibrary_work"] {
        if let Some(value) = text(&tags[key]) {
            info[key] = json!(value);
        }
    }
    if let Some(date) = text(&probe["date"])
        .or_else(|| text(&probe["year"]))
        .or_else(|| row.year.map(|year| year.to_string()))
    {
        info["published"] = json!(date);
    }
    if let Some(isbn) = tags["identifiers"]
        .as_array()
        .into_iter()
        .flatten()
        .chain([
            &tags["isbn"],
            &tags["isbn13"],
            &tags["isbn10"],
            &tags["identifier"],
        ])
        .find_map(|value| isbn13(value.as_str()?))
    {
        info["isbn"] = json!(isbn);
    }
    for key in ["asin", "openlibrary"] {
        if let Some(value) = text(&tags[key]) {
            info[key] = json!(value);
        }
    }
}

pub(super) async fn decorate(
    pool: &PgPool,
    account: Uuid,
    items: &mut [Item],
    selection: &mut Selection,
) -> sqlx::Result<()> {
    let ids: Vec<_> = items
        .iter()
        .filter(|i| matches!(i.kind.as_str(), "book" | "audiobook"))
        .map(|i| i.id)
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let audio_ids: Vec<_> = items
        .iter()
        .filter(|i| i.kind == "audiobook")
        .map(|i| i.id)
        .collect();
    let mut conn = pool.acquire().await?;
    let mut groups = HashMap::<_, Vec<_>>::new();
    for source in sources(&mut conn, account, &ids, false).await? {
        groups.entry(source.item_id).or_default().push(source);
    }
    let mut audio_cursors: HashMap<Uuid, Cursor> = HashMap::new();
    if !audio_ids.is_empty() {
        #[derive(sqlx::FromRow)]
        struct Row {
            entity_id: Uuid,
            #[sqlx(flatten)]
            cursor: Cursor,
        }
        for row in sqlx::query_as::<_, Row>(
            "SELECT entity_id,position,position_unit,finished,reading_file_id,reading_spine_item,
                reading_page,reading_progression,audiobook_chapter_id FROM entity_progress
             WHERE account_id=$1 AND entity_id=ANY($2) AND position_unit='ms'",
        )
        .bind(account)
        .bind(&audio_ids)
        .fetch_all(&mut *conn)
        .await?
        {
            audio_cursors.insert(row.entity_id, row.cursor);
        }
    }
    for row in items
        .iter_mut()
        .filter(|i| matches!(i.kind.as_str(), "book" | "audiobook"))
    {
        let saved = row.reading_state.take().and_then(|state| state.0.reader);
        let sources = groups.get(&row.id).map(Vec::as_slice).unwrap_or_default();
        let selected = if row.kind == "book" {
            Book::select(sources, saved.as_ref().map(|saved| saved.file))
        } else {
            None
        };
        let source = selected
            .as_ref()
            .map(|book| book.source)
            .or_else(|| sources.first());
        local_book(row, source, selected.is_some());
        if row.kind == "audiobook" {
            let mut audio = Audio::new(sources);
            let total = audio.chapters.len() as i64;
            row.duration_ms = audio.duration;
            row.playable = Some(total > 0);
            let summary = audio.project(audio_cursors.get(&row.id));
            row.total_count = Some(total);
            row.watched_count = Some(summary.watched);
            row.started_count = Some(summary.started);
            row.position = Some(summary.position);
            row.unit = Some("ms".into());
            row.resume_position = Some(if summary.finished {
                0
            } else {
                summary.position
            });
            row.progress_fraction = summary.fraction;
            row.next = summary.next.map(|chapter| {
                progress::NextItem::Chapter(NextChapter {
                    playable: true,
                    id: chapter.id,
                    file_id: chapter.file_id,
                    kind: "chapter",
                    title: chapter.title.clone(),
                    position: chapter.resume_position,
                    unit: "ms",
                    number: chapter.number,
                    start_ms: chapter.start_ms,
                    duration_ms: chapter.duration_ms,
                })
            });
            status(row, summary.active(), summary.finished);
            if let Some(sequence) = selection.playback.as_mut() {
                sequence.next = summary.next.map(|chapter| chapter.id);
                sequence.chapters = audio.chapters;
            } else if !selection.parents.is_empty() {
                for chapter in audio.chapters {
                    if selection.parents.get(&chapter.id) == Some(&row.id) {
                        selection.records.push(ResolvedChapter {
                            kind: "chapter",
                            parent_id: row.id,
                            chapter,
                        });
                    }
                }
            }
        } else if let Some(book) = selected {
            row.display
                .set_reader(book.source.id, book.format, book.pages());
            let place = book.project(
                row.position,
                row.unit.as_deref(),
                row.finished.unwrap_or_default(),
                saved.as_ref(),
            );
            row.position = Some(place.position);
            row.unit = Some(place.unit.into());
            row.resume_position = Some(if place.finished { 0 } else { place.position });
            row.progress_fraction = place.fraction;
            status(row, place.active(), place.finished);
            row.locator = place.locator;
        } else if saved.is_some() {
            row.position = Some(0);
            row.resume_position = Some(0);
            row.progress_fraction = None;
            status(row, false, false);
        }
    }
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct ChapterQuery {
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ChapterPage {
    items: Vec<Chapter>,
    total: usize,
    next_offset: Option<usize>,
}

pub(super) async fn chapters(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(query): Query<ChapterQuery>,
) -> Result<Json<ChapterPage>, ApiError> {
    let mut tx = pool.begin().await?;
    target(&mut tx, session.user, id, "audiobook", false).await?;
    let sources = sources(&mut tx, session.user, &[id], false).await?;
    let mut audio = Audio::new(&sources);
    let prior = prior(&mut tx, session.user, id, false).await?;
    tx.commit().await?;
    audio.project(prior.as_ref().map(|prior| &prior.cursor));
    let total = audio.chapters.len();
    let offset = query.offset.unwrap_or_default().min(total);
    let end = (offset + query.limit.unwrap_or(50).clamp(1, 200)).min(total);
    Ok(Json(ChapterPage {
        items: audio.chapters.drain(offset..end).collect(),
        total,
        next_offset: (end < total).then_some(end),
    }))
}

async fn clock(tx: &mut PgConnection) -> sqlx::Result<DateTime<Utc>> {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(tx)
        .await
}

pub(super) async fn save(
    pool: &PgPool,
    session: &Session,
    id: Uuid,
    kind: &str,
    input: progress::Progress,
    query: progress::ReturnItem,
) -> Result<Response, ApiError> {
    let account = session.user;
    let mut tx = pool.begin().await?;
    target(&mut tx, account, id, kind, true).await?;
    let sources = sources(&mut tx, account, &[id], true).await?;
    let prior = prior(&mut tx, account, id, true).await?;
    let now = clock(&mut tx).await?;
    let observed = input.observed_at.unwrap_or(now).min(now);
    let update = if kind == "audiobook" {
        let audio = Audio::new(&sources);
        let (index, relative) = if let Some(chapter) = input.chapter_id {
            (audio.find(chapter).ok_or_else(hidden)?, input.position)
        } else {
            let index = audio.at(input.position).ok_or_else(hidden)?;
            (index, audio.relative(index, input.position))
        };
        if input
            .file_id
            .is_some_and(|file| file != audio.chapters[index].file_id)
        {
            return Err(hidden());
        }
        if !input.finished {
            audio.cursor(index, relative, false)
        } else if input.chapter_id.is_some() {
            audio.finish_chapter(index, relative)
        } else {
            audio.finish_chapter(audio.chapters.len() - 1, relative)
        }
    } else {
        let preferred = input
            .file_id
            .or_else(|| prior.as_ref().and_then(|p| p.cursor.reading_file_id));
        let book = Book::select(&sources, preferred).ok_or_else(hidden)?;
        if input.file_id.is_some_and(|file| file != book.source.id) {
            return Err(hidden());
        }
        book.validate(input.position, &input.unit, input.finished, input.locator)?
            .into_cursor(book.source.id)?
    };
    let heard = (kind == "audiobook").then_some((update.position, update.finished));
    if prior.is_some_and(|prior| prior.cursor == update) {
        state::touch(&mut tx, account, id, observed).await?;
    } else {
        update.persist(&mut tx, account, id, observed, None).await?;
    }
    if let Some((position, finished)) = heard {
        progress::plays::watched(&mut tx, session, id, None, position, None, finished).await?;
    }
    tx.commit().await?;
    progress::response(pool, account, id, query, None).await
}

pub(super) async fn watched(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    finished: bool,
    requested: Option<Uuid>,
) -> Result<Change, ApiError> {
    let mut tx = pool.begin().await?;
    target(&mut tx, account, id, "audiobook", true).await?;
    let sources = sources(&mut tx, account, &[id], true).await?;
    let audio = Audio::new(&sources);
    let prior = prior(&mut tx, account, id, true).await?;
    let last = audio.chapters.len().checked_sub(1).ok_or_else(hidden)?;
    let update = match requested {
        Some(chapter) => {
            let index = audio.find(chapter).ok_or_else(hidden)?;
            if finished {
                audio.finish_chapter(index, 0)
            } else {
                audio.cursor(index, 0, false)
            }
        }
        None if finished => audio.finish_chapter(last, 0),
        None => audio.cursor(0, 0, false),
    };
    if prior.as_ref().is_some_and(|prior| prior.cursor == update)
        || (prior.is_none() && !finished && requested.is_none())
    {
        return Ok(Change::default());
    }
    let stamp = clock(&mut tx).await?;
    let undo = update
        .persist(&mut tx, account, id, stamp, Some(Uuid::now_v7()))
        .await?;
    tx.commit().await?;
    Ok(Change { changed: 1, undo })
}

pub(in crate::http) async fn undo(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    token: Uuid,
) -> Result<Restored, ApiError> {
    let mut tx = pool.begin().await?;
    target(&mut tx, account, id, "audiobook", true).await?;
    let sources = sources(&mut tx, account, &[id], true).await?;
    if sources.is_empty() {
        return Ok(Restored::default());
    }
    let mut result = Restored::default();
    if let Some(prior) = prior(&mut tx, account, id, true).await? {
        let now = clock(&mut tx).await?;
        if state::restore(&mut tx, account, id, prior, token, now).await? {
            result.restored = 1;
        }
    }
    tx.commit().await?;
    Ok(result)
}
