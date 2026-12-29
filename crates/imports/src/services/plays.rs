//! What an account watched and listened to in Plex, brought over once by hand.
//! It only reads Plex. A preview runs the whole import and takes it back, so
//! its numbers are those of the import.
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, LazyLock, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{
    Stop, connect,
    links::{self, Choice, Filter, Rows, lock_account},
    matching::{self, Match},
    merge::{Item, State},
    plex::{Entry, Server, Watched},
};

const KEPT: Duration = Duration::from_secs(24 * 60 * 60);
/// More rows with a state than any person leaves behind.
const MAX_TITLES: usize = 100_000;
const MAX_HISTORY: usize = 200_000;
const DEVICE: &str = "Plex";

#[derive(Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "PlayImportState")]
pub enum JobState {
    Waiting,
    Reading,
    Ready,
    Importing,
    Done,
    Failed,
}

#[derive(
    Serialize, Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug,
)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "PlayImportKind")]
pub enum Kind {
    Movie,
    Episode,
    Track,
}

impl Kind {
    fn of(name: &str) -> Self {
        match name {
            "episode" => Self::Episode,
            "track" => Self::Track,
            _ => Self::Movie,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Episode => "episode",
            Self::Track => "track",
        }
    }
}

#[derive(Serialize, JsonSchema, Clone, Copy, Default, PartialEq, Eq, Debug, sqlx::FromRow)]
#[schemars(rename = "PlayImportNumbers")]
pub struct Numbers {
    pub found: i32,
    pub unsure: i32,
    pub missing: i32,
    pub left_out: i32,
    /// Titles that become watched.
    pub watched: i32,
    /// Titles that get a resume point.
    pub resume: i32,
    /// Plays with a date that enter the history.
    pub plays_dated: i32,
    /// Plays that raise a count only.
    pub plays_only_counted: i32,
    /// Titles that change nothing.
    pub already_here: i32,
    /// Titles whose mark or resume point here is newer and stays.
    pub newer_here: i32,
}

#[derive(Serialize, JsonSchema, Clone, Debug)]
#[schemars(rename = "PlayImportKindNumbers")]
pub struct KindNumbers {
    pub kind: Kind,
    #[serde(flatten)]
    pub numbers: Numbers,
}

#[derive(Serialize, JsonSchema, Clone)]
#[schemars(rename = "PlayImport")]
pub struct View {
    pub id: Uuid,
    state: JobState,
    /// Titles read so far, and how many there are.
    done: usize,
    total: Option<usize>,
    error_code: Option<&'static str>,
    /// Whether Plex gave the dated history of this user.
    history: bool,
    kinds: Vec<KindNumbers>,
}

#[derive(Serialize, JsonSchema, Clone)]
#[schemars(rename = "LastPlayImport")]
pub struct Last {
    at: DateTime<Utc>,
    kinds: Vec<KindNumbers>,
    undo: bool,
    undone_at: Option<DateTime<Utc>>,
}

#[derive(Serialize, JsonSchema, Default)]
#[schemars(rename = "PlayImportUndone")]
pub struct Undone {
    /// Plays taken out of the history.
    plays: i64,
    /// Titles that are again as before the first import.
    marks: i64,
    /// Titles changed here since, which keep their state.
    changed_since: i64,
}

/// What one title of the server says.
#[derive(Clone, Copy, Default)]
struct There {
    count: i32,
    offset_ms: i64,
    last: Option<DateTime<Utc>>,
}

#[derive(Default, Clone)]
struct Read {
    items: Vec<Item>,
    matches: Vec<Match>,
    there: Vec<There>,
    /// The times of the dated plays of each title.
    plays: Vec<Vec<DateTime<Utc>>>,
    /// Names of the unmatched may be shown.
    named: bool,
}

struct Job {
    account: Uuid,
    connection: Uuid,
    view: View,
    made: Instant,
    stop: Arc<AtomicBool>,
    read: Arc<Read>,
}

static JOBS: LazyLock<Mutex<HashMap<Uuid, Job>>> = LazyLock::new(Default::default);

fn jobs() -> MutexGuard<'static, HashMap<Uuid, Job>> {
    let mut jobs = JOBS.lock().unwrap_or_else(|error| error.into_inner());
    jobs.retain(|_, job| busy(job.view.state) || job.made.elapsed() < KEPT);
    jobs
}

fn busy(state: JobState) -> bool {
    matches!(
        state,
        JobState::Waiting | JobState::Reading | JobState::Importing
    )
}

/// Another account's preview is not found.
fn own(jobs: &mut HashMap<Uuid, Job>, account: Uuid, id: Uuid) -> Result<&mut Job, Stop> {
    jobs.get_mut(&id)
        .filter(|job| job.account == account)
        .ok_or(Stop("not_found"))
}

fn change(id: Uuid, apply: impl FnOnce(&mut Job)) {
    if let Some(job) = jobs().get_mut(&id) {
        apply(job);
    }
}

pub fn view(account: Uuid, id: Uuid) -> Result<View, Stop> {
    Ok(own(&mut jobs(), account, id)?.view.clone())
}

/// The preview of an account, so that a page that was left finds it again.
pub fn latest(account: Uuid) -> Option<View> {
    jobs()
        .values()
        .find(|job| job.account == account)
        .map(|job| job.view.clone())
}

pub fn stop(account: Uuid, id: Uuid) -> Result<View, Stop> {
    let mut jobs = jobs();
    let job = own(&mut jobs, account, id)?;
    job.stop.store(true, Ordering::Relaxed);
    Ok(job.view.clone())
}

pub fn forget(account: Uuid) {
    jobs().retain(|_, job| {
        let other = job.account != account;
        if !other {
            job.stop.store(true, Ordering::Relaxed);
        }
        other
    });
}

async fn connection(pool: &PgPool, account: Uuid) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM service_connections WHERE account_id=$1 AND service='plex'",
    )
    .bind(account)
    .fetch_optional(pool)
    .await?
    .ok_or(Stop("not_connected"))?)
}

/// Read what the user of the connection watched and listened to. One preview
/// per account: a new one replaces the old.
pub async fn start(pool: &PgPool, account: Uuid) -> anyhow::Result<View> {
    let connection = connection(pool, account).await?;
    let id = Uuid::new_v4();
    let stop = Arc::new(AtomicBool::new(false));
    let view = View {
        id,
        state: JobState::Waiting,
        done: 0,
        total: None,
        error_code: None,
        history: false,
        kinds: Vec::new(),
    };
    {
        let mut jobs = jobs();
        if jobs
            .values()
            .any(|job| job.account == account && busy(job.view.state))
        {
            return Err(Stop("busy").into());
        }
        jobs.retain(|_, job| job.account != account);
        jobs.insert(
            id,
            Job {
                account,
                connection,
                view: view.clone(),
                made: Instant::now(),
                stop: stop.clone(),
                read: Arc::default(),
            },
        );
    }
    let pool = pool.clone();
    tokio::spawn(async move {
        if let Err(error) = read(&pool, account, id, &stop).await {
            let code = if stop.load(Ordering::Relaxed) {
                "stopped"
            } else {
                error.downcast_ref::<Stop>().map_or_else(
                    || {
                        // The error of a database can quote a title or a path.
                        tracing::warn!(target: "heya::services::plays", "a preview of plays failed");
                        "failed"
                    },
                    |stop| stop.0,
                )
            };
            change(id, |job| {
                job.view.state = JobState::Failed;
                job.view.error_code = Some(code);
            });
        }
    });
    Ok(view)
}

async fn read(pool: &PgPool, account: Uuid, id: Uuid, stop: &AtomicBool) -> anyhow::Result<()> {
    let opened = connect::open(pool, account).await?;
    let going = || match stop.load(Ordering::Relaxed) {
        true => Err(Stop("stopped")),
        false => Ok(()),
    };
    change(id, |job| job.view.state = JobState::Reading);
    let watched = titles(&opened.server, id, &going).await?;
    let user: Option<String> =
        sqlx::query_scalar("SELECT remote_user FROM service_connections WHERE id=$1")
            .bind(opened.id)
            .fetch_one(pool)
            .await?;
    let history = history(&opened.server, &watched, user.as_deref(), &going).await?;
    let entries: Vec<Entry> = watched.iter().map(|title| title.entry.clone()).collect();
    let roots = links::roots(pool, opened.server_id).await?;
    let (matches, seen) = matching::find(pool, account, &entries, &roots).await?;
    links::save_roots(pool, opened.server_id, &seen).await?;
    let named: bool =
        sqlx::query_scalar("SELECT a.max_age IS NULL AND NOT EXISTS (SELECT FROM libraries l WHERE l.removed_at IS NULL
             AND NOT EXISTS (SELECT FROM library_access g
                 WHERE g.library_id=l.id AND g.account_id=a.id))
         FROM accounts a WHERE a.id=$1")
            .bind(account)
            .fetch_one(pool)
            .await?;
    let read = Read {
        items: entries
            .into_iter()
            .zip(&matches)
            .map(|(entry, found)| Item::new(entry, found))
            .collect(),
        there: watched
            .iter()
            .map(|title| There {
                count: title.view_count,
                offset_ms: title.offset_ms,
                last: title.viewed_at,
            })
            .collect(),
        plays: watched
            .iter()
            .map(|title| {
                history
                    .as_ref()
                    .and_then(|history| history.get(&title.entry.item))
                    .cloned()
                    .unwrap_or_default()
            })
            .collect(),
        matches,
        named,
    };
    going()?;
    let kinds = trial(pool, account, &read).await?;
    change(id, |job| {
        job.view.history = history.is_some();
        job.view.kinds = kinds;
        job.view.state = JobState::Ready;
        job.read = Arc::new(read);
        job.made = Instant::now();
    });
    connect::note(pool, opened.id, None).await?;
    Ok(())
}

/// Every title of the server that carries a state of this user.
async fn titles(
    server: &Server,
    id: Uuid,
    going: &(dyn Fn() -> Result<(), Stop> + Send + Sync),
) -> Result<Vec<Watched>, Stop> {
    let mut titles: Vec<Watched> = Vec::new();
    let mut places = HashMap::new();
    let mut total = 0;
    let mut done = 0;
    for (section, kind) in server.sections().await? {
        // A song gets no resume point, so its offset is not asked for.
        let filters: &[&str] = match kind {
            "track" => &["viewCount"],
            _ => &["viewCount", "viewOffset"],
        };
        for filter in filters {
            let mut offset = 0;
            loop {
                going()?;
                let (of, page) = server.watched(&section, kind, filter, offset).await?;
                if offset == 0 {
                    total += of;
                    if total > MAX_TITLES {
                        return Err(Stop("too_long"));
                    }
                }
                offset += page.len();
                done += page.len();
                let empty = page.is_empty();
                for title in page {
                    // Both filters give a title that was begun again.
                    if places
                        .insert(title.entry.item.clone(), titles.len())
                        .is_none()
                    {
                        titles.push(title);
                    }
                }
                change(id, |job| {
                    job.view.done = done;
                    job.view.total = Some(total);
                });
                if offset >= of {
                    break;
                }
                if empty {
                    return Err(Stop("incomplete"));
                }
            }
        }
    }
    Ok(titles)
}

/// The dated plays of this user per title, or nothing where Plex does not show
/// that the history it gives is this user's: the newest row of a title must be
/// the time that the title itself was last viewed by the user.
async fn history(
    server: &Server,
    titles: &[Watched],
    user: Option<&str>,
    going: &(dyn Fn() -> Result<(), Stop> + Send + Sync),
) -> Result<Option<HashMap<String, Vec<DateTime<Utc>>>>, Stop> {
    let last: HashMap<&str, DateTime<Utc>> = titles
        .iter()
        .filter_map(|title| Some((title.entry.item.as_str(), title.viewed_at?)))
        .collect();
    // The owner of a server is 1 in its history, others their plex.tv ID.
    'account: for account in ["1"].into_iter().chain(user.filter(|user| *user != "1")) {
        let mut plays: HashMap<String, Vec<DateTime<Utc>>> = HashMap::new();
        let mut proven = false;
        let mut offset = 0;
        loop {
            going()?;
            let Some((total, rows)) = server.history(account, offset).await? else {
                continue 'account;
            };
            if total > MAX_HISTORY {
                return Err(Stop("too_long"));
            }
            let size = rows.len();
            offset += size.max(1);
            // Newest first, so the first row of a title is its last view.
            for (item, at) in rows {
                if !plays.contains_key(&item)
                    && let Some(&viewed) = last.get(item.as_str())
                {
                    if at == viewed {
                        proven = true;
                    } else if !proven {
                        continue 'account;
                    }
                }
                plays.entry(item).or_default().push(at);
            }
            if size == 0 || offset >= total {
                break;
            }
        }
        if proven {
            return Ok(Some(plays));
        }
    }
    Ok(None)
}

/// The numbers of an import of all kinds. It writes and locks nothing, so that
/// places are saved while it runs.
async fn trial(pool: &PgPool, account: Uuid, read: &Read) -> anyhow::Result<Vec<KindNumbers>> {
    let kinds = [Kind::Movie, Kind::Episode, Kind::Track];
    let mut conn = pool.acquire().await?;
    Ok(plan(&mut conn, account, read, &kinds, false).await?.numbers)
}

/// One title here, from all entries that were matched to it.
struct Here {
    kind: Kind,
    count: i32,
    offset_ms: i64,
    last: Option<DateTime<Utc>>,
    plays: Vec<DateTime<Utc>>,
    duration_ms: Option<i64>,
}

#[derive(sqlx::FromRow, Clone)]
struct Progress {
    entity_id: Uuid,
    position: i64,
    position_unit: String,
    finished: bool,
    play_count: i32,
    last_played_at: Option<DateTime<Utc>>,
    updated_at: DateTime<Utc>,
}

/// What an import of these kinds would do.
struct Plan {
    numbers: Vec<KindNumbers>,
    /// The dated plays to add: title, start and length.
    plays: Vec<(Uuid, DateTime<Utc>, i64)>,
    /// The titles that change: the state here now, and the one after.
    changes: Vec<(Option<Progress>, Progress)>,
}

/// Read what an import of the matched titles of these kinds would do. Nothing
/// becomes less watched and no resume point goes back. An import asks for the
/// rows to be locked until it has written.
async fn plan(
    tx: &mut PgConnection,
    account: Uuid,
    read: &Read,
    kinds: &[Kind],
    lock: bool,
) -> anyhow::Result<Plan> {
    let mut numbers: BTreeMap<Kind, Numbers> = BTreeMap::new();
    let mut here: BTreeMap<Uuid, Here> = BTreeMap::new();
    for (at, item) in read.items.iter().enumerate() {
        let kind = Kind::of(item.entry.kind);
        if !kinds.contains(&kind) {
            continue;
        }
        let count = numbers.entry(kind).or_default();
        match item.state {
            State::Found => count.found += 1,
            State::Unsure => count.unsure += 1,
            State::LeftOut => count.left_out += 1,
            _ => count.missing += 1,
        }
        let Some(entity) = item.entity.filter(|_| item.state == State::Found) else {
            continue;
        };
        let there = read.there[at];
        let title = here.entry(entity).or_insert_with(|| Here {
            kind,
            count: 0,
            offset_ms: 0,
            last: None,
            plays: Vec::new(),
            duration_ms: item.entry.duration_ms,
        });
        title.count = title.count.max(there.count);
        if there.last >= title.last {
            title.last = there.last;
            title.offset_ms = there.offset_ms;
        }
        title.plays.extend(&read.plays[at]);
    }
    let ids: Vec<Uuid> = here.keys().copied().collect();
    let states = format!(
        "SELECT entity_id,position,position_unit,finished,play_count,last_played_at,updated_at
         FROM account_items WHERE position_unit IS NOT NULL AND account_id=$1 AND entity_id=ANY($2){}",
        if lock { " FOR UPDATE" } else { "" }
    );
    let before: HashMap<Uuid, Progress> =
        sqlx::query_as::<_, Progress>(sqlx::AssertSqlSafe(states))
            .bind(account)
            .bind(&ids)
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .map(|row| (row.entity_id, row))
            .collect();

    // The dated plays. A play of the title within its length of one here,
    // whatever brought it, is that play.
    let (mut entity, mut at, mut length) = (Vec::new(), Vec::new(), Vec::new());
    for (&id, title) in &mut here {
        title.plays.sort();
        title.plays.dedup();
        for &time in &title.plays {
            entity.push(id);
            at.push(time);
            length.push(title.duration_ms);
        }
    }
    let plays: Vec<(Uuid, DateTime<Utc>, i64)> = sqlx::query_as(
        "WITH input AS (
            SELECT i.song,i.at,coalesce(e.duration_ms,i.length,240000) AS length
            FROM unnest($2::uuid[],$3::timestamptz[],$4::bigint[]) i(song,at,length)
            JOIN entities e ON e.id=i.song
         ), apart AS (
            -- Two rows of Plex within one length are one play as well.
            SELECT *,at-lag(at) OVER (PARTITION BY song ORDER BY at) AS since FROM input
         )
         SELECT song,at,length FROM apart i
         WHERE (since IS NULL OR since>(length+60000)*interval '1 millisecond')
           AND NOT EXISTS (SELECT FROM play_events p WHERE p.account_id=$1 AND p.entity_id=i.song
               AND p.started_at BETWEEN i.at-(i.length+60000)*interval '1 millisecond'
                   AND i.at+(i.length+60000)*interval '1 millisecond')",
    )
    .bind(account)
    .bind(entity)
    .bind(at)
    .bind(length)
    .fetch_all(&mut *tx)
    .await?;
    let mut dated: HashMap<Uuid, i32> = HashMap::new();
    for (id, ..) in &plays {
        *dated.entry(*id).or_default() += 1;
    }

    let mut changes = Vec::new();
    for (&id, title) in &here {
        let count = numbers.entry(title.kind).or_default();
        let old = before.get(&id);
        let plays = dated.get(&id).copied().unwrap_or(0);
        let newer = old.is_some_and(|old| title.last.is_some_and(|last| old.updated_at > last));
        let mut new = old.cloned().unwrap_or_else(|| Progress {
            entity_id: id,
            position: 0,
            position_unit: "ms".into(),
            finished: false,
            play_count: 0,
            last_played_at: None,
            updated_at: title.last.unwrap_or_else(Utc::now),
        });
        let counted = new.play_count.saturating_add(plays);
        new.play_count = counted.max(title.count);
        new.last_played_at = new.last_played_at.max(title.last);
        let (mut marked, mut resumed, mut held) = (false, false, false);
        if title.count > 0 && !new.finished {
            if newer {
                held = true;
            } else {
                new.finished = true;
                new.position = 0;
                new.position_unit = "ms".into();
                marked = true;
            }
        }
        // A title begun again is watched and still has a point to go on from.
        if title.kind != Kind::Track && title.offset_ms > 0 {
            let further = new.position_unit != "ms" || title.offset_ms > new.position;
            if newer {
                held |= further;
            } else if further && (!old.is_some_and(|old| old.finished)) {
                new.position = title.offset_ms;
                new.position_unit = "ms".into();
                resumed = true;
            }
        }
        if marked || resumed {
            new.updated_at = new.updated_at.max(title.last.unwrap_or(new.updated_at));
        }
        count.newer_here += i32::from(held);
        count.watched += i32::from(marked);
        count.resume += i32::from(resumed);
        count.plays_dated += plays;
        count.plays_only_counted += new.play_count - counted;
        let same = old.is_some_and(|old| {
            old.finished == new.finished
                && old.position == new.position
                && old.play_count == new.play_count
                && old.last_played_at == new.last_played_at
        });
        let nothing = old.is_none() && !marked && !resumed && new.play_count == 0;
        if same || nothing {
            count.already_here += i32::from(!held);
            continue;
        }
        changes.push((old.cloned(), new));
    }
    Ok(Plan {
        numbers: numbers
            .into_iter()
            .map(|(kind, numbers)| KindNumbers { kind, numbers })
            .collect(),
        plays,
        changes,
    })
}

/// Rows written with one statement.
const BATCH: usize = 2_000;

/// Write what a plan says, inside the transaction that made it.
async fn write(tx: &mut PgConnection, account: Uuid, plan: &Plan) -> anyhow::Result<()> {
    for batch in plan.plays.chunks(BATCH) {
        sqlx::query(
            "INSERT INTO play_events(account_id,entity_id,started_at,last_at,played_ms,
                 last_position_ms,completed,device_name,source,scrobbled_at,lastfm_sent_at)
             SELECT $1,song,at,at+length*interval '1 millisecond',length,length,true,$5,'plex',
                 clock_timestamp(),clock_timestamp()
             FROM unnest($2::uuid[],$3::timestamptz[],$4::bigint[]) i(song,at,length)",
        )
        .bind(account)
        .bind(batch.iter().map(|play| play.0).collect::<Vec<_>>())
        .bind(batch.iter().map(|play| play.1).collect::<Vec<_>>())
        .bind(batch.iter().map(|play| play.2).collect::<Vec<_>>())
        .bind(DEVICE)
        .execute(&mut *tx)
        .await?;
    }
    for batch in plan.changes.chunks(BATCH) {
        let ids: Vec<Uuid> = batch.iter().map(|(_, new)| new.entity_id).collect();
        let position: Vec<i64> = batch.iter().map(|(_, new)| new.position).collect();
        let unit: Vec<&str> = batch
            .iter()
            .map(|(_, n)| n.position_unit.as_str())
            .collect();
        let finished: Vec<bool> = batch.iter().map(|(_, new)| new.finished).collect();
        let count: Vec<i32> = batch.iter().map(|(_, new)| new.play_count).collect();
        let last: Vec<_> = batch.iter().map(|(_, new)| new.last_played_at).collect();
        let updated: Vec<_> = batch.iter().map(|(_, new)| new.updated_at).collect();
        let old = || batch.iter().map(|(old, _)| old.as_ref());
        // The state before the first import stays, unless the person changed
        // the title since the last one: then this is the state to go back to.
        sqlx::query(
            "INSERT INTO play_import_items AS i(account_id,entity_id,had_row,before_position,
                before_unit,before_finished,before_count,before_last,before_updated,
                after_position,after_unit,after_finished,after_count,after_last)
             SELECT $1,* FROM unnest($2::uuid[],$3::boolean[],$4::bigint[],$5::text[],
                $6::boolean[],$7::integer[],$8::timestamptz[],$9::timestamptz[],$10::bigint[],
                $11::text[],$12::boolean[],$13::integer[],$14::timestamptz[])
             ON CONFLICT(account_id,entity_id) DO UPDATE SET
                (had_row,before_position,before_unit,before_finished,before_count,before_last,
                    before_updated)=(SELECT
                    CASE WHEN kept THEN i.had_row ELSE excluded.had_row END,
                    CASE WHEN kept THEN i.before_position ELSE excluded.before_position END,
                    CASE WHEN kept THEN i.before_unit ELSE excluded.before_unit END,
                    CASE WHEN kept THEN i.before_finished ELSE excluded.before_finished END,
                    CASE WHEN kept THEN i.before_count ELSE excluded.before_count END,
                    CASE WHEN kept THEN i.before_last ELSE excluded.before_last END,
                    CASE WHEN kept THEN i.before_updated ELSE excluded.before_updated END
                    FROM (SELECT excluded.had_row AND excluded.before_position=i.after_position
                        AND excluded.before_unit=i.after_unit
                        AND excluded.before_finished=i.after_finished
                        AND excluded.before_count=i.after_count AS kept) k),
                after_position=excluded.after_position,after_unit=excluded.after_unit,
                after_finished=excluded.after_finished,after_count=excluded.after_count,
                after_last=excluded.after_last",
        )
        .bind(account)
        .bind(&ids)
        .bind(old().map(|old| old.is_some()).collect::<Vec<_>>())
        .bind(
            old()
                .map(|old| old.map(|old| old.position))
                .collect::<Vec<_>>(),
        )
        .bind(
            old()
                .map(|old| old.map(|old| old.position_unit.as_str()))
                .collect::<Vec<_>>(),
        )
        .bind(
            old()
                .map(|old| old.map(|old| old.finished))
                .collect::<Vec<_>>(),
        )
        .bind(
            old()
                .map(|old| old.map(|old| old.play_count))
                .collect::<Vec<_>>(),
        )
        .bind(
            old()
                .map(|old| old.and_then(|old| old.last_played_at))
                .collect::<Vec<_>>(),
        )
        .bind(
            old()
                .map(|old| old.map(|old| old.updated_at))
                .collect::<Vec<_>>(),
        )
        .bind(&position)
        .bind(&unit)
        .bind(&finished)
        .bind(&count)
        .bind(&last)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO account_items(account_id,entity_id,position,position_unit,finished,
                play_count,last_played_at,updated_at,shelf_changed_at)
             SELECT $1,id,position,unit,finished,count,last,updated,updated
             FROM unnest($2::uuid[],$3::bigint[],$4::text[],$5::boolean[],$6::integer[],
                $7::timestamptz[],$8::timestamptz[]) i(id,position,unit,finished,count,last,updated)
             ON CONFLICT(account_id,entity_id) DO UPDATE SET position=excluded.position,
                position_unit=excluded.position_unit,finished=excluded.finished,
                play_count=excluded.play_count,last_played_at=excluded.last_played_at,
                updated_at=excluded.updated_at,
                shelf_changed_at=CASE WHEN account_items.updated_at=excluded.updated_at
                    THEN account_items.shelf_changed_at ELSE excluded.shelf_changed_at END",
        )
        .bind(account)
        .bind(&ids)
        .bind(&position)
        .bind(&unit)
        .bind(&finished)
        .bind(&count)
        .bind(&last)
        .bind(&updated)
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

/// Import the ticked kinds of a preview.
pub async fn import(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    kinds: Vec<Kind>,
) -> anyhow::Result<View> {
    if kinds.is_empty() || kinds.len() > 3 {
        return Err(Stop("invalid_input").into());
    }
    let connection = connection(pool, account).await?;
    let (read, view) = {
        let mut jobs = jobs();
        let job = own(&mut jobs, account, id).map_err(|_| Stop("preview_gone"))?;
        if job.view.state != JobState::Ready || job.connection != connection {
            return Err(Stop("preview_gone").into());
        }
        job.view.state = JobState::Importing;
        (job.read.clone(), job.view.clone())
    };
    let pool = pool.clone();
    tokio::spawn(async move {
        let outcome = keep(&pool, account, &read, &kinds).await;
        change(id, |job| match outcome {
            Ok(kinds) => {
                job.view.kinds = kinds;
                job.view.state = JobState::Done;
                job.made = Instant::now();
            }
            Err(_) => {
                tracing::warn!(target: "heya::services::plays", "an import of plays failed");
                job.view.state = JobState::Failed;
                job.view.error_code = Some("failed");
            }
        });
    });
    Ok(view)
}

async fn keep(
    pool: &PgPool,
    account: Uuid,
    read: &Read,
    kinds: &[Kind],
) -> anyhow::Result<Vec<KindNumbers>> {
    let mut tx = pool.begin().await?;
    lock_account(&mut tx, account).await?;
    let planned = plan(&mut tx, account, read, kinds, true).await?;
    write(&mut tx, account, &planned).await?;
    let numbers = planned.numbers;
    sqlx::query(
        "INSERT INTO play_imports(account_id,at) VALUES($1,clock_timestamp())
         ON CONFLICT(account_id) DO UPDATE SET at=excluded.at,undone_at=NULL",
    )
    .bind(account)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM play_import_kinds WHERE account_id=$1")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    for row in &numbers {
        let n = row.numbers;
        sqlx::query("INSERT INTO play_import_kinds VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)")
            .bind(account)
            .bind(row.kind.name())
            .bind(n.found)
            .bind(n.unsure)
            .bind(n.missing)
            .bind(n.left_out)
            .bind(n.watched)
            .bind(n.resume)
            .bind(n.plays_dated)
            .bind(n.plays_only_counted)
            .bind(n.already_here)
            .bind(n.newer_here)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(numbers)
}

/// The entries of a preview that are unsure or missing. An account that may not
/// see every title gets their numbers only, so that no closed title is named.
pub async fn rows(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    filter: Filter,
    offset: usize,
    limit: usize,
) -> anyhow::Result<Rows> {
    let (total, page) = {
        let mut jobs = jobs();
        let read = own(&mut jobs, account, id)?.read.clone();
        let rows: Vec<usize> = (0..read.items.len())
            .filter(|&at| read.named && filter.takes(read.items[at].state))
            .collect();
        let page: Vec<(usize, Item, Vec<Uuid>)> = rows
            .iter()
            .skip(offset)
            .take(limit)
            .map(|&at| {
                let candidates = match (&read.matches[at], read.items[at].state) {
                    (Match::Unsure(ids), State::Unsure) => ids.clone(),
                    _ => Vec::new(),
                };
                (at, read.items[at].clone(), candidates)
            })
            .collect();
        (rows.len(), page)
    };
    Ok(Rows {
        total,
        offset,
        items: links::rows(pool, account, &page).await?,
    })
}

/// Choose the title of one entry, or leave it out. The numbers follow.
pub async fn choose(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    position: usize,
    choice: Choice,
) -> anyhow::Result<View> {
    let (read, mut item) = {
        let mut jobs = jobs();
        let job = own(&mut jobs, account, id)?;
        if job.view.state != JobState::Ready {
            return Err(Stop("busy").into());
        }
        let item = job.read.items.get(position).ok_or(Stop("not_found"))?;
        (job.read.clone(), item.clone())
    };
    links::choose(pool, account, &mut item, &read.matches[position], choice).await?;
    let read = {
        let mut jobs = jobs();
        let job = own(&mut jobs, account, id)?;
        let held = Arc::make_mut(&mut job.read);
        *held.items.get_mut(position).ok_or(Stop("not_found"))? = item;
        job.read.clone()
    };
    let kinds = trial(pool, account, &read).await?;
    change(id, |job| job.view.kinds = kinds);
    Ok(view(account, id)?)
}

/// The last import of an account, for its Plex page.
pub async fn last(pool: &PgPool, account: Uuid) -> anyhow::Result<Option<Last>> {
    let Some((at, undone_at)) = sqlx::query_as::<_, (DateTime<Utc>, Option<DateTime<Utc>>)>(
        "SELECT at,undone_at FROM play_imports WHERE account_id=$1",
    )
    .bind(account)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    #[derive(sqlx::FromRow)]
    struct Stored {
        kind: String,
        #[sqlx(flatten)]
        numbers: Numbers,
    }
    let rows: Vec<Stored> = sqlx::query_as(
        "SELECT kind,found,unsure,missing,left_out,watched,resume,plays_dated,
            plays_only_counted,already_here,newer_here
         FROM play_import_kinds WHERE account_id=$1",
    )
    .bind(account)
    .fetch_all(pool)
    .await?;
    let mut kinds: Vec<KindNumbers> = rows
        .into_iter()
        .map(|row| KindNumbers {
            kind: Kind::of(&row.kind),
            numbers: row.numbers,
        })
        .collect();
    kinds.sort_by_key(|row| row.kind);
    Ok(Some(Last {
        at,
        kinds,
        undo: undone_at.is_none(),
        undone_at,
    }))
}

/// Take back everything that imports brought and that is still as they left it.
pub async fn undo(pool: &PgPool, account: Uuid) -> anyhow::Result<Undone> {
    let mut tx = pool.begin().await?;
    lock_account(&mut tx, account).await?;
    let plays = sqlx::query(
        "DELETE FROM play_events WHERE account_id=$1 AND source='plex' AND playback_id IS NULL",
    )
    .bind(account)
    .execute(&mut *tx)
    .await?
    .rows_affected() as i64;
    let all: i64 = sqlx::query_scalar("SELECT count(*) FROM play_import_items WHERE account_id=$1")
        .bind(account)
        .fetch_one(&mut *tx)
        .await?;
    const UNCHANGED: &str = "i.account_id=$1 AND p.account_id=$1 AND p.entity_id=i.entity_id
        AND p.position=i.after_position AND p.position_unit=i.after_unit
        AND p.finished=i.after_finished AND p.play_count=i.after_count";
    let removed: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "WITH cleared AS (
            UPDATE account_items p SET position_unit=NULL FROM play_import_items i
            WHERE p.position_unit IS NOT NULL AND NOT i.had_row AND p.shift_ms IS NOT NULL AND {UNCHANGED} RETURNING 1
         ), removed AS (
            DELETE FROM account_items p USING play_import_items i
            WHERE p.position_unit IS NOT NULL AND NOT i.had_row AND p.shift_ms IS NULL AND {UNCHANGED} RETURNING 1
         ) SELECT (SELECT count(*) FROM cleared)+(SELECT count(*) FROM removed)"
    )))
    .bind(account)
    .fetch_one(&mut *tx)
    .await?;
    let restored = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE account_items p SET position=i.before_position,position_unit=i.before_unit,
            finished=i.before_finished,play_count=i.before_count,last_played_at=i.before_last,
            updated_at=i.before_updated,shelf_changed_at=now()
         FROM play_import_items i WHERE p.position_unit IS NOT NULL AND i.had_row AND {UNCHANGED}"
    )))
    .bind(account)
    .execute(&mut *tx)
    .await?
    .rows_affected() as i64;
    sqlx::query("DELETE FROM play_import_items WHERE account_id=$1")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE play_imports SET undone_at=clock_timestamp() WHERE account_id=$1")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Undone {
        plays,
        marks: removed + restored,
        changed_since: all - removed - restored,
    })
}
