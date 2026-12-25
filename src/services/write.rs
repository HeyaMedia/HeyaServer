//! Writing a linked list to the other side: the preview that a person
//! confirms, the runs after it and putting the list back as it was.
//!
//! A list is written only after its owner confirmed the preview of that list.
//! Its entries there are kept before the first write. Nothing at all is written
//! while a library of the account holds files back or its storage does not
//! answer: what looks removed then may only be out of reach.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use schemars::JsonSchema;
use serde::Serialize;
use sqlx::{PgConnection, PgPool};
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
pub(crate) struct Line {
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
pub(crate) struct Preview {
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
struct State_ {
    link: Link,
    opened: connect::Opened,
    remote: Playlist,
    entries: Vec<Entry>,
    local: Vec<Uuid>,
    plan: Plan,
    /// The account may see these titles, and their files are there.
    titles: HashMap<Uuid, Title>,
}

impl State_ {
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
                let folder = volume::Volume::open(pool, &root, volume::Purpose::Scan).await?;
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
async fn look(pool: &PgPool, account: Uuid, list: Uuid, ask_again: bool) -> anyhow::Result<State_> {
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
    Ok(State_ {
        link,
        opened,
        remote,
        entries,
        local,
        plan,
        titles,
    })
}

/// Make the playlist there hold `slots`, in order. Gives the entry of each slot
/// that has one, and the change of the playlist.
async fn arrange(
    opened: &connect::Opened,
    remote_id: &str,
    before: &[Entry],
    delete: &[Item],
    slots: &[Slot],
) -> anyhow::Result<(Vec<Option<Entry>>, Playlist)> {
    let server = &opened.server;
    for item in delete {
        if let Some(entry) = &item.entry.entry {
            server.remove(remote_id, entry).await?;
        }
    }
    let add: Vec<String> = slots.iter().filter_map(|slot| slot.add.clone()).collect();
    server.add(remote_id, &add).await?;
    let (remote, now) = read_there(opened, remote_id).await?;

    // Find each slot's entry: the old ones by their number, the new ones by the
    // title in the order in which they were added.
    let old: HashSet<&Option<String>> = before.iter().map(|entry| &entry.entry).collect();
    let mut new: HashMap<&str, VecDeque<&Entry>> = HashMap::new();
    for entry in now.iter().filter(|entry| !old.contains(&entry.entry)) {
        new.entry(&entry.item).or_default().push_back(entry);
    }
    let by_number: HashMap<&Option<String>, &Entry> =
        now.iter().map(|entry| (&entry.entry, entry)).collect();
    let mut found: Vec<Option<Entry>> = Vec::with_capacity(slots.len());
    for slot in slots {
        let entry = match (&slot.there, &slot.add) {
            (Some(item), _) => Some(
                *by_number
                    .get(&item.entry.entry)
                    .ok_or(Stop("remote_changed"))?,
            ),
            (None, Some(add)) => Some(
                new.get_mut(add.as_str())
                    .and_then(VecDeque::pop_front)
                    .ok_or(Stop("remote_changed"))?,
            ),
            (None, None) => None,
        };
        found.push(entry.cloned());
    }
    let target: Vec<&str> = found
        .iter()
        .flatten()
        .filter_map(|entry| entry.entry.as_deref())
        .collect();
    if target.len() != now.len() {
        return Err(Stop("remote_changed").into());
    }
    let place: HashMap<&str, usize> = now
        .iter()
        .enumerate()
        .filter_map(|(at, entry)| Some((entry.entry.as_deref()?, at)))
        .collect();
    let order: Vec<usize> = target.iter().map(|entry| place[entry]).collect();
    let stays = plan::staying(&order);
    let mut previous = None;
    let mut moved = false;
    for (entry, at) in target.iter().zip(&order) {
        if !stays.contains(at) {
            server.move_entry(remote_id, entry, previous).await?;
            moved = true;
        }
        previous = Some(*entry);
    }
    if !moved {
        return Ok((found, remote));
    }
    let (remote, after) = read_there(opened, remote_id).await?;
    if !after
        .iter()
        .filter_map(|entry| entry.entry.as_deref())
        .eq(target)
    {
        return Err(Stop("remote_changed").into());
    }
    Ok((found, remote))
}

/// Keep what the playlist holds there, if nothing is kept yet.
async fn keep(pool: &PgPool, account: Uuid, state: &State_) -> sqlx::Result<()> {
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

/// Write the other side and then the list here and the agreed state.
async fn carry_out(pool: &PgPool, account: Uuid, list: Uuid, state: State_) -> anyhow::Result<()> {
    keep(pool, account, &state).await?;
    let (entries, remote) = arrange(
        &state.opened,
        &state.link.remote_id,
        &state.entries,
        &state.plan.delete,
        &state.plan.slots,
    )
    .await?;
    let items: Vec<Item> = state
        .plan
        .slots
        .iter()
        .zip(entries)
        .filter_map(|(slot, entry)| {
            let entry = entry?;
            let old = slot.there.as_ref();
            Some(match slot.song {
                Some(song) => Item {
                    entry,
                    entity: Some(song),
                    state: State::Found,
                    proof: old.and_then(|item| item.proof).or(Some(Proof::Path)),
                },
                None => Item {
                    entry,
                    entity: old.and_then(|item| item.entity),
                    state: old.map_or(State::Missing, |item| item.state),
                    proof: old.and_then(|item| item.proof),
                },
            })
        })
        .collect();
    let songs = state.plan.songs();
    save(
        pool,
        account,
        list,
        &state.link,
        &state.local,
        &songs,
        &items,
        &remote,
        "both",
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn save(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
    link: &Link,
    local: &[Uuid],
    songs: &[Uuid],
    items: &[Item],
    remote: &Playlist,
    direction: &str,
) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    links::lock_account(&mut tx, account).await?;
    // The list changed while the other side was written: nothing is agreed,
    // and the next run compares again.
    if links::members(&mut tx, list).await? != local {
        return Err(Stop("changed").into());
    }
    links::write_songs(&mut tx, account, list, local, songs).await?;
    links::save_items(&mut tx, link.id, items).await?;
    sqlx::query(
        "UPDATE list_links SET direction=$2,remote_name=$3,remote_changed_at=$4,
            synced_at=clock_timestamp(),attempted_at=clock_timestamp(),error=NULL,
            waiting=NULL,waiting_token=NULL,waiting_added=NULL,waiting_removed=NULL
         WHERE id=$1",
    )
    .bind(link.id)
    .bind(direction)
    .bind(&remote.name)
    .bind(remote.changed_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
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
        tracing::warn!(%list, "could not release the write lock");
    }
}

pub(crate) async fn preview(pool: &PgPool, account: Uuid, list: Uuid) -> anyhow::Result<Preview> {
    Ok(look(pool, account, list, true).await?.preview())
}

/// Turn writing on for this list and write exactly what was shown.
pub(crate) async fn confirm(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
    token: &str,
) -> anyhow::Result<()> {
    let lock = turn(pool, list).await?;
    let result = async {
        let state = look(pool, account, list, false).await?;
        if state.token().to_string() != token {
            return Err(Stop("changed").into());
        }
        carry_out(pool, account, list, state).await
    }
    .await;
    release(lock, list).await;
    result
}

/// A run of a list that is written. A large removal on either side waits,
/// unless exactly this state was accepted. Says whether it was written.
pub(crate) async fn sync(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
    accepted: Option<Uuid>,
) -> anyhow::Result<bool> {
    let lock = turn(pool, list).await?;
    let result = async {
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
        carry_out(pool, account, list, state).await?;
        Ok(true)
    }
    .await;
    release(lock, list).await;
    result
}

/// Entries that both sides get and lose.
fn counts(state: &State_) -> (usize, usize) {
    let add = state.plan.slots.iter().filter(|slot| slot.add.is_some());
    (
        add.count() + state.plan.here_added,
        state.plan.delete.len() + state.plan.here_removed,
    )
}

/// Accept exactly the removals that were shown: the preview shows their
/// titles under the same token. Refusing turns writing off, so that nothing is
/// removed there and the question does not come back each hour.
pub(crate) async fn decide(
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

/// Stop writing. The list is followed as before.
pub(crate) async fn stop(pool: &PgPool, account: Uuid, list: Uuid) -> anyhow::Result<()> {
    let link = links::of_owner(pool, account, list).await?;
    if link.service != connect::PLEX {
        return Err(Stop("unsupported").into());
    }
    sqlx::query(
        "UPDATE list_links SET direction='in',waiting=NULL,waiting_token=NULL,waiting_added=NULL,
            waiting_removed=NULL WHERE id=$1",
    )
    .bind(link.id)
    .execute(pool)
    .await?;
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
async fn look_back(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
) -> anyhow::Result<(State_, Vec<Line>)> {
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
        State_ {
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

pub(crate) async fn preview_back(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
) -> anyhow::Result<Preview> {
    let (state, add) = look_back(pool, account, list).await?;
    Ok(Preview {
        add,
        ..state.preview()
    })
}

/// Put the playlist there back as it was. Writing is off afterwards, and the
/// list here stays as it is.
pub(crate) async fn put_back(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
    token: &str,
) -> anyhow::Result<()> {
    let lock = turn(pool, list).await?;
    let result = restore(pool, account, list, token).await;
    release(lock, list).await;
    result
}

async fn restore(pool: &PgPool, account: Uuid, list: Uuid, token: &str) -> anyhow::Result<()> {
    let (state, _) = look_back(pool, account, list).await?;
    if state.token().to_string() != token {
        return Err(Stop("changed").into());
    }
    let (entries, remote) = arrange(
        &state.opened,
        &state.link.remote_id,
        &state.entries,
        &state.plan.delete,
        &state.plan.slots,
    )
    .await?;
    let entries: Vec<Entry> = entries.into_iter().flatten().collect();
    let mut items = matched(pool, account, state.opened.server_id, &entries).await?;
    // What the list here does not hold was removed here, and stays removed.
    let held: HashSet<Uuid> = state.local.iter().copied().collect();
    for item in &mut items {
        if item.held().is_some_and(|song| !held.contains(&song)) {
            item.state = State::RemovedHere;
        }
    }
    save(
        pool,
        account,
        list,
        &state.link,
        &state.local,
        &state.local,
        &items,
        &remote,
        "in",
    )
    .await?;
    sqlx::query(
        "DELETE FROM service_originals WHERE account_id=$1 AND server_id=$2 AND remote_id=$3",
    )
    .bind(account)
    .bind(state.opened.server_id)
    .bind(&state.link.remote_id)
    .execute(pool)
    .await?;
    Ok(())
}
