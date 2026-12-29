//! Writing a linked list to the other side: the preview that a person
//! confirms, the runs after it and putting the list back as it was.
//!
//! A list is written only after its owner confirmed the preview of that list.
//! Its entries there are kept before the first write. What a write is to do is
//! stored before its first request. A write that stops halfway, by an error or
//! with the server, is finished by the next run, but only when the playlist is
//! as some step of that write left it. Nothing at all is written while a library of the account holds files back or its storage does not
//! answer: what looks removed then may only be out of reach.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, types::Json};
use tokio::sync::RwLock;
use uuid::Uuid;

use super::{
    Stop, connect,
    links::{self, Link},
    matching::{self, Match, Proof, Title},
    merge::{Item, State},
    plan::{self, Plan, Slot},
    plex::{Entry, Playlist},
};
use crate::library::volume;

/// Titles that are looked for there in one plan.
const MAX_SEARCHES: usize = 200;
/// How long a title that was not there is not looked for again.
const NOT_THERE: Duration = Duration::from_secs(24 * 60 * 60);
/// How long one folder of a library may take to answer.
const ANSWER: Duration = Duration::from_secs(20);

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ListWriteLine")]
pub struct Line {
    title: String,
    artist: String,
    album: String,
}

impl Line {
    fn of(entry: &Entry) -> Self {
        Self {
            title: entry.title.clone(),
            artist: entry.artist.clone(),
            album: entry.album.clone(),
        }
    }

    fn here(title: Option<&Title>) -> Self {
        Self {
            title: title.map(|title| title.title.clone()).unwrap_or_default(),
            artist: title.map(|title| title.artist.clone()).unwrap_or_default(),
            album: title.map(|title| title.album.clone()).unwrap_or_default(),
        }
    }
}

/// What a write would change.
#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ListWritePlan")]
pub struct Preview {
    /// Send it back to confirm exactly this. A waiting removal of a written
    /// list carries the same token.
    token: String,
    /// Added, removed and moved on the other side.
    add: Vec<Line>,
    remove: Vec<Line>,
    #[serde(rename = "move")]
    moved: Vec<Line>,
    /// New here and not found there. They stay here only.
    not_there: Vec<Line>,
    /// How many titles the list here gets and loses.
    here_added: usize,
    here_removed: usize,
}

/// Both sides as they are, and what is to be done.
struct Sides {
    link: Link,
    opened: connect::Opened,
    remote: Playlist,
    entries: Vec<Entry>,
    local: Vec<Uuid>,
    plan: Plan,
    /// The account may see these titles, and their files are there.
    titles: HashMap<Uuid, Title>,
}

impl Sides {
    /// Names both sides and what is to be done: the same value is the same
    /// songs added, removed and moved.
    fn token(&self) -> Uuid {
        let mut hash = DefaultHasher::new();
        for entry in &self.entries {
            (&entry.entry, &entry.item).hash(&mut hash);
        }
        self.local.hash(&mut hash);
        let first = hash.finish();
        for slot in &self.plan.slots {
            let there = slot.there.as_ref().map(|item| &item.entry.entry);
            (there, &slot.add, slot.song).hash(&mut hash);
        }
        Uuid::from_u64_pair(first, hash.finish())
    }

    /// The places in the target order whose entries stay, among those that are
    /// there now.
    fn moved(&self) -> Vec<usize> {
        let at: HashMap<&Option<String>, usize> = self
            .entries
            .iter()
            .enumerate()
            .map(|(at, entry)| (&entry.entry, at))
            .collect();
        let order: Vec<(usize, usize)> = self
            .plan
            .slots
            .iter()
            .enumerate()
            .filter_map(|(target, slot)| {
                Some((target, *at.get(&slot.there.as_ref()?.entry.entry)?))
            })
            .collect();
        let now: Vec<usize> = order.iter().map(|&(_, at)| at).collect();
        let stays = plan::staying(&now);
        order
            .into_iter()
            .filter(|(_, at)| !stays.contains(at))
            .map(|(target, _)| target)
            .collect()
    }

    fn preview(&self) -> Preview {
        Preview {
            token: self.token().to_string(),
            add: self
                .plan
                .slots
                .iter()
                .filter(|slot| slot.add.is_some())
                .map(|slot| Line::here(slot.song.and_then(|song| self.titles.get(&song))))
                .collect(),
            remove: self
                .plan
                .delete
                .iter()
                .map(|item| Line::of(&item.entry))
                .collect(),
            moved: self
                .moved()
                .into_iter()
                .filter_map(|at| self.plan.slots[at].there.as_ref())
                .map(|item| Line::of(&item.entry))
                .collect(),
            not_there: self
                .plan
                .unknown
                .iter()
                .map(|song| Line::here(self.titles.get(song)))
                .collect(),
            here_added: self.plan.here_added,
            here_removed: self.plan.here_removed,
        }
    }
}

/// Whether nothing of the account's libraries is out of reach: no files that a
/// scan holds back, and every folder answers as the folder that was scanned.
async fn storage_answers(pool: &PgPool, account: Uuid) -> anyhow::Result<()> {
    let away = || Stop("storage_unavailable");
    let held: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM scan_missing m JOIN library_files f ON f.id=m.file_id
         JOIN library_access g ON g.library_id=f.library_id AND g.account_id=$1
         JOIN libraries l ON l.id=f.library_id AND l.removed_at IS NULL
         WHERE m.reason IN ('held','over_limit','folder_empty') AND f.status<>'missing')",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    if held {
        return Err(away().into());
    }
    let libraries: Vec<Uuid> = sqlx::query_scalar(
        "SELECT l.id FROM library_access g JOIN libraries l ON l.id=g.library_id
         WHERE g.account_id=$1 AND l.removed_at IS NULL",
    )
    .bind(account)
    .fetch_all(pool)
    .await?;
    for library in libraries {
        for root in volume::Root::for_library(&mut *pool.acquire().await?, library).await? {
            let recorded: Option<String> = sqlx::query_scalar(
                "SELECT path FROM library_files
                 WHERE library_path_id=$1 AND status<>'missing' LIMIT 1",
            )
            .bind(root.id)
            .fetch_optional(pool)
            .await?;
            let read = tokio::time::timeout(ANSWER, async {
                let folder = volume::open(pool, &root, volume::Purpose::Scan).await?;
                let identity = folder.identity().await?;
                // One recorded file that is there shows that the folder is not
                // empty. The whole folder is only listed when it is not.
                let seen = match &recorded {
                    Some(path) => folder.stat(std::path::Path::new(path)).await.is_ok(),
                    None => false,
                };
                // An empty mount point reads without an error.
                let empty = !seen && folder.list(std::path::Path::new("")).await?.is_empty();
                let local = folder.native().is_some();
                Ok::<_, volume::Error>((local.then_some(identity.stable), empty))
            })
            .await;
            let Ok(Ok((identity, empty))) = read else {
                return Err(away().into());
            };
            if let Some(identity) = identity {
                let mut conn = pool.acquire().await?;
                crate::library::inventory::check_root_identity(&mut conn, root.id, &identity)
                    .await
                    .map_err(|_| away())?;
            }
            if empty && recorded.is_some() {
                return Err(away().into());
            }
        }
    }
    Ok(())
}

/// Titles that a server did not have, and when it was asked.
static ABSENT: LazyLock<Mutex<HashMap<(Uuid, Uuid), Instant>>> = LazyLock::new(Default::default);

/// Which title of the server each of these titles is. Only proof counts: the
/// same file, or the same outside ID.
async fn there_for(
    pool: &PgPool,
    account: Uuid,
    opened: &connect::Opened,
    songs: &[Uuid],
    titles: &HashMap<Uuid, Title>,
    ask_again: bool,
) -> anyhow::Result<HashMap<Uuid, String>> {
    // Seen there before, in a list of this account.
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT DISTINCT ON (i.entity_id) i.entity_id,i.remote_item FROM list_link_items i
         JOIN list_links k ON k.id=i.link_id
         JOIN service_connections c ON c.id=k.connection_id
         WHERE c.id=$1 AND i.entity_id=ANY($2) AND i.state='found' AND i.remote_item<>''
         ORDER BY i.entity_id,i.remote_item",
    )
    .bind(opened.id)
    .bind(songs)
    .fetch_all(pool)
    .await?;
    let mut known: HashMap<Uuid, String> = rows.into_iter().collect();
    let roots = links::roots(pool, opened.server_id).await?;
    let mut searches = 0;
    for &song in songs {
        let Some(title) = titles.get(&song) else {
            continue;
        };
        if known.contains_key(&song) || searches == MAX_SEARCHES {
            continue;
        }
        let key = (opened.server_id, song);
        if !ask_again {
            let mut absent = ABSENT.lock().unwrap_or_else(|error| error.into_inner());
            absent.retain(|_, at| at.elapsed() < NOT_THERE);
            if absent.contains_key(&key) {
                continue;
            }
        }
        searches += 1;
        let kind = match title.kind.as_str() {
            "movie" => "movie",
            "episode" => "episode",
            _ => "track",
        };
        let found = opened.server.search(kind, &title.title).await?;
        let (matches, _) = matching::find(pool, account, &found, &roots).await?;
        let proved = found.iter().zip(matches).find(
            |(_, found)| matches!(found, Match::Found(id, Proof::Path | Proof::Id) if *id == song),
        );
        match proved {
            Some((entry, _)) => {
                known.insert(song, entry.item.clone());
                ABSENT
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(&key);
            }
            None => {
                ABSENT
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert(key, Instant::now());
            }
        }
    }
    Ok(known)
}

/// The playlist there, which must be one that can be written.
async fn read_there(
    opened: &connect::Opened,
    remote_id: &str,
) -> anyhow::Result<(Playlist, Vec<Entry>)> {
    let (remote, entries) = opened.server.read(remote_id, &|_, _| Ok(())).await?;
    if remote.smart {
        return Err(Stop("smart_playlist").into());
    }
    if remote.read_only {
        return Err(Stop("read_only").into());
    }
    if entries.iter().any(|entry| entry.entry.is_none()) {
        return Err(Stop("unreadable").into());
    }
    Ok((remote, entries))
}

/// The entries with the title matched for each.
async fn matched(
    pool: &PgPool,
    account: Uuid,
    server: Uuid,
    entries: &[Entry],
) -> anyhow::Result<Vec<Item>> {
    let (matches, _) =
        matching::find(pool, account, entries, &links::roots(pool, server).await?).await?;
    Ok(entries
        .iter()
        .cloned()
        .zip(&matches)
        .map(|(entry, found)| Item::new(entry, found))
        .collect())
}

/// The link of a list that may be written, and the server, after the storage
/// answered.
async fn prepare(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
) -> anyhow::Result<(Link, connect::Opened)> {
    let link = links::of_owner(pool, account, list).await?;
    if link.service != connect::PLEX {
        return Err(Stop("unsupported").into());
    }
    if link.generated {
        return Err(Stop("smart_playlist").into());
    }
    storage_answers(pool, account).await?;
    let opened = connect::open(pool, account).await?;
    if opened.id != link.connection_id {
        return Err(Stop("not_linked").into());
    }
    Ok((link, opened))
}

/// Read both sides and say what is to be done. Nothing is written.
async fn look(pool: &PgPool, account: Uuid, list: Uuid, ask_again: bool) -> anyhow::Result<Sides> {
    let (link, opened) = prepare(pool, account, list).await?;
    let (remote, entries) = read_there(&opened, &link.remote_id).await?;
    connect::note(pool, opened.id, None).await?;
    let base: Vec<Item> = links::load_items(&mut *pool.acquire().await?, link.id)
        .await?
        .into_iter()
        .map(|(_, item)| item)
        .collect();
    // Never carried out, neither shown for a yes: only a playlist that was
    // empty from the start may be empty.
    if entries.is_empty() && !base.is_empty() {
        return Err(Stop("empty_answer").into());
    }
    let there = matched(pool, account, opened.server_id, &entries).await?;
    let local = links::members(&mut *pool.acquire().await?, list).await?;
    let ids: Vec<Uuid> = local
        .iter()
        .copied()
        .chain(base.iter().chain(&there).filter_map(|item| item.entity))
        .collect();
    // Visible and with its file there.
    let titles = matching::titles(pool, account, &ids).await?;
    let usable: HashSet<Uuid> = titles.keys().copied().collect();
    let listed: HashSet<Uuid> = base.iter().chain(&there).filter_map(Item::held).collect();
    let new: Vec<Uuid> = local
        .iter()
        .copied()
        .filter(|song| !listed.contains(song))
        .collect();
    let known = there_for(pool, account, &opened, &new, &titles, ask_again).await?;
    let plan = plan::plan(&base, &local, there, &usable, &known);
    Ok(Sides {
        link,
        opened,
        remote,
        entries,
        local,
        plan,
        titles,
    })
}

/// Keep what the playlist holds there, if nothing is kept yet.
async fn keep(pool: &PgPool, account: Uuid, state: &Sides) -> sqlx::Result<()> {
    let column = |value: fn(&Entry) -> &str| -> Vec<String> {
        state
            .entries
            .iter()
            .map(|entry| value(entry).to_owned())
            .collect()
    };
    sqlx::query(
        "INSERT INTO service_originals
            (account_id,server_id,remote_id,name,items,titles,artists,albums)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8)
         ON CONFLICT(account_id,server_id,remote_id) DO NOTHING",
    )
    .bind(account)
    .bind(state.opened.server_id)
    .bind(&state.link.remote_id)
    .bind(&state.remote.name)
    .bind(column(|entry| &entry.item))
    .bind(column(|entry| &entry.title))
    .bind(column(|entry| &entry.artist))
    .bind(column(|entry| &entry.album))
    .execute(pool)
    .await?;
    Ok(())
}

/// How the stored plan is written. A plan of another version is never guessed
/// at: its link waits for a person. Raise it when a field changes its meaning.
const PLAN_VERSION: u32 = 1;

/// A write that is under way.
#[derive(Serialize, Deserialize)]
struct Journal {
    version: u32,
    /// Puts the playlist back: writing is off afterwards.
    restore: bool,
    /// The entry numbers there before the first request, in order.
    before: Vec<String>,
    /// Entry numbers, in the order in which they are removed.
    remove: Vec<String>,
    /// The entries there afterwards, in order.
    target: Vec<Step>,
    /// The list here before and after.
    local: Vec<Uuid>,
    songs: Vec<Uuid>,
}

#[derive(Serialize, Deserialize)]
struct Step {
    /// An entry that is there, by its number, or a title that is added.
    entry: Option<String>,
    add: Option<String>,
    entity: Option<Uuid>,
    state: String,
    proof: Option<String>,
}

fn number(entry: &Entry) -> String {
    entry.entry.clone().unwrap_or_default()
}

impl Journal {
    fn new(state: &Sides, restore: bool) -> Self {
        let target = state
            .plan
            .slots
            .iter()
            .filter(|slot| slot.there.is_some() || slot.add.is_some())
            .map(|slot| {
                let old = slot.there.as_ref();
                let (entity, found, proof) = match slot.song {
                    Some(song) => (
                        Some(song),
                        State::Found,
                        old.and_then(|item| item.proof).or(Some(Proof::Path)),
                    ),
                    None => (
                        old.and_then(|item| item.entity),
                        old.map_or(State::Missing, |item| item.state),
                        old.and_then(|item| item.proof),
                    ),
                };
                Step {
                    entry: old.map(|item| number(&item.entry)),
                    add: slot.add.clone(),
                    entity,
                    state: found.name().to_owned(),
                    proof: proof.map(|proof| proof.name().to_owned()),
                }
            })
            .collect();
        Self {
            version: PLAN_VERSION,
            restore,
            before: state.entries.iter().map(number).collect(),
            remove: state
                .plan
                .delete
                .iter()
                .map(|item| number(&item.entry))
                .collect(),
            target,
            local: state.local.clone(),
            songs: if restore {
                state.local.clone()
            } else {
                state.plan.songs()
            },
        }
    }

    /// The titles that are added, in the order in which they are added.
    fn added(&self) -> Vec<String> {
        self.target
            .iter()
            .filter_map(|step| step.add.clone())
            .collect()
    }
}

/// What an entry there is, as far as a plan can tell: one of those that were
/// there, or a title that the plan adds.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    Old(String),
    New(String),
}

/// The requests of a plan. What the playlist holds between them is not kept:
/// it is walked through once when that is asked.
struct Requests {
    /// Every entry that the plan knows: those that were there, in their order,
    /// then those that are added.
    keys: Vec<Key>,
    /// The entries that are removed, in the order in which that is done.
    removed: Vec<Option<usize>>,
    /// The entries in the order in which the playlist ends.
    order: Vec<usize>,
    /// The moves: an entry and the one that it comes after.
    moves: Vec<(usize, Option<usize>)>,
}

impl Requests {
    fn new(journal: &Journal) -> Option<Self> {
        let old: HashMap<&str, usize> =
            journal.before.iter().map(String::as_str).zip(0..).collect();
        let added = journal.added();
        let mut next = journal.before.len();
        let order: Vec<usize> = journal
            .target
            .iter()
            .map(|step| match &step.entry {
                Some(entry) => old.get(entry.as_str()).copied(),
                None => {
                    next += 1;
                    Some(next - 1)
                }
            })
            .collect::<Option<_>>()?;
        let removed = journal
            .remove
            .iter()
            .map(|entry| old.get(entry.as_str()).copied())
            .collect();
        let keys = journal
            .before
            .iter()
            .cloned()
            .map(Key::Old)
            .chain(added.into_iter().map(Key::New))
            .collect();
        let stays = plan::staying(&order);
        let mut moves = Vec::new();
        let mut previous = None;
        for &place in &order {
            if !stays.contains(&place) {
                moves.push((place, previous));
            }
            previous = Some(place);
        }
        Some(Self {
            keys,
            removed,
            order,
            moves,
        })
    }

    /// How many requests come before the first move.
    fn arranged(&self) -> usize {
        self.removed.len() + self.keys.len() - self.before()
    }

    fn total(&self) -> usize {
        self.arranged() + self.moves.len()
    }

    /// How many entries were there before the first request.
    fn before(&self) -> usize {
        self.keys
            .iter()
            .take_while(|key| matches!(key, Key::Old(_)))
            .count()
    }

    /// How many requests are done, if the playlist is as this plan leaves it at
    /// some point: the last such point.
    fn done(&self, now: &[Entry]) -> Option<usize> {
        // One small number for each entry: all added entries of a title share
        // theirs.
        let mut titles: HashMap<&str, usize> = HashMap::new();
        let mut old: HashMap<&str, usize> = HashMap::new();
        let mut class = Vec::with_capacity(self.keys.len());
        for (at, key) in self.keys.iter().enumerate() {
            class.push(match key {
                Key::Old(entry) => {
                    old.insert(entry, at);
                    at
                }
                Key::New(item) => *titles.entry(item).or_insert(at),
            });
        }
        let now: Vec<usize> = now
            .iter()
            .map(|entry| {
                let number = entry.entry.as_deref().unwrap_or_default();
                old.get(number)
                    .or_else(|| titles.get(entry.item.as_str()))
                    .copied()
            })
            .collect::<Option<_>>()?;
        let before = self.before();
        let mut chain = Chain::new(class, before, &now);
        let mut fits = chain.is(&now).then_some(0);
        let mut done = 0;
        let mut step = |chain: &Chain| {
            done += 1;
            if chain.is(&now) {
                fits = Some(done);
            }
        };
        for &place in &self.removed {
            if let Some(place) = place {
                chain.take(place);
            }
            step(&chain);
        }
        for place in before..self.keys.len() {
            chain.put(place, chain.last());
            step(&chain);
        }
        for &(place, after) in &self.moves {
            chain.take(place);
            chain.put(place, after.unwrap_or(chain.head));
            step(&chain);
        }
        fits
    }
}

/// A playlist as linked places, with a sum over its neighbours that tells
/// cheaply whether it can be the one that is looked for.
struct Chain {
    class: Vec<usize>,
    next: Vec<usize>,
    previous: Vec<usize>,
    head: usize,
    tail: usize,
    length: usize,
    sum: u64,
    wanted: u64,
}

/// What two neighbours add to the sum.
fn pair(first: usize, second: usize) -> u64 {
    let mut n = ((first as u64) << 32) ^ second as u64;
    n = (n ^ (n >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    n = (n ^ (n >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    n ^ (n >> 31)
}

impl Chain {
    /// The first `before` places, in order.
    fn new(mut class: Vec<usize>, before: usize, wanted: &[usize]) -> Self {
        let (head, tail) = (class.len(), class.len() + 1);
        class.extend([head, tail]);
        let mut chain = Self {
            next: vec![tail; class.len()],
            previous: vec![head; class.len()],
            class,
            head,
            tail,
            length: 0,
            sum: pair(head, tail),
            wanted: 0,
        };
        let ends = std::iter::once(head)
            .chain(wanted.iter().copied())
            .chain([tail]);
        chain.wanted = ends
            .clone()
            .zip(ends.skip(1))
            .fold(0, |sum, (a, b)| sum.wrapping_add(pair(a, b)));
        for place in 0..before {
            chain.put(place, chain.last());
        }
        chain
    }

    fn last(&self) -> usize {
        self.previous[self.tail]
    }

    fn between(&self, a: usize, b: usize) -> u64 {
        pair(self.class[a], self.class[b])
    }

    fn put(&mut self, place: usize, after: usize) {
        let then = self.next[after];
        self.sum = self
            .sum
            .wrapping_sub(self.between(after, then))
            .wrapping_add(self.between(after, place))
            .wrapping_add(self.between(place, then));
        self.next[after] = place;
        self.previous[place] = after;
        self.next[place] = then;
        self.previous[then] = place;
        self.length += 1;
    }

    fn take(&mut self, place: usize) {
        let (after, then) = (self.previous[place], self.next[place]);
        self.sum = self
            .sum
            .wrapping_sub(self.between(after, place))
            .wrapping_sub(self.between(place, then))
            .wrapping_add(self.between(after, then));
        self.next[after] = then;
        self.previous[then] = after;
        self.length -= 1;
    }

    fn is(&self, wanted: &[usize]) -> bool {
        if self.length != wanted.len() || self.sum != self.wanted {
            return false;
        }
        let mut at = self.head;
        wanted.iter().all(|&class| {
            at = self.next[at];
            self.class[at] == class
        })
    }
}

/// The plan of a link, if it has one: `None` inside for one that this server
/// cannot read.
async fn pending(pool: &PgPool, link: Uuid) -> sqlx::Result<Option<Option<Journal>>> {
    let stored: Option<Json<serde_json::Value>> =
        sqlx::query_scalar("SELECT plan FROM list_links WHERE id=$1 AND plan IS NOT NULL")
            .bind(link)
            .fetch_optional(pool)
            .await?;
    Ok(stored.map(|Json(plan)| {
        (plan["version"] == PLAN_VERSION)
            .then(|| serde_json::from_value(plan).ok())
            .flatten()
    }))
}

/// Finish a write that stopped halfway.
async fn recover(pool: &PgPool, account: Uuid, list: Uuid) -> anyhow::Result<()> {
    let link = links::of_owner(pool, account, list).await?;
    let Some(journal) = pending(pool, link.id).await? else {
        return Ok(());
    };
    let (link, opened) = prepare(pool, account, list).await?;
    let Some(journal) = journal else {
        let (remote, _) = read_there(&opened, &link.remote_id).await?;
        links::wait(pool, link.id, "remote_changed", 0, 0, &remote, None).await?;
        return Err(Stop("remote_changed").into());
    };
    finish(pool, account, list, &link, &opened, journal, false).await
}

/// Store what is to be done, and do it.
async fn carry_out(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
    state: Sides,
    restore: bool,
) -> anyhow::Result<()> {
    if !restore {
        keep(pool, account, &state).await?;
    }
    let journal = Journal::new(&state, restore);
    sqlx::query(
        "UPDATE list_links SET plan=$2,started_at=now() WHERE id=$1 AND plan IS NULL RETURNING id",
    )
    .bind(state.link.id)
    .bind(Json(&journal))
    .fetch_one(pool)
    .await?;
    finish(
        pool,
        account,
        list,
        &state.link,
        &state.opened,
        journal,
        true,
    )
    .await
}

/// Do what is left of a plan, then save the list here and the agreed state.
/// `fresh` says that nothing of it was asked for yet.
async fn finish(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
    link: &Link,
    opened: &connect::Opened,
    journal: Journal,
    fresh: bool,
) -> anyhow::Result<()> {
    let server = &opened.server;
    let remote_id = &link.remote_id;
    let requests = Requests::new(&journal).ok_or(Stop("unreadable"))?;
    let (mut remote, mut now) = read_there(opened, remote_id).await?;
    let Some(mut done) = requests.done(&now) else {
        // Someone changed the playlist. Nothing more is written.
        if fresh {
            sqlx::query(
                "UPDATE list_links SET plan=NULL,started_at=NULL WHERE id=$1 AND plan IS NOT NULL",
            )
            .bind(link.id)
            .execute(pool)
            .await?;
        } else {
            links::wait(
                pool,
                link.id,
                "remote_changed",
                journal.added().len(),
                journal.remove.len(),
                &remote,
                None,
            )
            .await?;
        }
        return Err(Stop("remote_changed").into());
    };
    if done < requests.arranged() {
        for entry in journal.remove.iter().skip(done) {
            server.remove(remote_id, entry).await?;
        }
        let added = journal.added();
        server
            .add(
                remote_id,
                &added[done.saturating_sub(journal.remove.len())..],
            )
            .await?;
        (remote, now) = read_there(opened, remote_id).await?;
        done = requests
            .done(&now)
            .filter(|&done| done >= requests.arranged())
            .ok_or(Stop("remote_changed"))?;
    }

    // The number that each place of the plan has there. Places of one added
    // title are one, and are given in their order.
    let mut places: HashMap<Key, VecDeque<usize>> = HashMap::new();
    let removed: HashSet<usize> = requests.removed.iter().flatten().copied().collect();
    for (at, key) in requests.keys.iter().enumerate() {
        if !removed.contains(&at) {
            places.entry(key.clone()).or_default().push_back(at);
        }
    }
    let before: HashSet<&str> = journal.before.iter().map(String::as_str).collect();
    let mut numbers: Vec<Option<String>> = vec![None; requests.keys.len()];
    for entry in &now {
        let key = match &entry.entry {
            Some(number) if before.contains(number.as_str()) => Key::Old(number.clone()),
            _ => Key::New(entry.item.clone()),
        };
        let place = places
            .get_mut(&key)
            .and_then(VecDeque::pop_front)
            .ok_or(Stop("remote_changed"))?;
        numbers[place] = Some(number(entry));
    }
    let left = &requests.moves[done - requests.arranged()..];
    for &(place, after) in left {
        let entry = numbers[place].as_deref().ok_or(Stop("remote_changed"))?;
        let after = after.and_then(|after| numbers[after].as_deref());
        server.move_entry(remote_id, entry, after).await?;
    }
    if !left.is_empty() {
        (remote, now) = read_there(opened, remote_id).await?;
        if requests.done(&now) != Some(requests.total()) {
            return Err(Stop("remote_changed").into());
        }
    }

    let current = links::members(&mut *pool.acquire().await?, list).await?;
    let items: Vec<Item> = if journal.restore {
        let mut items = matched(pool, account, opened.server_id, &now).await?;
        // What the list here does not hold was removed here, and stays removed.
        let held: HashSet<Uuid> = current.iter().copied().collect();
        for item in &mut items {
            if item.held().is_some_and(|song| !held.contains(&song)) {
                item.state = State::RemovedHere;
            }
        }
        items
    } else {
        // The playlist is in the order of the plan now.
        debug_assert_eq!(requests.order.len(), now.len());
        journal
            .target
            .iter()
            .zip(&now)
            .map(|(step, entry)| Item {
                entry: entry.clone(),
                entity: step.entity,
                state: State::parse(&step.state),
                proof: step.proof.as_deref().and_then(Proof::parse),
            })
            .collect()
    };
    let songs = if journal.restore {
        current.clone()
    } else {
        meanwhile(&journal.local, &journal.songs, &current)
    };

    let mut tx = pool.begin().await?;
    links::lock_account(&mut tx, account).await?;
    // Changed right now: the plan stays and the next run finishes.
    if links::members(&mut tx, list).await? != current {
        return Err(Stop("changed").into());
    }
    links::write_songs(&mut tx, account, list, &current, &songs).await?;
    links::save_items(&mut tx, link.id, &items).await?;
    sqlx::query(
        "UPDATE list_links SET direction=$2,remote_name=$3,remote_changed_at=$4,
            synced_at=clock_timestamp(),attempted_at=clock_timestamp(),error=NULL,
            waiting=NULL,waiting_token=NULL,waiting_added=NULL,waiting_removed=NULL
         WHERE id=$1",
    )
    .bind(link.id)
    .bind(if journal.restore { "in" } else { "both" })
    .bind(&remote.name)
    .bind(remote.changed_at)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE list_links SET plan=NULL,started_at=NULL WHERE id=$1 AND plan IS NOT NULL")
        .bind(link.id)
        .execute(&mut *tx)
        .await?;
    if journal.restore {
        sqlx::query(
            "DELETE FROM service_originals WHERE account_id=$1 AND server_id=$2 AND remote_id=$3",
        )
        .bind(account)
        .bind(opened.server_id)
        .bind(&link.remote_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The list here after a write, when its owner changed it while the write was
/// under way: what the write was to bring here is applied to what it holds now.
fn meanwhile(before: &[Uuid], after: &[Uuid], current: &[Uuid]) -> Vec<Uuid> {
    if current == before {
        return after.to_vec();
    }
    let mut had: HashMap<Uuid, usize> = HashMap::new();
    for song in before {
        *had.entry(*song).or_default() += 1;
    }
    // What the write brings here, and what it takes.
    let mut gone = had.clone();
    let new: Vec<Uuid> = after
        .iter()
        .copied()
        .filter(|song| {
            let known = gone.get_mut(song).filter(|left| **left > 0);
            known.map(|left| *left -= 1).is_none()
        })
        .collect();
    let mut songs: Vec<Uuid> = current
        .iter()
        .copied()
        .filter(|song| {
            let taken = gone.get_mut(song).filter(|left| **left > 0);
            taken.map(|left| *left -= 1).is_none()
        })
        .collect();
    songs.extend(new);
    songs
}

/// Writes that are under way, for the server to wait for when it stops.
static WRITES: LazyLock<Arc<RwLock<()>>> = LazyLock::new(Default::default);

/// Run work that writes to another service in a task of its own, so that it
/// goes on when the request that asked for it is gone. A panic is
/// `write_failed`.
pub async fn detached<T: Send + 'static>(
    work: impl Future<Output = anyhow::Result<T>> + Send + 'static,
) -> anyhow::Result<T> {
    if crate::runtime::development() {
        return Err(Stop("service_unavailable").into());
    }
    let running = WRITES.clone().read_owned().await;
    tokio::spawn(async move {
        let _running = running;
        work.await
    })
    .await
    .unwrap_or_else(|_| Err(Stop("write_failed").into()))
}

/// Wait until no write is under way.
pub async fn settled() {
    drop(WRITES.write().await);
}

/// One writer for a list at a time. The lock is held by a connection of its
/// own, outside a transaction and the pool, because a write can take minutes. It
/// goes with the connection, also when the work is dropped.
async fn turn(pool: &PgPool, list: Uuid) -> anyhow::Result<PgConnection> {
    let mut lock = pool.acquire().await?.detach();
    let free: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtextextended($1::text,7))")
            .bind(list)
            .fetch_one(&mut lock)
            .await?;
    if !free {
        return Err(Stop("busy").into());
    }
    Ok(lock)
}

/// Give the turn back before answering, so that the next request finds it free.
async fn release(mut lock: PgConnection, list: Uuid) {
    let released = sqlx::query("SELECT pg_advisory_unlock(hashtextextended($1::text,7))")
        .bind(list)
        .execute(&mut lock)
        .await;
    if released.is_err() {
        tracing::warn!(target: "heya::services::write", %list, "could not release the write lock");
    }
}

/// A preview shows nothing while a write is to be finished.
async fn finished(pool: &PgPool, account: Uuid, list: Uuid) -> anyhow::Result<()> {
    let link = links::of_owner(pool, account, list).await?;
    if links::unfinished(pool, link.id).await? {
        return Err(Stop("write_unfinished").into());
    }
    Ok(())
}

pub async fn preview(pool: &PgPool, account: Uuid, list: Uuid) -> anyhow::Result<Preview> {
    finished(pool, account, list).await?;
    Ok(look(pool, account, list, true).await?.preview())
}

/// Turn writing on for this list and write exactly what was shown.
pub async fn confirm(pool: &PgPool, account: Uuid, list: Uuid, token: &str) -> anyhow::Result<()> {
    let (pool, token) = (pool.clone(), token.to_owned());
    detached(async move {
        let lock = turn(&pool, list).await?;
        let result = async {
            recover(&pool, account, list).await?;
            let state = look(&pool, account, list, false).await?;
            if state.token().to_string() != token {
                return Err(Stop("changed").into());
            }
            carry_out(&pool, account, list, state, false).await
        }
        .await;
        release(lock, list).await;
        result
    })
    .await
}

/// A run of a list that is written, or has a write to finish. A large removal
/// on either side waits, unless exactly this state was accepted. Says whether
/// it was written.
pub async fn sync(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
    accepted: Option<Uuid>,
) -> anyhow::Result<bool> {
    let pool = pool.clone();
    detached(async move {
        let lock = turn(&pool, list).await?;
        let result = synced(&pool, account, list, accepted).await;
        release(lock, list).await;
        result
    })
    .await
}

async fn synced(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
    accepted: Option<Uuid>,
) -> anyhow::Result<bool> {
    recover(pool, account, list).await?;
    // Finishing may have been putting back, after which writing is off.
    if links::of_owner(pool, account, list).await?.direction != "both" {
        return Ok(true);
    }
    let state = look(pool, account, list, false).await?;
    let (added, removed) = counts(&state);
    let large = |removed: usize, held: usize| removed > 20 || removed * 4 > held;
    let token = state.token();
    if accepted != Some(token)
        && (large(state.plan.delete.len(), state.entries.len())
            || large(state.plan.here_removed, state.local.len()))
    {
        links::wait(
            pool,
            state.link.id,
            "large_removal",
            added,
            removed,
            &state.remote,
            Some(token),
        )
        .await?;
        return Ok(false);
    }
    carry_out(pool, account, list, state, false).await?;
    Ok(true)
}

/// Entries that both sides get and lose.
fn counts(state: &Sides) -> (usize, usize) {
    let add = state.plan.slots.iter().filter(|slot| slot.add.is_some());
    (
        add.count() + state.plan.here_added,
        state.plan.delete.len() + state.plan.here_removed,
    )
}

/// Accept exactly the removals that were shown: the preview shows their
/// titles under the same token. Refusing turns writing off, so that nothing is
/// removed there and the question does not come back each hour.
pub async fn decide(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
    token: Uuid,
    accept: bool,
) -> anyhow::Result<()> {
    if !accept {
        return stop(pool, account, list).await;
    }
    // Other songs than the accepted ones wait again, under a new token.
    if sync(pool, account, list, Some(token)).await? {
        Ok(())
    } else {
        Err(Stop("changed").into())
    }
}

/// Stop writing. The list is followed as before. A write that was not finished
/// is given up, and the next run then takes nothing out of the list here.
pub async fn stop(pool: &PgPool, account: Uuid, list: Uuid) -> anyhow::Result<()> {
    let link = links::of_owner(pool, account, list).await?;
    if link.service != connect::PLEX {
        return Err(Stop("unsupported").into());
    }
    let mut tx = pool.begin().await?;
    let unfinished = sqlx::query(
        "UPDATE list_links SET plan=NULL,started_at=NULL WHERE id=$1 AND plan IS NOT NULL",
    )
    .bind(link.id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if unfinished {
        links::save_items(&mut tx, link.id, &[]).await?;
    }
    sqlx::query(
        "UPDATE list_links SET direction='in',error=NULL,waiting=NULL,waiting_token=NULL,
            waiting_added=NULL,waiting_removed=NULL WHERE id=$1",
    )
    .bind(link.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

// Putting back.

#[derive(sqlx::FromRow)]
struct Original {
    items: Vec<String>,
    titles: Vec<String>,
    artists: Vec<String>,
    albums: Vec<String>,
}

/// The entries there now, arranged as they were before the first write.
async fn look_back(pool: &PgPool, account: Uuid, list: Uuid) -> anyhow::Result<(Sides, Vec<Line>)> {
    let (link, opened) = prepare(pool, account, list).await?;
    // Only the owner's own.
    let original: Original = sqlx::query_as(
        "SELECT items,titles,artists,albums FROM service_originals
         WHERE account_id=$1 AND server_id=$2 AND remote_id=$3",
    )
    .bind(account)
    .bind(opened.server_id)
    .bind(&link.remote_id)
    .fetch_optional(pool)
    .await?
    .ok_or(Stop("not_found"))?;
    let (remote, entries) = read_there(&opened, &link.remote_id).await?;
    let there = matched(pool, account, opened.server_id, &entries).await?;
    let local = links::members(&mut *pool.acquire().await?, list).await?;
    let mut now: HashMap<&str, VecDeque<usize>> = HashMap::new();
    for (at, entry) in entries.iter().enumerate() {
        now.entry(&entry.item).or_default().push_back(at);
    }
    let mut kept = vec![false; entries.len()];
    let mut plan = Plan::default();
    let mut added = Vec::new();
    for (at, item) in original.items.iter().enumerate() {
        let found = now.get_mut(item.as_str()).and_then(VecDeque::pop_front);
        if let Some(found) = found {
            kept[found] = true;
        } else {
            let text = |column: &[String]| column.get(at).cloned().unwrap_or_default();
            added.push(Line {
                title: text(&original.titles),
                artist: text(&original.artists),
                album: text(&original.albums),
            });
        }
        plan.slots.push(Slot {
            there: found.map(|found| there[found].clone()),
            song: None,
            add: found.is_none().then(|| item.clone()),
        });
    }
    plan.delete = there
        .into_iter()
        .zip(kept)
        .filter(|(_, kept)| !kept)
        .map(|(item, _)| item)
        .collect();
    Ok((
        Sides {
            link,
            opened,
            remote,
            entries,
            local,
            plan,
            titles: HashMap::new(),
        },
        added,
    ))
}

pub async fn preview_back(pool: &PgPool, account: Uuid, list: Uuid) -> anyhow::Result<Preview> {
    finished(pool, account, list).await?;
    let (state, add) = look_back(pool, account, list).await?;
    Ok(Preview {
        add,
        ..state.preview()
    })
}

/// Put the playlist there back as it was. Writing is off afterwards, and the
/// list here stays as it is.
pub async fn put_back(pool: &PgPool, account: Uuid, list: Uuid, token: &str) -> anyhow::Result<()> {
    let (pool, token) = (pool.clone(), token.to_owned());
    detached(async move {
        let lock = turn(&pool, list).await?;
        let result = async {
            recover(&pool, account, list).await?;
            let (state, _) = look_back(&pool, account, list).await?;
            if state.token().to_string() != token {
                return Err(Stop("changed").into());
            }
            carry_out(&pool, account, list, state, true).await
        }
        .await;
        release(lock, list).await;
        result
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panic_in_a_write_is_an_answer_and_ends_it() {
        let failed = detached::<()>(async { panic!("in a write") }).await;
        assert_eq!(
            super::super::code(&failed.unwrap_err()),
            Some("write_failed")
        );
        settled().await;
    }

    #[test]
    fn a_long_playlist_is_walked_quickly() {
        let started = Instant::now();
        let entry = |number: usize| Entry {
            item: number.to_string(),
            entry: Some(number.to_string()),
            ..Entry::default()
        };
        let step = |entry: Option<usize>, add: Option<usize>| Step {
            entry: entry.map(|n| n.to_string()),
            add: add.map(|n| n.to_string()),
            entity: None,
            state: "found".into(),
            proof: None,
        };
        // 5,000 entries turned round, then 500 more.
        let journal = Journal {
            version: PLAN_VERSION,
            restore: false,
            before: (0..5_000).map(|n| n.to_string()).collect(),
            remove: Vec::new(),
            target: (0..5_000)
                .rev()
                .map(|n| step(Some(n), None))
                .chain((0..500).map(|n| step(None, Some(10_000 + n))))
                .collect(),
            local: Vec::new(),
            songs: Vec::new(),
        };
        let requests = Requests::new(&journal).unwrap();
        assert_eq!(requests.arranged(), 500);
        let added = |n: usize| Entry {
            entry: Some(format!("new{n}")),
            ..entry(10_000 + n)
        };
        let there: Vec<Entry> = (0..5_000).map(entry).chain((0..500).map(added)).collect();
        assert_eq!(requests.done(&there), Some(500));
        let ended: Vec<Entry> = (0..5_000)
            .rev()
            .map(entry)
            .chain((0..500).map(added))
            .collect();
        assert_eq!(requests.done(&ended), Some(requests.total()));
        // Two entries of one's own swapped are no state of the plan.
        let mut other = ended;
        other.swap(10, 4_000);
        assert_eq!(requests.done(&other), None);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_change_here_during_a_write_is_kept() {
        let songs = |n: &[u128]| n.iter().copied().map(Uuid::from_u128).collect::<Vec<_>>();
        // The write brings 4 here and takes 2; the owner added 5 meanwhile.
        let merged = meanwhile(
            &songs(&[1, 2, 3]),
            &songs(&[1, 3, 4]),
            &songs(&[5, 1, 2, 3]),
        );
        assert_eq!(merged, songs(&[5, 1, 3, 4]));
    }
}
