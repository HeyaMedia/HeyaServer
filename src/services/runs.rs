//! Runs over several lists of one service: a preview, or an import. The rows
//! to choose from are kept in memory. The last run of an account also has a row
//! in `account_imports`, so that a restart goes on with an import where it
//! stood, and says of a preview that it was interrupted.
use std::{
    collections::HashMap,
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
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::scrobble::history::runs as rows;

use super::{
    Stop, connect, files,
    links::{self, Choice, Consent, Filter, Row, Rows, Target},
    matching::{self, Match},
    merge::{Item, State},
    plex::Playlist,
};

/// The rows of all previews of one account.
const MAX_ROWS: usize = 50_000;
const KEPT: Duration = Duration::from_secs(60 * 60);
pub(crate) const MAX_LISTS: usize = 200;
/// The name of the rows.
const SOURCE: &str = "plex_lists";

#[derive(Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ImportRunState")]
pub(crate) enum RunState {
    Running,
    Done,
    Stopped,
    Failed,
}

#[derive(Serialize, Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ImportListState")]
pub(crate) enum ListState {
    Waiting,
    Reading,
    Matching,
    Done,
    Stopped,
    Failed,
}

#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug)]
#[schemars(rename = "ImportRunList")]
pub(crate) struct Progress {
    remote_id: String,
    name: String,
    state: ListState,
    read: usize,
    of: Option<usize>,
    found: usize,
    unsure: usize,
    missing: usize,
    left_out: usize,
    /// Entries that a file names by a number only. They cannot be imported.
    #[serde(default)]
    unnamed: usize,
    list_id: Option<Uuid>,
    #[serde(deserialize_with = "known")]
    error: Option<Code>,
}

/// An error a client knows. Named, so that serde does not take it as borrowed.
type Code = &'static str;

/// A stored error, as one of the codes a client knows.
fn known<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Option<&'static str>, D::Error> {
    const CODES: [&str; 8] = [
        "empty",
        "remote_changed",
        "not_found",
        "too_long",
        "preview_full",
        "not_connected",
        "invalid_input",
        "failed",
    ];
    Ok(Option::<String>::deserialize(from)?.map(|error| {
        CODES
            .into_iter()
            .find(|code| *code == error)
            .unwrap_or("failed")
    }))
}

#[derive(Serialize, JsonSchema, Clone)]
#[schemars(rename = "ImportRun")]
pub(crate) struct View {
    pub(crate) id: Uuid,
    preview: bool,
    state: RunState,
    started_at: DateTime<Utc>,
    lists: Vec<Progress>,
}

/// One change of a run, as the event socket sends it.
#[derive(Serialize, Clone, Debug)]
pub(crate) struct Event {
    #[serde(skip)]
    pub(crate) account: Uuid,
    service: &'static str,
    run: Uuid,
    list: String,
    state: ListState,
    read: usize,
    of: Option<usize>,
    found: usize,
    unsure: usize,
    missing: usize,
}

static EVENTS: LazyLock<broadcast::Sender<Event>> = LazyLock::new(|| broadcast::channel(256).0);

pub(crate) fn events() -> broadcast::Receiver<Event> {
    EVENTS.subscribe()
}

#[derive(Serialize, Deserialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ImportWanted")]
pub(crate) struct Wanted {
    pub(crate) remote_id: String,
    /// Where an import puts the list. A list that is linked needs none.
    #[serde(default)]
    pub(crate) target: Option<Target>,
}

/// What a preview keeps of one list.
struct Kept {
    items: Vec<Item>,
    /// What the matching said, for a choice that is taken back.
    matches: Vec<Match>,
}

struct Run {
    account: Uuid,
    /// `plex`, or `file` for an uploaded file. That one has no row.
    service: &'static str,
    view: View,
    made: Instant,
    stop: Arc<AtomicBool>,
    kept: HashMap<String, Kept>,
}

static RUNS: LazyLock<Mutex<HashMap<Uuid, Run>>> = LazyLock::new(Default::default);

/// The runs, without those that are older than an hour.
fn runs() -> MutexGuard<'static, HashMap<Uuid, Run>> {
    let mut runs = RUNS.lock().unwrap_or_else(|error| error.into_inner());
    runs.retain(|_, run| run.view.state == RunState::Running || run.made.elapsed() < KEPT);
    runs
}

pub(crate) fn latest(account: Uuid) -> Option<View> {
    runs()
        .values()
        .filter(|run| run.account == account && run.service == connect::PLEX)
        .max_by_key(|run| run.made)
        .map(|run| run.view.clone())
}

/// Another account's run is not found.
fn own(runs: &mut HashMap<Uuid, Run>, account: Uuid, id: Uuid) -> Result<&mut Run, Stop> {
    runs.get_mut(&id)
        .filter(|run| run.account == account)
        .ok_or(Stop("not_found"))
}

pub(crate) fn view(account: Uuid, id: Uuid) -> Result<View, Stop> {
    Ok(own(&mut runs(), account, id)?.view.clone())
}

/// A stop by the person is kept in the row, and wins over a restart.
pub(crate) async fn stop(pool: &PgPool, account: Uuid, id: Uuid) -> anyhow::Result<View> {
    let view = {
        let mut runs = runs();
        let run = own(&mut runs, account, id)?;
        run.stop.store(true, Ordering::Relaxed);
        run.view.clone()
    };
    sqlx::query(
        "UPDATE account_imports SET state='stopped',place=NULL,updated_at=now()
         WHERE id=$1 AND account_id=$2 AND state='running'",
    )
    .bind(id)
    .bind(account)
    .execute(pool)
    .await?;
    Ok(view)
}

/// Stop and forget the runs of an account that disconnects.
pub(crate) async fn forget(pool: &PgPool, account: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE account_imports SET state='failed',error='not_connected',place=NULL,
             updated_at=now() WHERE account_id=$1 AND source=$2 AND state='running'",
    )
    .bind(account)
    .bind(SOURCE)
    .execute(pool)
    .await?;
    runs().retain(|_, run| {
        let other = run.account != account || run.service != connect::PLEX;
        if !other {
            run.stop.store(true, Ordering::Relaxed);
        }
        other
    });
    Ok(())
}

fn change(id: Uuid, list: usize, apply: impl FnOnce(&mut Progress)) {
    let mut runs = runs();
    let Some(run) = runs.get_mut(&id) else {
        return;
    };
    let (account, service) = (run.account, run.service);
    let Some(progress) = run.view.lists.get_mut(list) else {
        return;
    };
    apply(progress);
    let _ = EVENTS.send(Event {
        account,
        service,
        run: id,
        list: progress.remote_id.clone(),
        state: progress.state,
        read: progress.read,
        of: progress.of,
        found: progress.found,
        unsure: progress.unsure,
        missing: progress.missing,
    });
}

fn count(progress: &mut Progress, items: &[Item]) {
    let count = |state| items.iter().filter(|item| item.state == state).count();
    progress.found = count(State::Found);
    progress.unsure = count(State::Unsure);
    progress.missing = count(State::Missing);
    progress.left_out = count(State::LeftOut);
}

/// Keep the rows of one list. Older previews of the account make room.
fn keep(id: Uuid, remote_id: &str, kept: Kept) -> Result<(), Stop> {
    let mut runs = runs();
    let account = runs.get(&id).ok_or(Stop("stopped"))?.account;
    loop {
        let held: usize = runs
            .values()
            .filter(|run| run.account == account)
            .flat_map(|run| run.kept.values())
            .map(|kept| kept.items.len())
            .sum();
        if held + kept.items.len() <= MAX_ROWS {
            break;
        }
        let oldest = runs
            .iter()
            .filter(|(other, run)| run.account == account && **other != id)
            .min_by_key(|(_, run)| run.made)
            .map(|(other, _)| *other)
            .ok_or(Stop("preview_full"))?;
        runs.remove(&oldest);
    }
    if let Some(run) = runs.get_mut(&id) {
        run.kept.insert(remote_id.to_owned(), kept);
    }
    Ok(())
}

/// The choices of a preview, carried into its import.
#[derive(Serialize, Deserialize, Clone)]
struct Chosen {
    entries: Vec<(String, Option<String>)>,
    /// What was chosen by hand, and at which place.
    hand: Vec<(usize, Item)>,
}

/// What a row keeps of a run. No token, address or account name.
#[derive(Serialize, Deserialize)]
struct Saved {
    preview: bool,
    lists: Vec<Wanted>,
    /// By list, until the list is done.
    chosen: HashMap<String, Chosen>,
    /// The lists that are finished.
    done: Vec<Progress>,
}

fn identity(items: &[Item]) -> Vec<(String, Option<String>)> {
    items
        .iter()
        .map(|item| (item.entry.item.clone(), item.entry.entry.clone()))
        .collect()
}

pub(crate) async fn start(
    pool: &PgPool,
    account: Uuid,
    preview: bool,
    from_run: Option<Uuid>,
    lists: Vec<Wanted>,
) -> anyhow::Result<View> {
    if lists.is_empty()
        || lists.len() > MAX_LISTS
        || lists.iter().any(|list| {
            list.remote_id.is_empty()
                || list.remote_id.len() > 32
                || !list.remote_id.bytes().all(|b| b.is_ascii_digit())
        })
        || lists.iter().enumerate().any(|(at, list)| {
            lists[..at]
                .iter()
                .any(|other| other.remote_id == list.remote_id)
        })
    {
        return Err(Stop("invalid_input").into());
    }
    if connect::connection(pool, account).await?.is_none() {
        return Err(Stop("not_connected").into());
    }
    let stop = Arc::new(AtomicBool::new(false));
    let id = Uuid::new_v4();
    let (view, chosen) = {
        let mut runs = runs();
        if runs
            .values()
            .any(|run| run.account == account && run.view.state == RunState::Running)
        {
            return Err(Stop("busy").into());
        }
        let mut chosen = HashMap::new();
        if let Some(from) = from_run {
            let from = own(&mut runs, account, from)?;
            for (remote_id, kept) in &from.kept {
                chosen.insert(
                    remote_id.clone(),
                    Chosen {
                        entries: identity(&kept.items),
                        hand: kept
                            .items
                            .iter()
                            .enumerate()
                            .filter(|(_, item)| item.proof == Some(matching::Proof::Hand))
                            .map(|(at, item)| (at, item.clone()))
                            .collect(),
                    },
                );
            }
        }
        let view = View {
            id,
            preview,
            state: RunState::Running,
            started_at: Utc::now(),
            lists: lists.iter().map(|list| waiting(&list.remote_id)).collect(),
        };
        runs.insert(
            id,
            Run {
                account,
                service: connect::PLEX,
                view: view.clone(),
                made: Instant::now(),
                stop: stop.clone(),
                kept: HashMap::new(),
            },
        );
        (view, chosen)
    };
    let saved = Saved {
        preview,
        lists,
        chosen,
        done: Vec::new(),
    };
    let held = match claim(pool, account, id, &saved).await {
        Ok(Some(held)) => held,
        outcome => {
            runs().remove(&id);
            outcome?;
            return Err(Stop("busy").into());
        }
    };
    spawn(pool.clone(), account, id, saved, stop, held);
    Ok(view)
}

fn waiting(remote_id: &str) -> Progress {
    Progress {
        remote_id: remote_id.to_owned(),
        name: String::new(),
        state: ListState::Waiting,
        read: 0,
        of: None,
        found: 0,
        unsure: 0,
        missing: 0,
        left_out: 0,
        unnamed: 0,
        list_id: None,
        error: None,
    }
}

/// Put the run in the account's row and lock it. `None` while another process
/// runs one.
async fn claim(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    saved: &Saved,
) -> anyhow::Result<Option<PgConnection>> {
    let Some(held) = rows::lock(pool, id).await? else {
        return Ok(None);
    };
    // The place goes as text: `Json` is sent as jsonb, which refuses a NUL.
    let written = sqlx::query(
        "INSERT INTO account_imports AS a(account_id,source,id,place) VALUES($1,$2,$3,$4::json)
         ON CONFLICT(account_id,source) DO UPDATE SET id=excluded.id,state='running',
             error=NULL,place=excluded.place,counts='{}',starts=0,started_at=now(),updated_at=now()
         WHERE a.state<>'running'",
    )
    .bind(account)
    .bind(SOURCE)
    .bind(id)
    .bind(serde_json::to_string(saved)?)
    .execute(pool)
    .await?;
    Ok((written.rows_affected() == 1).then_some(held))
}

/// Keep the place. A list that is finished is progress. False when the row is
/// no longer this run's: stopped, or unlinked.
async fn save(pool: &PgPool, id: Uuid, saved: &Saved) -> anyhow::Result<bool> {
    let added = saved.done.iter().filter(|list| list.list_id.is_some());
    let counts = serde_json::json!({
        "total": saved.lists.len(),
        "read": saved.done.len(),
        "added": added.count(),
    });
    let written = sqlx::query(
        "UPDATE account_imports SET place=$2::json,counts=$3,starts=0,updated_at=now()
         WHERE id=$1 AND state='running'",
    )
    .bind(id)
    .bind(serde_json::to_string(saved)?)
    .bind(sqlx::types::Json(counts))
    .execute(pool)
    .await?;
    Ok(written.rows_affected() == 1)
}

/// Take up the run of every row that no process runs.
pub(crate) async fn take_up(pool: &PgPool) -> anyhow::Result<()> {
    let rows: Vec<(Uuid, Uuid, DateTime<Utc>, String)> = sqlx::query_as(
        "SELECT account_id,id,started_at,place::text FROM account_imports
         WHERE state='running' AND source=$1 AND place IS NOT NULL",
    )
    .bind(SOURCE)
    .fetch_all(pool)
    .await?;
    for (account, id, started_at, place) in rows {
        if rows::entered(id) {
            continue;
        }
        let Some(held) = rows::lock(pool, id).await? else {
            continue;
        };
        // A later version can keep something else: that row ends, the others go on.
        let Ok(saved) = serde_json::from_str::<Saved>(&place) else {
            tracing::warn!("a list import cannot be read and is ended");
            rows::end(pool, id, Some("interrupted")).await?;
            continue;
        };
        let mut view = View {
            id,
            preview: saved.preview,
            state: RunState::Running,
            started_at,
            lists: saved
                .lists
                .iter()
                .map(|list| {
                    let done = saved
                        .done
                        .iter()
                        .find(|done| done.remote_id == list.remote_id);
                    done.cloned().unwrap_or_else(|| waiting(&list.remote_id))
                })
                .collect(),
        };
        // The rows of a preview were in memory: it says so and is started again.
        if saved.preview {
            rows::end(pool, id, Some("interrupted")).await?;
            view.state = RunState::Failed;
            for list in &mut view.lists {
                list.state = ListState::Failed;
                list.error = Some("interrupted");
            }
        }
        let stop = Arc::new(AtomicBool::new(false));
        runs().insert(
            id,
            Run {
                account,
                service: connect::PLEX,
                view,
                made: Instant::now(),
                stop: stop.clone(),
                kept: HashMap::new(),
            },
        );
        if !saved.preview {
            spawn(pool.clone(), account, id, saved, stop, held);
        }
    }
    Ok(())
}

fn spawn(
    pool: PgPool,
    account: Uuid,
    id: Uuid,
    saved: Saved,
    stop: Arc<AtomicBool>,
    held: PgConnection,
) {
    if !rows::enter(id) {
        return;
    }
    tokio::spawn(async move {
        // A task of its own, so that a panic still ends the run.
        let (own, flag) = (pool.clone(), stop.clone());
        let run = tokio::spawn(async move { go(&own, account, id, saved, &flag, held).await });
        match run.await {
            Ok(Ok(())) => {}
            // The database is away: the row stays running and is taken up again.
            Ok(Err(error)) => {
                tracing::warn!(%error, "a list import was interrupted");
                finish(id, RunState::Failed);
            }
            Err(_) => {
                let _ = rows::end(&pool, id, Some("failed")).await;
                finish(id, RunState::Failed);
            }
        }
        rows::leave(id);
    });
}

/// Run until the lists are done, the run is stopped or the server stops.
async fn go(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    mut saved: Saved,
    stop: &AtomicBool,
    mut held: PgConnection,
) -> anyhow::Result<()> {
    loop {
        let Some(tries) = rows::count_try(&mut held, id).await? else {
            finish(id, RunState::Stopped);
            return Ok(());
        };
        if tries > rows::STARTS {
            rows::end(pool, id, Some("interrupted")).await?;
            finish(id, RunState::Failed);
            return Ok(());
        }
        let outcome = tokio::select! {
            () = rows::stopping().cancelled() => None,
            outcome = work(pool, account, id, &mut saved, stop) => Some(outcome),
        };
        let Some(outcome) = outcome else {
            drop(held);
            rows::uncount(pool, id).await;
            return Ok(());
        };
        if stop.load(Ordering::Relaxed) {
            finish(id, RunState::Stopped);
            return Ok(());
        }
        let error = match outcome {
            Ok(()) => {
                rows::end(pool, id, None).await?;
                finish(id, RunState::Done);
                return Ok(());
            }
            Err(error) if error.is::<sqlx::Error>() => return Err(error),
            Err(error) => error,
        };
        let code = error.downcast_ref::<Stop>().map_or("failed", |stop| stop.0);
        // An import waits for a server that does not answer.
        let tried: i32 = sqlx::query_scalar("SELECT starts FROM account_imports WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut held)
            .await?
            .unwrap_or(rows::STARTS);
        if saved.preview || code != "server_unreachable" || tried >= rows::STARTS {
            rows::end(pool, id, Some(code)).await?;
            finish(id, RunState::Failed);
            return Ok(());
        }
        tokio::select! {
            () = rows::stopping().cancelled() => return Ok(()),
            () = tokio::time::sleep(rows::pause(tried)) => {}
        }
        // The lists that are not finished wait again.
        let again: Vec<usize> = saved
            .lists
            .iter()
            .enumerate()
            .filter(|(_, list)| {
                !saved
                    .done
                    .iter()
                    .any(|done| done.remote_id == list.remote_id)
            })
            .map(|(at, _)| at)
            .collect();
        for at in again {
            change(id, at, |list| {
                list.state = ListState::Waiting;
                list.error = None;
            });
        }
    }
}

/// The end of a run, as memory tells it.
fn finish(id: Uuid, state: RunState) {
    let mut runs = runs();
    if let Some(run) = runs.get_mut(&id) {
        run.view.state = state;
        for list in &mut run.view.lists {
            if matches!(
                list.state,
                ListState::Waiting | ListState::Reading | ListState::Matching
            ) {
                list.state = if state == RunState::Stopped {
                    ListState::Stopped
                } else {
                    ListState::Failed
                };
            }
        }
    }
}

fn code(error: &anyhow::Error) -> &'static str {
    error.downcast_ref::<Stop>().map_or_else(
        || {
            // The error of a database can quote a title or a path.
            tracing::warn!("an import run failed");
            "failed"
        },
        |stop| stop.0,
    )
}

async fn work(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    saved: &mut Saved,
    stop: &AtomicBool,
) -> anyhow::Result<()> {
    let (preview, lists) = (saved.preview, saved.lists.clone());
    let opened = match connect::open(pool, account).await {
        Ok(opened) => opened,
        Err(error) => {
            let code = code(&error);
            for at in 0..lists.len() {
                change(id, at, |list| {
                    list.state = ListState::Failed;
                    list.error = Some(code);
                });
            }
            return Err(error);
        }
    };
    let roots = links::roots(pool, opened.server_id).await?;
    // One reading of the songs serves every list of the run.
    let mut catalog = None;
    for (at, wanted) in lists.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if saved
            .done
            .iter()
            .any(|done| done.remote_id == wanted.remote_id)
        {
            continue;
        }
        let disabled: bool = sqlx::query_scalar("SELECT disabled FROM accounts WHERE id=$1")
            .bind(account)
            .fetch_one(pool)
            .await?;
        if disabled {
            return Err(Stop("account_disabled").into());
        }
        change(id, at, |list| list.state = ListState::Reading);
        let result: anyhow::Result<()> = async {
            let (remote, entries) = opened
                .server
                .read(&wanted.remote_id, &|read, of| {
                    if stop.load(Ordering::Relaxed) {
                        return Err(Stop("stopped"));
                    }
                    change(id, at, |list| {
                        list.read = read;
                        list.of = Some(of);
                    });
                    Ok(())
                })
                .await?;
            change(id, at, |list| {
                list.name.clone_from(&remote.name);
                list.state = ListState::Matching;
            });
            if entries.is_empty() && preview {
                return Err(Stop("empty").into());
            }
            let (matches, seen) =
                matching::find_with(pool, account, &entries, &roots, &mut catalog).await?;
            links::save_roots(pool, opened.server_id, &seen).await?;
            let mut items: Vec<Item> = entries
                .into_iter()
                .zip(&matches)
                .map(|(entry, found)| Item::new(entry, found))
                .collect();
            if stop.load(Ordering::Relaxed) {
                return Err(Stop("stopped").into());
            }
            if preview {
                change(id, at, |list| count(list, &items));
                keep(id, &wanted.remote_id, Kept { items, matches })?;
                return Ok(());
            }
            if let Some(choices) = saved.chosen.get(&wanted.remote_id) {
                // What was chosen belongs to what was seen.
                if choices.entries != identity(&items) {
                    return Err(Stop("remote_changed").into());
                }
                for (at, choice) in &choices.hand {
                    if let Some(item) = items.get_mut(*at) {
                        *item = choice.clone();
                    }
                }
            }
            change(id, at, |list| count(list, &items));
            let list_id = links::apply(
                pool,
                account,
                opened.id,
                &remote,
                items,
                wanted.target.as_ref(),
                Consent::Ask,
            )
            .await?;
            change(id, at, |list| list.list_id = Some(list_id));
            Ok(())
        }
        .await;
        match result {
            Ok(()) => change(id, at, |list| list.state = ListState::Done),
            Err(error) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let code = code(&error);
                change(id, at, |list| {
                    list.state = ListState::Failed;
                    list.error = Some(code);
                });
                // Nothing more can be read.
                if matches!(code, "token_refused" | "server_unreachable") {
                    connect::note(pool, opened.id, Some(code)).await?;
                    return Err(error);
                }
            }
        }
        if !preview {
            saved.chosen.remove(&wanted.remote_id);
            let done = runs()
                .get(&id)
                .and_then(|run| run.view.lists.get(at).cloned());
            saved.done.extend(done);
            if !save(pool, id, saved).await? {
                stop.store(true, Ordering::Relaxed);
            }
        }
    }
    connect::note(pool, opened.id, None).await?;
    Ok(())
}

/// Put a run of an uploaded file into memory, unless another run is under way.
fn enter_file(
    account: Uuid,
    preview: bool,
    lists: Vec<Progress>,
) -> Result<(View, Arc<AtomicBool>), Stop> {
    let mut runs = runs();
    if runs
        .values()
        .any(|run| run.account == account && run.view.state == RunState::Running)
    {
        return Err(Stop("busy"));
    }
    let view = View {
        id: Uuid::new_v4(),
        preview,
        state: RunState::Running,
        started_at: Utc::now(),
        lists,
    };
    let stop = Arc::new(AtomicBool::new(false));
    runs.insert(
        view.id,
        Run {
            account,
            service: connect::FILE,
            view: view.clone(),
            made: Instant::now(),
            stop: stop.clone(),
            kept: HashMap::new(),
        },
    );
    Ok((view, stop))
}

/// Run the lists of a file one after the other. A restart of the server ends
/// it: finished lists stay, and the file is chosen again.
fn run_file<F>(id: Uuid, stop: Arc<AtomicBool>, work: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        // A task of its own, so that a panic still ends the run.
        let state = match tokio::spawn(work).await {
            Err(_) => RunState::Failed,
            Ok(()) if stop.load(Ordering::Relaxed) => RunState::Stopped,
            Ok(()) => RunState::Done,
        };
        finish(id, state);
    });
}

fn settle(id: Uuid, at: usize, result: &anyhow::Result<()>) {
    let error = result.as_ref().err().map(code);
    change(id, at, |list| {
        list.state = if error.is_some() {
            ListState::Failed
        } else {
            ListState::Done
        };
        list.error = error;
    });
}

/// Match the lists of an uploaded file. Nothing is written.
pub(crate) fn preview_file(
    pool: &PgPool,
    account: Uuid,
    lists: Vec<files::List>,
) -> Result<View, Stop> {
    if lists.len() > MAX_LISTS {
        return Err(Stop("too_many_lists"));
    }
    let progress = lists
        .iter()
        .map(|list| Progress {
            name: list.name.clone(),
            read: list.entries.len(),
            of: Some(list.entries.len()),
            unnamed: list.unnamed,
            ..waiting(&Uuid::new_v4().to_string())
        })
        .collect();
    let (view, stop) = enter_file(account, true, progress)?;
    let (id, pool, flag) = (view.id, pool.clone(), stop.clone());
    let ids: Vec<String> = view.lists.iter().map(|l| l.remote_id.clone()).collect();
    run_file(id, stop, async move {
        // One reading of the songs serves every list.
        let mut catalog = None;
        for (at, (list, remote_id)) in lists.into_iter().zip(ids).enumerate() {
            if flag.load(Ordering::Relaxed) {
                break;
            }
            change(id, at, |list| list.state = ListState::Matching);
            let result: anyhow::Result<()> = async {
                if list.entries.is_empty() {
                    let code = if list.unnamed > 0 { "unnamed" } else { "empty" };
                    return Err(Stop(code).into());
                }
                if list.entries.len() > super::plex::MAX_ENTRIES {
                    return Err(Stop("too_long").into());
                }
                let (matches, _) =
                    matching::find_with(&pool, account, &list.entries, &[], &mut catalog).await?;
                let items: Vec<Item> = list
                    .entries
                    .into_iter()
                    .zip(&matches)
                    .map(|(entry, found)| Item::new(entry, found))
                    .collect();
                change(id, at, |list| count(list, &items));
                keep(id, &remote_id, Kept { items, matches })?;
                Ok(())
            }
            .await;
            settle(id, at, &result);
        }
    });
    Ok(view)
}

/// Make the playlists of a preview, with the choices made in it. A list that
/// was imported from this preview before is written again, not twice.
pub(crate) fn import_file(
    pool: &PgPool,
    account: Uuid,
    from: Uuid,
    wanted: Vec<Wanted>,
) -> Result<View, Stop> {
    let mut lists = Vec::new();
    let mut progress = Vec::new();
    {
        let mut runs = runs();
        let run = own(&mut runs, account, from)?;
        for (at, one) in wanted.iter().enumerate() {
            let again = |other: &Wanted| other.remote_id == one.remote_id;
            let target = one.target.clone().ok_or(Stop("invalid_input"))?;
            if run.service != connect::FILE || wanted[..at].iter().any(again) {
                return Err(Stop("invalid_input"));
            }
            let kept = run.kept.get(&one.remote_id).ok_or(Stop("not_found"))?;
            let shown = run
                .view
                .lists
                .iter()
                .find(|list| list.remote_id == one.remote_id)
                .ok_or(Stop("not_found"))?;
            progress.push(Progress {
                state: ListState::Waiting,
                ..shown.clone()
            });
            let remote = Playlist {
                id: one.remote_id.clone(),
                name: shown.name.clone(),
                kind: "audio",
                smart: false,
                count: kept.items.len(),
                read_only: true,
                changed_at: None,
            };
            lists.push((remote, kept.items.clone(), target));
        }
    }
    if lists.is_empty() {
        return Err(Stop("invalid_input"));
    }
    let (view, stop) = enter_file(account, false, progress)?;
    let (id, pool, flag) = (view.id, pool.clone(), stop.clone());
    run_file(id, stop, async move {
        for (at, (remote, items, target)) in lists.into_iter().enumerate() {
            if flag.load(Ordering::Relaxed) {
                break;
            }
            change(id, at, |list| list.state = ListState::Matching);
            let result: anyhow::Result<()> = async {
                let connection = connect::file_connection(&pool, account).await?;
                let list_id = links::apply(
                    &pool,
                    account,
                    connection,
                    &remote,
                    items,
                    Some(&target),
                    Consent::Given,
                )
                .await?;
                change(id, at, |list| list.list_id = Some(list_id));
                Ok(())
            }
            .await;
            settle(id, at, &result);
        }
    });
    Ok(view)
}

pub(crate) async fn read_rows(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    remote_id: &str,
    filter: Option<Filter>,
    offset: usize,
    limit: usize,
) -> anyhow::Result<Rows> {
    let (total, page) = {
        let mut runs = runs();
        let run = own(&mut runs, account, id)?;
        let kept = run.kept.get(remote_id).ok_or(Stop("not_found"))?;
        let rows: Vec<usize> = (0..kept.items.len())
            .filter(|&at| filter.is_none_or(|filter| filter.takes(kept.items[at].state)))
            .collect();
        let page: Vec<(usize, Item, Vec<Uuid>)> = rows
            .iter()
            .skip(offset)
            .take(limit)
            .map(|&at| {
                let candidates = match (&kept.matches[at], kept.items[at].state) {
                    (Match::Unsure(ids), State::Unsure) => ids.clone(),
                    _ => Vec::new(),
                };
                (at, kept.items[at].clone(), candidates)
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

pub(crate) async fn choose(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    remote_id: &str,
    position: usize,
    choice: Choice,
) -> anyhow::Result<Row> {
    let (mut item, found) = {
        let mut runs = runs();
        let run = own(&mut runs, account, id)?;
        let kept = run.kept.get(remote_id).ok_or(Stop("not_found"))?;
        (
            kept.items.get(position).ok_or(Stop("not_found"))?.clone(),
            kept.matches[position].clone(),
        )
    };
    links::choose(pool, account, &mut item, &found, choice).await?;
    {
        let mut runs = runs();
        let run = own(&mut runs, account, id)?;
        let kept = run.kept.get_mut(remote_id).ok_or(Stop("not_found"))?;
        *kept.items.get_mut(position).ok_or(Stop("not_found"))? = item.clone();
        let items = &kept.items;
        if let Some(progress) = run
            .view
            .lists
            .iter_mut()
            .find(|list| list.remote_id == remote_id)
        {
            count(progress, items);
        }
    }
    let candidates = match (&found, item.state) {
        (Match::Unsure(ids), State::Unsure) => ids.clone(),
        _ => Vec::new(),
    };
    links::rows(pool, account, &[(position, item, candidates)])
        .await?
        .pop()
        .ok_or_else(|| Stop("not_found").into())
}

/// The linked list and the state of each list of the server, for the choice.
pub(crate) fn reason(list: &Playlist) -> Option<&'static str> {
    if list.count > super::plex::MAX_ENTRIES {
        Some("too_long")
    } else if list.count == 0 {
        Some("empty")
    } else {
        None
    }
}
