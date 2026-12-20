//! Select chapters and reader positions from the published catalog.
mod audio;
mod document;
mod references;

use super::*;
use crate::http::bulk::{Change, Restored};
use axum::response::Response;
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgExecutor, Postgres, QueryBuilder, Transaction, types::Json as SqlJson};
use std::collections::HashMap;

pub(in crate::http) use audio::Chapter;
use audio::{Audio, Play, Plays};
pub(super) use document::Locator;
use document::{Book, Saved};

pub(in crate::http) use references::resolve_chapters;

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
    probe: Value,
}

struct Legacy {
    position: i64,
    unit: String,
    finished: bool,
    updated_at: DateTime<Utc>,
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

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct ReadingState {
    audio: Option<Plays>,
    reader: Option<Saved>,
    active: bool,
    fraction: Option<f64>,
}

#[derive(sqlx::FromRow)]
struct Prior {
    position: i64,
    unit: String,
    finished: bool,
    updated_at: DateTime<Utc>,
    shelf_changed_at: DateTime<Utc>,
    continue_hidden: bool,
    reading_state: SqlJson<ReadingState>,
}

impl Prior {
    fn legacy(&self) -> Legacy {
        Legacy {
            position: self.position,
            unit: self.unit.clone(),
            finished: self.finished,
            updated_at: self.updated_at,
        }
    }

    fn plays(&mut self, audio: &Audio) -> Plays {
        self.reading_state
            .audio
            .take()
            .unwrap_or_else(|| audio.legacy(&self.legacy()))
    }
}

async fn sources(
    db: impl PgExecutor<'_>,
    account: Uuid,
    ids: &[Uuid],
    lock: bool,
) -> sqlx::Result<Vec<Source>> {
    let mut sql = QueryBuilder::new(
        "SELECT s.item_id,f.id,f.size_bytes,
        CASE WHEN i.kind='audiobook' THEN jsonb_build_object(
            'format',f.probe->'format','chapters',f.probe->'chapters','book',f.probe->'book',
            'albumartist',f.probe#>'{music,tags,albumartist,0}',
            'date',f.probe#>'{music,tags,date,0}')
        ELSE f.probe END AS probe
        FROM media_source s JOIN media_item i ON i.id=s.item_id
        JOIN library_access a ON a.library_id=i.library_id AND a.account_id=$1
        JOIN library_file f ON f.id=s.file_id AND f.library_id=i.library_id
        WHERE i.id=ANY($2) AND i.available AND NOT f.retired AND f.missing_since IS NULL
          AND NOT(f.probe ? 'error') AND f.probe->>'encrypted' IS DISTINCT FROM 'true'
        ORDER BY s.item_id,s.position,f.id",
    );
    if lock {
        sql.push(" FOR SHARE OF f,s");
    }
    sql.build_query_as()
        .bind(account)
        .bind(ids)
        .fetch_all(db)
        .await
}

async fn target(
    tx: &mut PgConnection,
    account: Uuid,
    id: Uuid,
    kind: &str,
    write: bool,
) -> Result<(), ApiError> {
    let mut sql = QueryBuilder::new(
        "SELECT a.id FROM account a JOIN library_access g ON g.account_id=a.id
        JOIN media_item i ON i.library_id=g.library_id
        WHERE a.id=$1 AND a.enabled AND i.id=$2 AND i.kind=$3 AND i.available",
    );
    sql.push(if write {
        " FOR UPDATE OF a FOR SHARE OF g,i"
    } else {
        " FOR SHARE OF a,g,i"
    });
    sql.build_query_scalar::<Uuid>()
        .bind(account)
        .bind(id)
        .bind(kind)
        .fetch_one(tx)
        .await?;
    Ok(())
}

async fn prior(
    db: &mut PgConnection,
    account: Uuid,
    id: Uuid,
    lock: bool,
) -> sqlx::Result<Option<Prior>> {
    let mut sql = QueryBuilder::new(
        "SELECT position,unit,finished,updated_at,shelf_changed_at,continue_hidden,reading_state
        FROM media_progress WHERE account_id=$1 AND item_id=$2",
    );
    if lock {
        sql.push(" FOR UPDATE");
    }
    sql.build_query_as()
        .bind(account)
        .bind(id)
        .fetch_optional(db)
        .await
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
        value.as_str().map(str::trim).filter(|s| book_text(s)).map(str::to_owned)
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
            info["reader_unavailable"] = json!(probe["reader_unavailable"].as_str().unwrap_or(reason));
        }
        for key in ["pages", "sections", "fixed_layout", "direction"] {
            if !probe[key].is_null() {
                info[key] = probe[key].clone();
            }
        }
    }
    let mut authors: Vec<_> = tags["authors"].as_array().into_iter().flatten()
        .filter_map(text).take(16).collect();
    if authors.is_empty() && let Some(name) = text(&tags["author"])
        .or_else(|| text(&probe["albumartist"])).or_else(|| row.creator.clone())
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
    if let Some(date) = text(&probe["date"]).or_else(|| text(&probe["year"]))
        .or_else(|| row.year.map(|year| year.to_string()))
    {
        info["published"] = json!(date);
    }
    if let Some(isbn) = tags["identifiers"].as_array().into_iter().flatten()
        .chain([&tags["isbn"], &tags["identifier"]])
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
    let mut groups = HashMap::<_, Vec<_>>::new();
    for source in sources(pool, account, &ids, false).await? {
        groups.entry(source.item_id).or_default().push(source);
    }
    for row in items
        .iter_mut()
        .filter(|i| matches!(i.kind.as_str(), "book" | "audiobook"))
    {
        let legacy = row.progress_at.map(|updated_at| Legacy {
            position: row.position.unwrap_or_default(),
            unit: row.unit.clone().unwrap_or_default(),
            finished: row.finished.unwrap_or_default(),
            updated_at,
        });
        let state = row
            .reading_state
            .take()
            .map(|state| state.0)
            .unwrap_or_default();
        let sources = groups.get(&row.id).map(Vec::as_slice).unwrap_or_default();
        let selected = if row.kind == "book" { Book::select(sources) } else { None };
        let source = selected.as_ref().map(|b| b.source).or_else(|| sources.first());
        local_book(row, source, selected.is_some());
        if row.kind == "audiobook" {
            let mut audio = Audio::new(sources);
            let mut plays = state
                .audio
                .or_else(|| legacy.as_ref().map(|p| audio.legacy(p)))
                .unwrap_or_default();
            audio.reanchor(&mut plays);
            let total = audio.chapters.len() as i64;
            row.duration_ms = audio.duration;
            row.playable = Some(total > 0);
            let summary = audio.project(&plays);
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
            row.next = summary.next.map(|c| {
                progress::NextItem::Chapter(NextChapter {
                    playable: true,
                    id: c.id,
                    file_id: c.file_id,
                    kind: "chapter",
                    title: c.title.clone(),
                    position: c.resume_position,
                    unit: "ms",
                    number: c.number,
                    start_ms: c.start_ms,
                    duration_ms: c.duration_ms,
                })
            });
            status(row, summary.active(), summary.finished);
            if let Some(sequence) = selection.playback.as_mut() {
                sequence.next = summary.next.map(|c| c.id);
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
            let place = book.project(legacy.as_ref(), state.reader.as_ref());
            row.position = Some(place.position);
            row.unit = Some(place.unit.into());
            row.resume_position = Some(if place.finished { 0 } else { place.position });
            row.progress_fraction = place.fraction;
            status(row, place.active(), place.finished);
            row.locator = place.locator;
        } else if state.reader.is_some() {
            // A saved native position cannot move to an unavailable edition.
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
    let sources = sources(&mut *tx, session.user, &[id], false).await?;
    let mut audio = Audio::new(&sources);
    let mut plays = prior(&mut tx, session.user, id, false)
        .await?
        .map(|mut prior| prior.plays(&audio))
        .unwrap_or_default();
    tx.commit().await?;
    audio.reanchor(&mut plays);
    audio.project(&plays);
    let total = audio.chapters.len();
    let offset = query.offset.unwrap_or_default().min(total);
    let end = (offset + query.limit.unwrap_or(50).clamp(1, 200)).min(total);
    Ok(Json(ChapterPage {
        items: audio.chapters.drain(offset..end).collect(),
        total,
        next_offset: (end < total).then_some(end),
    }))
}

struct Update {
    position: i64,
    unit: &'static str,
    finished: bool,
    state: ReadingState,
}

impl Update {
    fn audio(audio: &mut Audio, plays: Plays) -> Self {
        let summary = audio.project(&plays);
        Self {
            position: summary.position,
            unit: "ms",
            finished: summary.finished,
            state: ReadingState {
                active: summary.active(),
                fraction: summary.fraction,
                audio: Some(plays),
                reader: None,
            },
        }
    }

    async fn persist(
        self,
        tx: &mut PgConnection,
        account: Uuid,
        id: Uuid,
        observed: DateTime<Utc>,
        changed: DateTime<Utc>,
        hidden: bool,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO media_progress(account_id,item_id,position,unit,finished,updated_at,
            shelf_changed_at,continue_hidden,reading_state) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)
            ON CONFLICT(account_id,item_id) DO UPDATE SET position=excluded.position,
            unit=excluded.unit,finished=excluded.finished,updated_at=excluded.updated_at,
            shelf_changed_at=excluded.shelf_changed_at,continue_hidden=excluded.continue_hidden,
            reading_state=excluded.reading_state",
        )
        .bind(account)
        .bind(id)
        .bind(self.position)
        .bind(self.unit)
        .bind(self.finished)
        .bind(observed)
        .bind(changed)
        .bind(hidden)
        .bind(SqlJson(self.state))
        .execute(tx)
        .await?;
        Ok(())
    }
}

async fn clock(tx: &mut PgConnection) -> sqlx::Result<DateTime<Utc>> {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(tx)
        .await
}

pub(super) async fn save(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    kind: &str,
    input: progress::Progress,
    query: progress::ReturnItem,
) -> Result<Response, ApiError> {
    let mut tx = pool.begin().await?;
    target(&mut tx, account, id, kind, true).await?;
    let mut prior = prior(&mut tx, account, id, true).await?;
    let sources = sources(&mut *tx, account, &[id], true).await?;
    let now = clock(&mut tx).await?;
    let observed = input.observed_at.unwrap_or(now).min(now);
    let update = if kind == "audiobook" {
        let mut audio = Audio::new(&sources);
        let (chapter, position) = if let Some(chapter) = input.chapter_id {
            (audio.find(chapter).ok_or_else(hidden)?, input.position)
        } else {
            audio.at(input.position).ok_or_else(hidden)?
        };
        if input.file_id.is_some_and(|id| id != chapter.file_id) {
            return Err(hidden());
        }
        let mut plays = prior.as_mut().map(|p| p.plays(&audio)).unwrap_or_default();
        audio.reanchor(&mut plays);
        if input.chapter_id.is_none() && input.finished {
            // Legacy clients report completion of the book as a single unit.
            for chapter in &audio.chapters {
                plays.insert(chapter.id, Play::new(chapter, 0, true, true, observed));
            }
        } else {
            plays.insert(
                chapter.id,
                Play::new(chapter, position, input.finished, true, observed),
            );
        }
        Update::audio(&mut audio, plays)
    } else if let Some(book) = Book::select(&sources) {
        if input.file_id.is_some_and(|file| file != book.source.id) {
            return Err(hidden());
        }
        let place = book.validate(input.position, &input.unit, input.finished, input.locator)?;
        Update {
            position: place.position,
            unit: place.unit,
            finished: place.finished,
            state: ReadingState {
                audio: None,
                active: place.active(),
                fraction: place.fraction,
                reader: Some(Saved {
                    file: book.source.id,
                    locator: place.locator,
                }),
            },
        }
    } else if input.unit == "character"
        && input.locator.is_none()
        && input.file_id.is_none()
        && !sources.is_empty()
    {
        Update {
            position: input.position,
            unit: "character",
            finished: input.finished,
            state: ReadingState::default(),
        }
    } else {
        return Err(hidden());
    };
    if prior.is_none_or(|p| p.updated_at < observed) {
        update
            .persist(&mut tx, account, id, observed, now, false)
            .await?;
    }
    tx.commit().await?;
    progress::response(pool, account, id, query, None).await
}

#[derive(Deserialize, Serialize)]
struct Entry {
    id: Uuid,
    prior: Option<Play>,
    revision: Uuid,
    hidden: bool,
}

async fn audio_edit(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
) -> Result<(Transaction<'_, Postgres>, Audio, Option<Prior>), ApiError> {
    let mut tx = pool.begin().await?;
    target(&mut tx, account, id, "audiobook", true).await?;
    let prior = prior(&mut tx, account, id, true).await?;
    let sources = sources(&mut *tx, account, &[id], true).await?;
    Ok((tx, Audio::new(&sources), prior))
}

pub(super) async fn watched(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    finished: bool,
    requested: Option<Uuid>,
) -> Result<Change, ApiError> {
    let (mut tx, mut audio, mut prior) = audio_edit(pool, account, id).await?;
    if requested.is_some_and(|id| audio.find(id).is_none()) {
        return Err(hidden());
    }
    let stamp = clock(&mut tx).await?;
    let hidden = prior.as_ref().is_some_and(|p| p.continue_hidden);
    let mut plays = prior.as_mut().map(|p| p.plays(&audio)).unwrap_or_default();
    audio.reanchor(&mut plays);
    let mut entries = Vec::new();
    for chapter in audio
        .chapters
        .iter()
        .filter(|c| requested.is_none_or(|id| id == c.id))
    {
        let old = plays.get(&chapter.id);
        let changed = old.map_or(finished, |p| {
            p.finished != finished || (!finished && (p.absolute > chapter.start_ms || p.played))
        });
        if changed {
            let play = Play::new(chapter, 0, finished, finished && requested.is_some(), stamp);
            entries.push(Entry {
                id: chapter.id,
                revision: play.revision,
                hidden,
                prior: plays.insert(chapter.id, play),
            });
        }
    }
    if entries.is_empty() {
        return Ok(Change::default());
    }
    Update::audio(&mut audio, plays)
        .persist(&mut tx, account, id, stamp, stamp, false)
        .await?;
    let token: Uuid = sqlx::query_scalar(
        "INSERT INTO progress_undo(account_id,scope,target,entries,applied_at)
         VALUES($1,'catalog',$2,$3,$4)
         ON CONFLICT(account_id,scope,target) DO UPDATE SET
           token=excluded.token,entries=excluded.entries,applied_at=excluded.applied_at
         RETURNING token",
    )
    .bind(account)
    .bind(id)
    .bind(SqlJson(&entries))
    .bind(stamp)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Change {
        changed: entries.len() as i64,
        undo: Some(token),
    })
}

pub(in crate::http) async fn undo(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    token: Uuid,
) -> Result<Restored, ApiError> {
    let (mut tx, mut audio, prior) = audio_edit(pool, account, id).await?;
    let receipt = sqlx::query_as::<_, (SqlJson<Vec<Entry>>, DateTime<Utc>)>(
        "DELETE FROM progress_undo WHERE account_id=$1 AND scope='catalog' AND target=$2
           AND token=$3 AND applied_at>now()-interval '10 minutes' RETURNING entries,applied_at",
    )
    .bind(account)
    .bind(id)
    .bind(token)
    .fetch_optional(&mut *tx)
    .await?;
    let mut result = Restored::default();
    if let Some((SqlJson(entries), changed_at)) = receipt {
        result.skipped = entries.len() as u64;
        if let Some(mut prior) = prior {
            let restore_hidden = entries.first().is_some_and(|entry| entry.hidden);
            let mut plays = prior.plays(&audio);
            for entry in entries {
                if audio.find(entry.id).is_none()
                    || !plays
                        .get(&entry.id)
                        .is_some_and(|p| p.revision == entry.revision)
                {
                    continue;
                }
                if let Some(previous) = entry.prior {
                    plays.insert(entry.id, previous);
                } else {
                    plays.remove(&entry.id);
                }
                result.restored += 1;
                result.skipped -= 1;
            }
            if result.restored > 0 {
                audio.reanchor(&mut plays);
                let hidden = if prior.shelf_changed_at == changed_at {
                    restore_hidden
                } else {
                    prior.continue_hidden
                };
                let now = clock(&mut tx).await?;
                Update::audio(&mut audio, plays)
                    .persist(&mut tx, account, id, prior.updated_at, now, hidden)
                    .await?;
            }
        }
    }
    tx.commit().await?;
    Ok(result)
}
