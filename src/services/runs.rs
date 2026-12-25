//! Runs over several lists of one service: a preview, or an import. They are
//! kept in memory. After a restart a run is gone, and the lists that it
//! finished stay.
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
use sqlx::PgPool;
use tokio::sync::broadcast;
use uuid::Uuid;

use super::{
    Stop, connect,
    links::{self, Choice, Consent, Filter, Row, Rows, Target},
    matching::{self, Match},
    merge::{Item, State},
    plex::Playlist,
};

/// The rows of all previews of one account.
const MAX_ROWS: usize = 20_000;
const KEPT: Duration = Duration::from_secs(60 * 60);
pub(crate) const MAX_LISTS: usize = 200;

#[derive(Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ImportRunState")]
pub(crate) enum RunState {
    Running,
    Done,
    Stopped,
    Failed,
}

#[derive(Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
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

#[derive(Serialize, JsonSchema, Clone, Debug)]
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
    list_id: Option<Uuid>,
    error: Option<&'static str>,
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

#[derive(Deserialize, JsonSchema, Clone)]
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
        .filter(|run| run.account == account)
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

pub(crate) fn stop(account: Uuid, id: Uuid) -> Result<View, Stop> {
    let mut runs = runs();
    let run = own(&mut runs, account, id)?;
    run.stop.store(true, Ordering::Relaxed);
    Ok(run.view.clone())
}

/// Stop and forget the runs of an account that disconnects.
pub(crate) fn forget(account: Uuid) {
    runs().retain(|_, run| {
        let other = run.account != account;
        if !other {
            run.stop.store(true, Ordering::Relaxed);
        }
        other
    });
}

fn change(id: Uuid, list: usize, apply: impl FnOnce(&mut Progress)) {
    let mut runs = runs();
    let Some(run) = runs.get_mut(&id) else {
        return;
    };
    let account = run.account;
    let Some(progress) = run.view.lists.get_mut(list) else {
        return;
    };
    apply(progress);
    let _ = EVENTS.send(Event {
        account,
        service: connect::PLEX,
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
struct Chosen {
    entries: Vec<(String, Option<String>)>,
    items: Vec<Item>,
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
                        items: kept.items.clone(),
                    },
                );
            }
        }
        let view = View {
            id,
            preview,
            state: RunState::Running,
            started_at: Utc::now(),
            lists: lists
                .iter()
                .map(|list| Progress {
                    remote_id: list.remote_id.clone(),
                    name: String::new(),
                    state: ListState::Waiting,
                    read: 0,
                    of: None,
                    found: 0,
                    unsure: 0,
                    missing: 0,
                    left_out: 0,
                    list_id: None,
                    error: None,
                })
                .collect(),
        };
        runs.insert(
            id,
            Run {
                account,
                view: view.clone(),
                made: Instant::now(),
                stop: stop.clone(),
                kept: HashMap::new(),
            },
        );
        (view, chosen)
    };
    let pool = pool.clone();
    tokio::spawn(async move {
        let outcome = work(&pool, account, id, preview, lists, chosen, &stop).await;
        let state = match outcome {
            _ if stop.load(Ordering::Relaxed) => RunState::Stopped,
            Ok(()) => RunState::Done,
            Err(_) => RunState::Failed,
        };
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
    });
    Ok(view)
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
    preview: bool,
    lists: Vec<Wanted>,
    mut chosen: HashMap<String, Chosen>,
    stop: &AtomicBool,
) -> anyhow::Result<()> {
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
            if let Some(choices) = chosen.remove(&wanted.remote_id) {
                // What was chosen belongs to what was seen.
                if choices.entries != identity(&items) {
                    return Err(Stop("remote_changed").into());
                }
                for (item, choice) in items.iter_mut().zip(choices.items) {
                    if choice.proof == Some(matching::Proof::Hand) {
                        *item = choice;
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
    }
    connect::note(pool, opened.id, None).await?;
    Ok(())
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
