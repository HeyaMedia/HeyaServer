//! Move the files of a season to the episodes that a person chose, and take
//! what each account did with them along. A move is a hand assignment of each
//! file, so rescans keep it. The assignment also records the move, so that it
//! can be undone.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use super::{
    assigned::{self, Anchor, Choice},
    catalog,
    parse::{self, Entry},
};
use crate::metadata::{SeasonList, set_edit, set_title};

const ASSIGNED: &str = "assigned";
/// The field of an assignment that records a move.
const MOVED: &str = "moved";

#[derive(Debug)]
pub enum Error {
    /// The request cannot be applied as it stands. The code says why.
    Refused(&'static str),
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for Error {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(error)
    }
}
impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Failed(error.into())
    }
}
impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Failed(error.into())
    }
}

type Result<T> = std::result::Result<T, Error>;

#[derive(sqlx::FromRow)]
pub struct Season {
    pub id: Uuid,
    pub number: i32,
    pub library_id: Uuid,
    pub series_id: Uuid,
    pub series_key: String,
    pub series_title: String,
    pub series_year: Option<i32>,
}

pub async fn season(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<Option<Season>> {
    sqlx::query_as(
        "SELECT s.id,n.season_number AS number,s.library_id,p.id AS series_id,
                p.entity_key AS series_key,p.title AS series_title,p.year AS series_year
         FROM entities s JOIN entity_specs n ON n.kind='season' AND n.id=s.id
         JOIN entities p ON p.id=s.parent_id JOIN entity_specs t ON t.kind='series' AND t.id=p.id
         JOIN libraries l ON l.id=s.library_id AND l.removed_at IS NULL
         WHERE s.id=$1",
    )
    .bind(id)
    .fetch_optional(conn)
    .await
}

#[derive(Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Slot {
    pub season: i32,
    pub episodes: Vec<i32>,
}

pub struct Move {
    pub file_id: Uuid,
    pub to: Slot,
    /// Which part of the episode the file holds, for an episode in several files.
    pub part: Option<i32>,
}

#[derive(Clone, Serialize, Deserialize)]
struct FileRecord {
    file: Uuid,
    /// The assignment that the file had before.
    previous: Option<String>,
    from: Slot,
    to: Slot,
}

/// State that joined an episode which kept state of its own. Undo moves back
/// exactly these rows.
#[derive(Clone, Serialize, Deserialize)]
struct Joined {
    from: Uuid,
    to: Uuid,
    plays: Vec<Uuid>,
    items: Vec<Uuid>,
    edits: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    batch: Uuid,
    season: Uuid,
    files: Vec<FileRecord>,
    /// Episodes whose whole state went to another episode. Undo sends the
    /// state of the second back to the first.
    whole: Vec<(Uuid, Uuid)>,
    joined: Vec<Joined>,
    /// Progress rows as they were, for the accounts and episodes of a join.
    progress: Vec<Value>,
    /// The account and episode of every progress row that took part in a join,
    /// also where the episode had no row before.
    joins: Vec<(Uuid, Uuid)>,
}

/// What a move or its undo carried along.
#[derive(Default, Serialize, schemars::JsonSchema)]
pub struct Carried {
    /// Watched state and positions, one per account and episode.
    pub progress: usize,
    pub plays: usize,
    pub list_items: usize,
    /// Episodes whose hand edits moved.
    pub edits: usize,
}

pub struct Moved {
    pub file_id: Uuid,
    pub from: Slot,
    pub to: Slot,
}

pub struct Outcome {
    pub files: Vec<Moved>,
    pub carried: Carried,
}

#[derive(Clone, sqlx::FromRow)]
struct Placement {
    entity_id: Uuid,
    season_key: String,
    entity_key: String,
    title: String,
    season: i32,
    number: i32,
    available: bool,
    file_id: Option<Uuid>,
}

/// Every episode of a series with its primary files.
async fn layout(conn: &mut PgConnection, series: Uuid) -> sqlx::Result<Vec<Placement>> {
    sqlx::query_as(
        "SELECT e.id AS entity_id,s.entity_key AS season_key,e.entity_key,e.title,
                n.season_number AS season,t.episode_number AS number,e.available,f.id AS file_id
         FROM entities s JOIN entity_specs n ON n.kind='season' AND n.id=s.id
         JOIN entities e ON e.parent_id=s.id AND e.kind='episode'
         JOIN entity_specs t ON t.kind='episode' AND t.id=e.id
         LEFT JOIN (entity_files ef JOIN library_files f ON f.id=ef.file_id
                    AND f.class='primary' AND f.status<>'missing') ON ef.entity_id=e.id
         WHERE s.parent_id=$1 AND s.kind='season'
         ORDER BY n.season_number,t.episode_number,e.available DESC,e.id",
    )
    .bind(series)
    .fetch_all(conn)
    .await
}

fn files_by_entity(rows: &[Placement]) -> HashMap<Uuid, BTreeSet<Uuid>> {
    let mut found: HashMap<Uuid, BTreeSet<Uuid>> = HashMap::new();
    for row in rows {
        if let Some(file) = row.file_id {
            found.entry(row.entity_id).or_default().insert(file);
        }
    }
    found
}

/// The episodes of one file, in number order.
fn entities_of(rows: &[Placement], file: Uuid) -> Vec<&Placement> {
    rows.iter()
        .filter(|row| row.file_id == Some(file))
        .collect()
}

fn slot_of(rows: &[Placement], file: Uuid) -> Option<Slot> {
    let linked = entities_of(rows, file);
    let season = linked.first()?.season;
    Some(Slot {
        season,
        episodes: linked.iter().map(|row| row.number).collect(),
    })
}

/// The assignment that puts a file in a slot, on the episode items that the
/// series already has there.
fn choice(season: &Season, rows: &[Placement], to: &Slot, part: Option<i32>) -> Choice {
    let existing = match to.episodes[..] {
        [number] => rows
            .iter()
            .find(|row| row.season == to.season && row.number == number),
        _ => None,
    };
    Choice {
        title: season.series_title.clone(),
        year: season.series_year,
        season: Some(to.season),
        episodes: to.episodes.clone(),
        episode_title: existing.map(|row| row.title.clone()),
        part,
        anchor: Anchor {
            top: Some(season.series_key.clone()),
            season: rows
                .iter()
                .find(|row| row.season == to.season)
                .map(|row| row.season_key.clone()),
            leaf: existing.map(|row| row.entity_key.clone()),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Each file must now be exactly where it was sent, and no episode item may
/// have changed its own number on the way.
fn verify(before: &[Placement], after: &[Placement], wanted: &[(Uuid, Slot)]) -> Result<()> {
    for (file, slot) in wanted {
        if slot_of(after, *file).as_ref() != Some(slot) {
            return Err(Error::Refused("destination_unsupported"));
        }
        for number in &slot.episodes {
            let items: BTreeSet<_> = after
                .iter()
                .filter(|row| row.season == slot.season && row.number == *number && row.available)
                .map(|row| row.entity_id)
                .collect();
            if items.len() > 1 {
                return Err(Error::Refused("slot_conflict"));
            }
        }
    }
    let numbers: HashMap<_, _> = before
        .iter()
        .map(|row| (row.entity_id, (row.season, row.number)))
        .collect();
    let renumbered = after.iter().any(|row| {
        numbers
            .get(&row.entity_id)
            .is_some_and(|&old| old != (row.season, row.number))
    });
    if renumbered {
        return Err(Error::Refused("destination_unsupported"));
    }
    Ok(())
}

async fn progress_rows(conn: &mut PgConnection, ids: &[Uuid]) -> sqlx::Result<Vec<Value>> {
    sqlx::query_scalar("SELECT to_jsonb(p)-'chosen'-'hidden'-'shift_ms' FROM account_items p WHERE p.position_unit IS NOT NULL AND entity_id=ANY($1)")
        .bind(ids)
        .fetch_all(conn)
        .await
}

fn uuid(row: &Value, key: &str) -> Option<Uuid> {
    row.get(key)?.as_str()?.parse().ok()
}

/// Two rows of one account that now mean the same episode. The one played
/// last keeps its position.
fn combine(a: Value, b: Value) -> Value {
    let played = |row: &Value| {
        row["last_played_at"]
            .as_str()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
    };
    let (mut base, other) = if played(&b) > played(&a) {
        (b, a)
    } else {
        (a, b)
    };
    let finished = base["finished"] == json!(true) || other["finished"] == json!(true);
    let plays =
        base["play_count"].as_i64().unwrap_or(0) + other["play_count"].as_i64().unwrap_or(0);
    base["finished"] = json!(finished);
    base["play_count"] = json!(plays);
    base
}

/// Replace the progress rows of these episodes. A file reference stays only
/// where the episode still has the file.
async fn write_progress(
    conn: &mut PgConnection,
    ids: &[Uuid],
    rows: impl IntoIterator<Item = Value>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE account_items SET position_unit=NULL WHERE position_unit IS NOT NULL
                 AND shift_ms IS NOT NULL AND entity_id=ANY($1)",
    )
    .bind(ids)
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM account_items WHERE position_unit IS NOT NULL AND shift_ms IS NULL AND entity_id=ANY($1)")
        .bind(ids)
        .execute(&mut *conn)
        .await?;
    let links: BTreeSet<(Uuid, Uuid)> =
        sqlx::query_as("SELECT entity_id,file_id FROM entity_files WHERE entity_id=ANY($1)")
            .bind(ids)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect();
    let mut merged: BTreeMap<(Uuid, Uuid), Value> = BTreeMap::new();
    for row in rows {
        let (Some(account), Some(entity)) = (uuid(&row, "account_id"), uuid(&row, "entity_id"))
        else {
            continue;
        };
        let key = (account, entity);
        let row = match merged.remove(&key) {
            Some(other) => combine(other, row),
            None => row,
        };
        merged.insert(key, row);
    }
    let rows: Vec<Value> = merged
        .into_iter()
        .map(|((_, entity), mut row)| {
            for key in [
                "preferred_file_id",
                "previous_preferred_file_id",
                "reading_file_id",
                "previous_reading_file_id",
            ] {
                if uuid(&row, key).is_some_and(|file| !links.contains(&(entity, file))) {
                    row[key] = Value::Null;
                }
            }
            row
        })
        .collect();
    sqlx::query(
        "INSERT INTO account_items AS p(account_id,entity_id,position,position_unit,finished,
             play_count,last_played_at,preferred_file_id,continue_hidden,reading_file_id,
             reading_spine_item,reading_page,reading_progression,audiobook_chapter_id,undo_expires_at,
             previous_position,previous_position_unit,previous_finished,previous_play_count,previous_last_played_at,
             previous_preferred_file_id,previous_continue_hidden,previous_reading_file_id,previous_reading_spine_item,previous_reading_page,
             previous_reading_progression,previous_audiobook_chapter_id,updated_at,last_observed_at,shelf_changed_at,
             position_unknown,previous_position_unknown,undo_token,undo_root_id,undo_total,
             of_song,season_id)
         SELECT account_id,entity_id,position,position_unit,finished,
             play_count,last_played_at,preferred_file_id,continue_hidden,reading_file_id,
             reading_spine_item,reading_page,reading_progression,audiobook_chapter_id,undo_expires_at,
             previous_position,previous_position_unit,previous_finished,previous_play_count,previous_last_played_at,
             previous_preferred_file_id,previous_continue_hidden,previous_reading_file_id,previous_reading_spine_item,previous_reading_page,
             previous_reading_progression,previous_audiobook_chapter_id,updated_at,last_observed_at,shelf_changed_at,
             position_unknown,previous_position_unknown,undo_token,undo_root_id,undo_total,
             of_song,season_id
         FROM jsonb_populate_recordset(NULL::account_items,$1) WHERE position_unit IS NOT NULL
         ON CONFLICT(account_id,entity_id) DO UPDATE SET
             (position,position_unit,finished,play_count,last_played_at,
             preferred_file_id,continue_hidden,reading_file_id,reading_spine_item,reading_page,
             reading_progression,audiobook_chapter_id,undo_expires_at,previous_position,previous_position_unit,
             previous_finished,previous_play_count,previous_last_played_at,previous_preferred_file_id,previous_continue_hidden,
             previous_reading_file_id,previous_reading_spine_item,previous_reading_page,previous_reading_progression,previous_audiobook_chapter_id,
             updated_at,last_observed_at,shelf_changed_at,position_unknown,previous_position_unknown,
             undo_token,undo_root_id,undo_total,of_song,season_id) =
             (excluded.position,excluded.position_unit,excluded.finished,excluded.play_count,
             excluded.last_played_at,excluded.preferred_file_id,excluded.continue_hidden,excluded.reading_file_id,
             excluded.reading_spine_item,excluded.reading_page,excluded.reading_progression,excluded.audiobook_chapter_id,
             excluded.undo_expires_at,excluded.previous_position,excluded.previous_position_unit,excluded.previous_finished,
             excluded.previous_play_count,excluded.previous_last_played_at,excluded.previous_preferred_file_id,excluded.previous_continue_hidden,
             excluded.previous_reading_file_id,excluded.previous_reading_spine_item,excluded.previous_reading_page,excluded.previous_reading_progression,
             excluded.previous_audiobook_chapter_id,excluded.updated_at,excluded.last_observed_at,excluded.shelf_changed_at,
             excluded.position_unknown,excluded.previous_position_unknown,excluded.undo_token,excluded.undo_root_id,
             excluded.undo_total,excluded.of_song,excluded.season_id)
         WHERE p.position_unit IS NULL",
    )
    .bind(Value::Array(rows))
    .execute(conn)
    .await?;
    Ok(())
}

/// Repoint the rows of `table`: named rows to their target, and every other
/// row of a source episode to the episode it maps to. All move at once, so
/// swaps and chains are safe. Returns each moved row with its old episode.
async fn repoint(
    conn: &mut PgConnection,
    table: &'static str,
    whole: &[(Uuid, Uuid)],
    named: &[(Uuid, Uuid)],
) -> sqlx::Result<Vec<(Uuid, Uuid)>> {
    let (from, to): (Vec<_>, Vec<_>) = whole.iter().copied().unzip();
    let (rows, targets): (Vec<_>, Vec<_>) = named.iter().copied().unzip();
    let scope = if table == "list_items" {
        "t.origin='saved' AND "
    } else {
        ""
    };
    let sql = format!(
        "WITH named AS (SELECT * FROM unnest($3::uuid[],$4::uuid[]) v(id,target)),
         moves AS MATERIALIZED (
             SELECT t.id,t.entity_id AS source,coalesce(n.target,w.target) AS target
             FROM {table} t
             LEFT JOIN named n ON n.id=t.id
             LEFT JOIN unnest($1::uuid[],$2::uuid[]) w(source,target) ON w.source=t.entity_id
             WHERE {scope}(t.entity_id=ANY($1) OR t.id=ANY($3))
         )
         UPDATE {table} t SET entity_id=m.target FROM moves m
         WHERE {scope}t.id=m.id AND m.target IS NOT NULL RETURNING t.id,m.source"
    );
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(from)
        .bind(to)
        .bind(rows)
        .bind(targets)
        .fetch_all(conn)
        .await
}

type Edits = HashMap<Uuid, BTreeMap<String, String>>;

async fn edits(conn: &mut PgConnection, ids: &[Uuid]) -> sqlx::Result<Edits> {
    let rows: Vec<(Uuid, String, String)> =
        sqlx::query_as("SELECT entity_id,key,value FROM entity_fields WHERE field_type='edit' AND entity_id=ANY($1)")
            .bind(ids)
            .fetch_all(conn)
            .await?;
    let mut found = Edits::new();
    for (id, key, value) in rows {
        found.entry(id).or_default().insert(key, value);
    }
    Ok(found)
}

async fn write_edit(
    conn: &mut PgConnection,
    id: Uuid,
    key: &str,
    value: Option<&str>,
) -> Result<()> {
    if key != "title" {
        set_edit(conn, id, key, value).await?;
        return Ok(());
    }
    if set_title(conn, id, value).await? {
        return Ok(());
    }
    // An episode without a file shows nothing. Save the row alone; the title
    // is computed again when a file arrives.
    let sql = match value {
        Some(_) => {
            "INSERT INTO entity_fields(field_type,entity_id,key,value) VALUES('edit',$1,'title',$2)
             ON CONFLICT(entity_id,key) WHERE field_type='edit' DO UPDATE SET value=excluded.value"
        }
        None => {
            "DELETE FROM entity_fields WHERE field_type='edit' AND entity_id=$1 AND key='title' AND $2::text IS NULL"
        }
    };
    sqlx::query(sql).bind(id).bind(value).execute(conn).await?;
    Ok(())
}

/// Make the edits of these episodes equal to `wanted`. Returns how many
/// episodes changed.
async fn write_edits(conn: &mut PgConnection, ids: &[Uuid], wanted: &Edits) -> Result<usize> {
    let current = edits(conn, ids).await?;
    let none = BTreeMap::new();
    let mut changed = Vec::new();
    for &id in ids {
        let old = current.get(&id).unwrap_or(&none);
        let new = wanted.get(&id).unwrap_or(&none);
        if old == new {
            continue;
        }
        for key in old.keys().filter(|key| !new.contains_key(*key)) {
            write_edit(conn, id, key, None).await?;
        }
        for (key, value) in new
            .iter()
            .filter(|(key, value)| old.get(*key) != Some(value))
        {
            write_edit(conn, id, key, Some(value)).await?;
        }
        changed.push(id);
    }
    crate::metadata::apply_edits(conn, &changed).await?;
    Ok(changed.len())
}

async fn saved(conn: &mut PgConnection, files: &[Uuid]) -> sqlx::Result<HashMap<Uuid, String>> {
    Ok(sqlx::query_as::<_, (Uuid, String)>(
        "SELECT file_id,value FROM file_details
         WHERE file_id=ANY($1) AND key=$2 AND ordinal=0",
    )
    .bind(files)
    .bind(ASSIGNED)
    .fetch_all(conn)
    .await?
    .into_iter()
    .collect())
}

/// The state of episodes before their files moved.
struct Held {
    before: Vec<Placement>,
    progress: Vec<Value>,
    edits: Edits,
}

async fn held(conn: &mut PgConnection, before: Vec<Placement>) -> sqlx::Result<Held> {
    let episodes: Vec<Uuid> = before.iter().map(|row| row.entity_id).collect();
    Ok(Held {
        progress: progress_rows(&mut *conn, &episodes).await?,
        edits: edits(&mut *conn, &episodes).await?,
        before,
    })
}

impl Held {
    /// Add episodes that nothing has changed yet.
    async fn join(&mut self, conn: &mut PgConnection, rows: Vec<Placement>) -> sqlx::Result<()> {
        let more = held(conn, rows).await?;
        self.before.extend(more.before);
        self.progress.extend(more.progress);
        self.edits.extend(more.edits);
        Ok(())
    }
}

/// What went where, as undo needs it.
struct Trail {
    whole: Vec<(Uuid, Uuid)>,
    joined: Vec<Joined>,
    progress: Vec<Value>,
    joins: BTreeSet<(Uuid, Uuid)>,
    carried: Carried,
}

/// Take what each account did with the episodes along with their files, which
/// have moved already.
async fn carry(
    conn: &mut PgConnection,
    files: &[Uuid],
    held: &Held,
    after: &[Placement],
) -> Result<Trail> {
    let moving: BTreeSet<Uuid> = files.iter().copied().collect();
    let (before, old_progress, old_edits) = (&held.before, &held.progress, &held.edits);
    // Which episode takes the state of which.
    let had = files_by_entity(before);
    let has = files_by_entity(after);
    let mut sends: BTreeMap<Uuid, Uuid> = BTreeMap::new();
    // Episodes that keep other files: only what names the moved file leaves.
    let mut versions: Vec<(Uuid, Uuid, Uuid)> = Vec::new();
    for &file in files {
        let old = entities_of(before, file);
        let new = entities_of(after, file);
        for (index, source) in old.iter().enumerate() {
            let Some(target) = new.get(index.min(new.len().saturating_sub(1))) else {
                continue;
            };
            let (source, target) = (source.entity_id, target.entity_id);
            if source == target {
                continue;
            }
            if had[&source].is_subset(&moving) {
                sends.entry(source).or_insert(target);
            } else {
                versions.push((source, target, file));
            }
        }
    }
    // Close each chain: what the last, empty episode held goes to the episode
    // that the chain left empty. Then nothing is merged and undo is exact.
    let targets: BTreeSet<Uuid> = sends.values().copied().collect();
    let starts: Vec<Uuid> = sends
        .keys()
        .copied()
        .filter(|id| !targets.contains(id) && !has.contains_key(id))
        .collect();
    for start in starts {
        let mut end = start;
        let mut visited = BTreeSet::new();
        while let Some(&next) = sends.get(&end) {
            if !visited.insert(end) {
                break;
            }
            end = next;
        }
        if end != start && !had.contains_key(&end) && !sends.contains_key(&end) {
            sends.insert(end, start);
        }
    }
    let mut incoming: HashMap<Uuid, usize> = HashMap::new();
    for &target in sends.values() {
        *incoming.entry(target).or_default() += 1;
    }
    let (whole, shared): (Vec<_>, Vec<_>) =
        sends
            .iter()
            .map(|(a, b)| (*a, *b))
            .partition(|(_, target)| {
                incoming[target] == 1 && (sends.contains_key(target) || !had.contains_key(target))
            });
    let mut carried = Carried::default();

    // Watched state.
    let whole_map: HashMap<Uuid, Uuid> = whole.iter().copied().collect();
    let shared_map: HashMap<Uuid, Uuid> = shared.iter().copied().collect();
    let mut touched: BTreeSet<Uuid> = sends.keys().chain(sends.values()).copied().collect();
    touched.extend(versions.iter().flat_map(|(a, b, _)| [*a, *b]));
    let touched: Vec<Uuid> = touched.into_iter().collect();
    let mut joins: BTreeSet<(Uuid, Uuid)> = BTreeSet::new();
    let mut rows = Vec::new();
    for row in old_progress
        .iter()
        .filter(|row| uuid(row, "entity_id").is_some_and(|id| touched.contains(&id)))
    {
        let (Some(account), Some(source)) = (uuid(row, "account_id"), uuid(row, "entity_id"))
        else {
            continue;
        };
        let version = versions.iter().find(|(entity, _, file)| {
            *entity == source && uuid(row, "preferred_file_id") == Some(*file)
        });
        let target = whole_map
            .get(&source)
            .or_else(|| shared_map.get(&source))
            .copied()
            .or(version.map(|v| v.1));
        let mut row = row.clone();
        if let Some(target) = target {
            row["entity_id"] = json!(target);
            carried.progress += 1;
            if !whole_map.contains_key(&source) {
                joins.insert((account, source));
                joins.insert((account, target));
            }
        }
        rows.push(row);
    }
    let snapshot: Vec<Value> = old_progress
        .iter()
        .filter(|row| {
            uuid(row, "account_id")
                .zip(uuid(row, "entity_id"))
                .is_some_and(|key| joins.contains(&key))
        })
        .cloned()
        .collect();
    write_progress(&mut *conn, &touched, rows).await?;

    // Plays and list entries.
    let mut joined: Vec<Joined> = shared
        .iter()
        .copied()
        .chain(versions.iter().map(|(a, b, _)| (*a, *b)))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|(from, to)| Joined {
            from,
            to,
            plays: Vec::new(),
            items: Vec::new(),
            edits: Vec::new(),
        })
        .collect();
    // A bookmark or a chosen song file follows its file.
    let bookmarks: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        "SELECT id,entity_id,bookmark_file_id FROM list_items WHERE origin='saved' AND bookmark_file_id=ANY($1)",
    )
    .bind(files)
    .fetch_all(&mut *conn)
    .await?;
    let named: Vec<(Uuid, Uuid)> = bookmarks
        .iter()
        .filter_map(|&(item, entity, file)| {
            versions
                .iter()
                .find(|v| v.0 == entity && v.2 == file)
                .map(|v| (item, v.1))
        })
        .collect();
    let all: Vec<(Uuid, Uuid)> = sends.iter().map(|(a, b)| (*a, *b)).collect();
    let plays = repoint(&mut *conn, "play_events", &all, &[]).await?;
    let items = repoint(&mut *conn, "list_items", &all, &named).await?;
    repoint(&mut *conn, "room_items", &all, &[]).await?;
    carried.plays = plays.len();
    carried.list_items = items.len();
    for record in &mut joined {
        record.plays = plays
            .iter()
            .filter(|(_, source)| *source == record.from)
            .map(|(id, _)| *id)
            .collect();
        record.items = items
            .iter()
            .filter(|(_, source)| *source == record.from)
            .map(|(id, _)| *id)
            .collect();
    }

    // Hand edits.
    let mut new_edits = old_edits.clone();
    for source in sends.keys() {
        new_edits.remove(source);
    }
    for (source, target) in &whole {
        new_edits.remove(target);
        if let Some(values) = old_edits.get(source) {
            new_edits.insert(*target, values.clone());
        }
    }
    for (source, target) in &shared {
        let Some(values) = old_edits.get(source) else {
            continue;
        };
        let held = new_edits.entry(*target).or_default();
        let mut kept = BTreeMap::new();
        let mut taken = Vec::new();
        for (key, value) in values {
            if held.contains_key(key) {
                kept.insert(key.clone(), value.clone());
            } else {
                held.insert(key.clone(), value.clone());
                taken.push(key.clone());
            }
        }
        // An edit that the destination already has stays where it was.
        new_edits.entry(*source).or_default().extend(kept);
        for record in joined.iter_mut().filter(|r| r.from == *source) {
            record.edits.clone_from(&taken);
        }
    }
    carried.edits = write_edits(&mut *conn, &touched, &new_edits).await?;
    Ok(Trail {
        whole,
        joined,
        progress: snapshot,
        joins,
        carried,
    })
}

/// Files that a scan read again under other names. Those that changed their
/// episode, also to one of another series, take its state along, and its record
/// where `heya.media` has that record at the new number too. Files of the same
/// series that wait for their inspection come along: one at a time, a file
/// would meet the episode of the file whose place it takes.
pub async fn follow(
    conn: &mut PgConnection,
    library: Uuid,
    kind: super::Kind,
    mut entries: Vec<(Uuid, Option<Entry>)>,
) -> anyhow::Result<()> {
    let files: Vec<Uuid> = entries.iter().map(|(id, _)| *id).collect();
    if !matches!(kind, super::Kind::Tv | super::Kind::Anime) {
        return catalog::apply_entries(conn, library, &entries).await;
    }
    let mut places = slots(&mut *conn, &files).await?;
    let keys = series_keys(&mut *conn, &places).await?;
    // The number is another one, or the series is.
    let leaves = |place: Option<&(Uuid, Slot)>, entry: &Entry| {
        place.is_some_and(|(series, slot)| {
            differs(slot, entry) || keys.get(series) != Some(&catalog::series_key(kind, entry))
        })
    };
    let series: Vec<Uuid> = entries
        .iter()
        .filter(|(id, entry)| entry.as_ref().is_some_and(|e| leaves(places.get(id), e)))
        .map(|(id, _)| places[id].0)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if series.is_empty() {
        return catalog::apply_entries(conn, library, &entries).await;
    }
    let waiting: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT DISTINCT f.id,f.path FROM entities s JOIN entities e ON e.parent_id=s.id
         JOIN entity_files x ON x.entity_id=e.id JOIN library_files f ON f.id=x.file_id
         WHERE s.parent_id=ANY($1) AND s.kind='season' AND e.kind='episode'
           AND f.class='primary' AND f.status<>'missing' AND f.inspection_pending
           AND NOT f.id=ANY($2) ORDER BY f.id",
    )
    .bind(&series)
    .bind(&files)
    .fetch_all(&mut *conn)
    .await?;
    let ids: Vec<Uuid> = waiting.iter().map(|(id, _)| *id).collect();
    let sidecars = super::deferred::sidecars(&mut *conn, &ids).await?;
    let others = slots(&mut *conn, &ids).await?;
    for (id, path) in waiting {
        if let (Some(entry), _) = parse::identify(kind, &path, &sidecars, None)
            && leaves(others.get(&id), &entry)
        {
            entries.push((id, Some(entry)));
        }
    }
    places.extend(others);
    let mut before = Vec::new();
    for &id in &series {
        before.extend(layout(&mut *conn, id).await?);
    }
    let mut held = held(&mut *conn, before).await?;
    catalog::apply_entries(&mut *conn, library, &entries).await?;
    let files: Vec<Uuid> = entries.iter().map(|(id, _)| *id).collect();
    let now = slots(&mut *conn, &files).await?;
    let moved: Vec<Uuid> = files
        .into_iter()
        .filter(|id| matches!((places.get(id), now.get(id)), (Some(a), Some(b)) if a != b))
        .collect();
    if moved.is_empty() {
        return Ok(());
    }
    let mut after = Vec::new();
    for &id in &series {
        after.extend(layout(&mut *conn, id).await?);
    }
    // A series that files came to: it was as it is now, without them.
    let known: BTreeSet<Uuid> = held.before.iter().map(|row| row.entity_id).collect();
    let mut joined = Vec::new();
    let reached: BTreeSet<Uuid> = moved.iter().map(|id| now[id].0).collect();
    for id in reached.into_iter().filter(|id| !series.contains(id)) {
        let rows = layout(&mut *conn, id).await?;
        for row in rows.iter().filter(|row| !known.contains(&row.entity_id)) {
            let mut row = row.clone();
            row.file_id = row
                .file_id
                .filter(|file| places.get(file).is_none_or(|(series, _)| *series == id))
                .filter(|file| places.contains_key(file) || !now.contains_key(file));
            joined.push(row);
        }
        after.extend(rows);
    }
    held.join(&mut *conn, joined).await?;
    let records = records(&mut *conn, &held.before).await?;
    match carry(&mut *conn, &moved, &held, &after).await {
        Ok(_) => {}
        Err(Error::Failed(error)) => return Err(error),
        Err(Error::Refused(code)) => anyhow::bail!(code),
    }
    // The title goes along where the catalog has it at the new number.
    let mut lists = HashMap::new();
    for file in moved {
        let id = now[&file].0;
        if let std::collections::hash_map::Entry::Vacant(list) = lists.entry(id) {
            list.insert(listed(&mut *conn, id).await?);
        }
        let old = entities_of(&held.before, file);
        for place in entities_of(&after, file) {
            let Some(&record) = lists[&id].get(&(place.season, place.number)) else {
                continue;
            };
            if old
                .iter()
                .any(|row| records.get(&row.entity_id) == Some(&record))
            {
                crate::metadata::pin(&mut *conn, place.entity_id, record).await?;
            }
        }
    }
    Ok(())
}

/// The catalog key of the series of each place.
async fn series_keys(
    conn: &mut PgConnection,
    places: &HashMap<Uuid, (Uuid, Slot)>,
) -> sqlx::Result<HashMap<Uuid, String>> {
    let ids: BTreeSet<Uuid> = places.values().map(|(series, _)| *series).collect();
    let ids: Vec<Uuid> = ids.into_iter().collect();
    let rows: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id,entity_key FROM entities WHERE id=ANY($1)")
            .bind(&ids)
            .fetch_all(conn)
            .await?;
    Ok(rows.into_iter().collect())
}

/// Whether a name puts a file at another episode. An absolute number says
/// nothing about the season.
fn differs(slot: &Slot, entry: &Entry) -> bool {
    let mut episodes = entry.episodes.clone();
    episodes.sort_unstable();
    episodes.dedup();
    !episodes.is_empty()
        && entry
            .season
            .is_some_and(|season| season != slot.season || episodes != slot.episodes)
}

/// The series and the place of each file.
async fn slots(
    conn: &mut PgConnection,
    files: &[Uuid],
) -> sqlx::Result<HashMap<Uuid, (Uuid, Slot)>> {
    let rows: Vec<(Uuid, Uuid, i32, Vec<i32>)> = sqlx::query_as(
        "SELECT x.file_id,s.parent_id,n.season_number,array_agg(t.episode_number ORDER BY t.episode_number)
         FROM entity_files x JOIN entity_specs t ON t.kind='episode' AND t.id=x.entity_id JOIN entities e ON e.id=t.id
         JOIN entities s ON s.id=e.parent_id JOIN entity_specs n ON n.kind='season' AND n.id=s.id
         WHERE x.file_id=ANY($1) GROUP BY 1,2,3",
    )
    .bind(files)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(file, series, season, episodes)| (file, (series, Slot { season, episodes })))
        .collect())
}

/// The record that each of these episodes shows.
async fn records(conn: &mut PgConnection, rows: &[Placement]) -> sqlx::Result<HashMap<Uuid, Uuid>> {
    let ids: Vec<Uuid> = rows.iter().map(|row| row.entity_id).collect();
    Ok(sqlx::query_as(
        "SELECT entity_id,provider_entity_key FROM entity_metadata
         WHERE entity_id=ANY($1) AND match_state='ready' AND provider_entity_key IS NOT NULL",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?
    .into_iter()
    .collect())
}

/// The record that `heya.media` has at each number of a series, as far as the
/// saved document says so.
async fn listed(conn: &mut PgConnection, series: Uuid) -> sqlx::Result<HashMap<(i32, i32), Uuid>> {
    let key: Option<String> = sqlx::query_scalar(
        "SELECT m.document_key FROM entity_metadata m JOIN entity_specs t ON t.kind='series' AND t.id=m.entity_id
         WHERE t.id=$1 AND m.document_key IS NOT NULL AND m.season_order IS NULL
           AND t.episode_order IS NULL",
    )
    .bind(series)
    .fetch_optional(conn)
    .await?;
    let Some(key) = key else {
        return Ok(HashMap::new());
    };
    let lists = match crate::metadata::document(&key).await {
        Ok(document) => {
            Vec::<SeasonList>::deserialize(&document["season_lists"]).unwrap_or_default()
        }
        Err(error) => {
            tracing::warn!(%error, "could not read episode lists");
            Vec::new()
        }
    };
    Ok(lists
        .iter()
        .flat_map(|list| {
            list.episodes
                .iter()
                .filter_map(|episode| Some(((list.number, episode.number), episode.id?)))
        })
        .collect())
}

/// Move the files in the caller's transaction. Roll it back for a dry run.
pub async fn apply(conn: &mut PgConnection, season: &Season, moves: &[Move]) -> Result<Outcome> {
    let mut tx = conn.begin().await?;
    super::lock_live(&mut tx, season.library_id).await?;
    let before = layout(&mut tx, season.series_id).await?;

    let mut wanted = Vec::new();
    let mut parts = HashMap::new();
    let mut seen = BTreeSet::new();
    for item in moves {
        let mut to = item.to.clone();
        to.episodes.sort_unstable();
        to.episodes.dedup();
        if !seen.insert(item.file_id)
            || !(0..=9999).contains(&to.season)
            || to.episodes.is_empty()
            || to.episodes.len() > 100
            || to.episodes.iter().any(|n| !(0..=99999).contains(n))
            || item.part.is_some_and(|part| !(1..=100).contains(&part))
        {
            return Err(Error::Refused("invalid_input"));
        }
        let from = slot_of(&before, item.file_id)
            .filter(|from| from.season == season.number)
            .ok_or(Error::Refused("file_not_in_season"))?;
        if from != to {
            wanted.push((item.file_id, from, to));
            parts.insert(item.file_id, item.part);
        }
    }
    if wanted.is_empty() {
        return Err(Error::Refused("nothing_to_move"));
    }
    let files: Vec<Uuid> = wanted.iter().map(|item| item.0).collect();
    let previous = saved(&mut tx, &files).await?;
    let held = held(&mut tx, before).await?;
    let before = &held.before;

    let choices: Vec<_> = wanted
        .iter()
        .map(|(file, _, to)| {
            let part = parts.get(file).copied().flatten();
            (*file, choice(season, before, to, part))
        })
        .collect();
    assigned::assign(&mut tx, season.library_id, &choices).await?;
    let after = layout(&mut tx, season.series_id).await?;
    let slots: Vec<_> = wanted
        .iter()
        .map(|(file, _, to)| (*file, to.clone()))
        .collect();
    verify(before, &after, &slots)?;

    let Trail {
        whole,
        joined,
        progress: snapshot,
        joins,
        carried,
    } = carry(&mut tx, &files, &held, &after).await?;

    let record = Record {
        batch: Uuid::now_v7(),
        season: season.id,
        files: wanted
            .iter()
            .map(|(file, from, to)| FileRecord {
                file: *file,
                previous: previous.get(file).cloned(),
                from: from.clone(),
                to: to.clone(),
            })
            .collect(),
        whole,
        joined,
        progress: snapshot,
        joins: joins.into_iter().collect(),
    };
    sqlx::query(
        "UPDATE file_details SET value=(value::jsonb || $3::jsonb)::text
         WHERE file_id=ANY($1) AND key=$2 AND ordinal=0",
    )
    .bind(&files)
    .bind(ASSIGNED)
    .bind(Value::Object(Map::from_iter([(
        MOVED.to_owned(),
        serde_json::to_value(&record)?,
    )])))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Outcome {
        files: wanted
            .into_iter()
            .map(|(file_id, from, to)| Moved { file_id, from, to })
            .collect(),
        carried,
    })
}

/// The latest move made from this season that is still recorded, with the
/// number of its files.
async fn latest(conn: &mut PgConnection, season: &Season) -> Result<Option<Record>> {
    // The key is a literal so that the partial index on assigned rows serves it.
    let values: Vec<Value> = sqlx::query_scalar(
        "SELECT d.value::jsonb->'moved' FROM file_details d
         JOIN library_files f ON f.id=d.file_id
         WHERE d.key='assigned' AND d.ordinal=0 AND f.library_id=$1
           AND d.value::jsonb->'moved'->>'season'=$2",
    )
    .bind(season.library_id)
    .bind(season.id.to_string())
    .fetch_all(conn)
    .await?;
    let mut found: Option<Record> = None;
    for value in values {
        let record: Record = serde_json::from_value(value)?;
        if found.as_ref().is_none_or(|old| record.batch > old.batch) {
            found = Some(record);
        }
    }
    Ok(found)
}

pub async fn undoable(conn: &mut PgConnection, season: &Season) -> Result<Option<usize>> {
    Ok(latest(conn, season).await?.map(|record| record.files.len()))
}

/// Undo the latest move made from this season, in the caller's transaction.
pub async fn undo(conn: &mut PgConnection, season: &Season) -> Result<Outcome> {
    let mut tx = conn.begin().await?;
    super::lock_live(&mut tx, season.library_id).await?;
    let record = latest(&mut tx, season)
        .await?
        .ok_or(Error::Refused("nothing_to_undo"))?;
    let files: Vec<Uuid> = record.files.iter().map(|file| file.file).collect();
    let current = saved(&mut tx, &files).await?;
    let before = layout(&mut tx, season.series_id).await?;
    let unchanged = record.files.iter().all(|file| {
        current
            .get(&file.file)
            .and_then(|value| serde_json::from_str::<Value>(value).ok())
            .is_some_and(|value| value[MOVED]["batch"] == json!(record.batch))
            && slot_of(&before, file.file).as_ref() == Some(&file.to)
    });
    if !unchanged {
        return Err(Error::Refused("changed_since"));
    }
    let episodes: Vec<Uuid> = before.iter().map(|row| row.entity_id).collect();
    let old_progress = progress_rows(&mut tx, &episodes).await?;
    let old_edits = edits(&mut tx, &episodes).await?;

    // Put back the earlier assignments, then read the other files by name.
    let mut restored = Vec::new();
    for file in &record.files {
        let Some(previous) = &file.previous else {
            continue;
        };
        sqlx::query("UPDATE file_details SET value=$3 WHERE file_id=$1 AND key=$2 AND ordinal=0")
            .bind(file.file)
            .bind(ASSIGNED)
            .bind(previous)
            .execute(&mut *tx)
            .await?;
        restored.push((file.file, None));
    }
    catalog::apply_entries(&mut tx, season.library_id, &restored).await?;
    let unassigned: Vec<Uuid> = record
        .files
        .iter()
        .filter(|file| file.previous.is_none())
        .map(|file| file.file)
        .collect();
    assigned::unassign(&mut tx, season.library_id, &unassigned).await?;
    let mut after = layout(&mut tx, season.series_id).await?;
    // A name alone can read differently from where the file was.
    let astray: Vec<_> = record
        .files
        .iter()
        .filter(|file| slot_of(&after, file.file).as_ref() != Some(&file.from))
        .map(|file| (file.file, choice(season, &after, &file.from, None)))
        .collect();
    if !astray.is_empty() {
        assigned::assign(&mut tx, season.library_id, &astray).await?;
        after = layout(&mut tx, season.series_id).await?;
    }
    let slots: Vec<_> = record
        .files
        .iter()
        .map(|file| (file.file, file.from.clone()))
        .collect();
    verify(&before, &after, &slots)?;

    let back: Vec<(Uuid, Uuid)> = record.whole.iter().map(|&(a, b)| (b, a)).collect();
    let back_map: HashMap<Uuid, Uuid> = back.iter().copied().collect();
    let mut carried = Carried::default();

    // The snapshot replaces these rows, or their absence.
    let held: BTreeSet<(Uuid, Uuid)> = record.joins.iter().copied().collect();
    let joined_ids: BTreeSet<Uuid> = record.joined.iter().flat_map(|j| [j.from, j.to]).collect();
    let mut touched: BTreeSet<Uuid> = back.iter().flat_map(|&(a, b)| [a, b]).collect();
    touched.extend(&joined_ids);
    let touched: Vec<Uuid> = touched.into_iter().collect();
    let mut rows = record.progress.clone();
    carried.progress = rows.len();
    for row in old_progress
        .iter()
        .filter(|row| uuid(row, "entity_id").is_some_and(|id| touched.contains(&id)))
    {
        let (Some(account), Some(source)) = (uuid(row, "account_id"), uuid(row, "entity_id"))
        else {
            continue;
        };
        // What came to an emptied episode as a whole is not in the snapshot.
        if held.contains(&(account, source)) && !back_map.contains_key(&source) {
            continue;
        }
        let mut row = row.clone();
        if let Some(&target) = back_map.get(&source) {
            if held.contains(&(account, target)) {
                continue;
            }
            row["entity_id"] = json!(target);
            carried.progress += 1;
        }
        rows.push(row);
    }
    write_progress(&mut tx, &touched, rows).await?;

    let plays: Vec<(Uuid, Uuid)> = record
        .joined
        .iter()
        .flat_map(|j| j.plays.iter().map(|&id| (id, j.from)))
        .collect();
    let items: Vec<(Uuid, Uuid)> = record
        .joined
        .iter()
        .flat_map(|j| j.items.iter().map(|&id| (id, j.from)))
        .collect();
    carried.plays = repoint(&mut tx, "play_events", &back, &plays).await?.len();
    carried.list_items = repoint(&mut tx, "list_items", &back, &items).await?.len();
    // What a room queued since stays on an episode that two were joined to.
    repoint(&mut tx, "room_items", &back, &[]).await?;

    let mut new_edits = old_edits.clone();
    for (source, _) in &back {
        new_edits.remove(source);
    }
    for (source, target) in &back {
        new_edits.remove(target);
        if let Some(values) = old_edits.get(source) {
            new_edits.insert(*target, values.clone());
        }
    }
    for join in &record.joined {
        for key in &join.edits {
            if let Some(value) = new_edits
                .get_mut(&join.to)
                .and_then(|values| values.remove(key))
            {
                new_edits
                    .entry(join.from)
                    .or_default()
                    .insert(key.clone(), value);
            }
        }
    }
    carried.edits = write_edits(&mut tx, &touched, &new_edits).await?;
    tx.commit().await?;
    Ok(Outcome {
        files: record
            .files
            .into_iter()
            .map(|file| Moved {
                file_id: file.file,
                from: file.to,
                to: file.from,
            })
            .collect(),
        carried,
    })
}

/// Record that the numbers of the files of this season are right. The rows go
/// when a file's content changes, and a new file has none.
pub async fn keep(conn: &mut PgConnection, season: &Season) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "INSERT INTO file_details(file_id,key,ordinal,value)
         SELECT DISTINCT f.id,'numbering_kept',0,$1::text FROM entities e
         JOIN entity_files ef ON ef.entity_id=e.id
         JOIN library_files f ON f.id=ef.file_id AND f.class='primary' AND f.status<>'missing'
         WHERE e.parent_id=$1 AND e.kind='episode'
         ON CONFLICT(file_id,key,ordinal) DO UPDATE SET value=excluded.value",
    )
    .bind(season.id)
    .execute(conn)
    .await?
    .rows_affected())
}
