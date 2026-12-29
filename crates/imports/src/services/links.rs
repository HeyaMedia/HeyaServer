//! Links of lists here to lists of another service: the last agreed state,
//! what a run writes, and the choices of a person.
use std::time::Duration;

use crate::scrobble::history::Catalog;
use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{
    Stop, connect,
    matching::{self, Match, Proof, Root, Seen, Title},
    merge::{self, Item, State},
    plex::{Entry, Playlist},
};

#[derive(Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ImportRowFilter")]
pub enum Filter {
    Found,
    Unsure,
    Missing,
    LeftOut,
}

impl Filter {
    pub fn takes(self, state: State) -> bool {
        matches!(
            (self, state),
            (Self::Found, State::Found | State::AddedHere)
                | (Self::Unsure, State::Unsure)
                | (Self::Missing, State::Missing)
                | (Self::LeftOut, State::LeftOut)
        )
    }
}

/// What a person chooses for one entry.
#[derive(Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(tag = "choice", rename_all = "snake_case", deny_unknown_fields)]
#[schemars(rename = "ImportChoice")]
pub enum Choice {
    Entity { entity_id: Uuid },
    LeftOut {},
    Automatic {},
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ImportRow")]
pub struct Row {
    pub position: usize,
    state: &'static str,
    proof: Option<&'static str>,
    kind: &'static str,
    /// As the other service says. The artist is the show of an episode, and the
    /// album its season.
    title: String,
    artist: String,
    album: String,
    season_number: Option<i32>,
    episode_number: Option<i32>,
    duration_ms: Option<i64>,
    #[serde(rename = "match")]
    matched: Option<Title>,
    /// For an unsure entry, at most five.
    candidates: Vec<Title>,
}

/// The rows of `items`, with the titles that the account may see.
pub async fn rows(
    pool: &PgPool,
    account: Uuid,
    items: &[(usize, Item, Vec<Uuid>)],
) -> sqlx::Result<Vec<Row>> {
    let ids: Vec<Uuid> = items
        .iter()
        .flat_map(|(_, item, candidates)| item.entity.iter().chain(candidates))
        .copied()
        .collect();
    let known = matching::titles(pool, account, &ids).await?;
    Ok(items
        .iter()
        .map(|(position, item, candidates)| {
            let matched = item.entity.and_then(|id| known.get(&id).cloned());
            // A title that the account may not see counts as missing.
            let state = if item.state == State::Found && matched.is_none() {
                State::Missing
            } else {
                item.state
            };
            let entry = &item.entry;
            Row {
                position: *position,
                state: state.name(),
                proof: item.proof.filter(|_| matched.is_some()).map(Proof::name),
                kind: entry.kind,
                title: entry.title.clone(),
                artist: entry.artist.clone(),
                album: entry.album.clone(),
                season_number: entry.season_number,
                episode_number: entry.episode_number,
                duration_ms: entry.duration_ms,
                matched,
                candidates: candidates
                    .iter()
                    .filter_map(|id| known.get(id).cloned())
                    .collect(),
            }
        })
        .collect())
}

/// Apply a choice to an entry that was matched as `found`.
pub async fn choose(
    pool: &PgPool,
    account: Uuid,
    item: &mut Item,
    found: &Match,
    choice: Choice,
) -> anyhow::Result<()> {
    match choice {
        Choice::Entity { entity_id } => {
            let known = matching::titles(pool, account, &[entity_id]).await?;
            if known
                .get(&entity_id)
                .is_none_or(|title| title.kind != item.entry.kind)
            {
                return Err(Stop("not_found").into());
            }
            item.entity = Some(entity_id);
            item.state = State::Found;
            item.proof = Some(Proof::Hand);
        }
        Choice::LeftOut {} => {
            item.entity = None;
            item.state = State::LeftOut;
            item.proof = Some(Proof::Hand);
        }
        Choice::Automatic {} => *item = Item::new(item.entry.clone(), found),
    }
    Ok(())
}

// Folders.

pub async fn roots(pool: &PgPool, server: Uuid) -> sqlx::Result<Vec<Root>> {
    let rows: Vec<(String, Uuid)> = sqlx::query_as(
        "SELECT remote_root,library_path_id FROM service_roots WHERE server_id=$1 AND by_hand",
    )
    .bind(server)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(remote_root, library_path_id)| Root {
            remote_root,
            library_path_id,
        })
        .collect())
}

/// Keep what the paths of a read showed about the folders.
pub async fn save_roots(pool: &PgPool, server: Uuid, seen: &[Seen]) -> sqlx::Result<()> {
    let mut agreed: HashMap<&Root, (i32, &(String, String))> = HashMap::new();
    for found in seen {
        agreed.entry(&found.root).or_insert((0, &found.example)).0 += 1;
    }
    for (root, (entries, example)) in agreed {
        if root.remote_root.len() > 2500 {
            continue;
        }
        // One agreeing name could be chance.
        if entries < 2 {
            continue;
        }
        sqlx::query(
            "INSERT INTO service_roots
                (server_id,remote_root,library_path_id,agreed,example_remote,example_local)
             VALUES($1,$2,$3,$4,$5,$6)
             ON CONFLICT(server_id,remote_root,library_path_id) DO UPDATE SET
                agreed=greatest(service_roots.agreed,excluded.agreed),
                example_remote=excluded.example_remote,example_local=excluded.example_local",
        )
        .bind(server)
        .bind(if root.remote_root.is_empty() {
            "/"
        } else {
            &root.remote_root
        })
        .bind(root.library_path_id)
        .bind(entries)
        .bind(&example.0)
        .bind(&example.1)
        .execute(pool)
        .await?;
    }
    Ok(())
}

// The stored state.

#[derive(sqlx::FromRow)]
struct Stored {
    position: i32,
    remote_item: Option<String>,
    remote_entry: Option<String>,
    entity_id: Option<Uuid>,
    kind: Option<String>,
    title: String,
    artist: String,
    album: String,
    season_number: Option<i32>,
    episode_number: Option<i32>,
    duration_ms: Option<i64>,
    path: Option<String>,
    size_bytes: Option<i64>,
    mbid: Option<Uuid>,
    imdb: Option<String>,
    tmdb: Option<String>,
    tvdb: Option<String>,
    state: String,
    proof: Option<String>,
}

impl Stored {
    fn item(self) -> (usize, Item) {
        let item = Item {
            entry: Entry {
                item: self.remote_item.unwrap_or_default(),
                entry: self.remote_entry,
                kind: match self.kind.as_deref() {
                    Some("movie") => "movie",
                    Some("episode") => "episode",
                    _ => "track",
                },
                title: self.title,
                artist: self.artist,
                album: self.album,
                season_number: self.season_number,
                episode_number: self.episode_number,
                duration_ms: self.duration_ms,
                path: self.path,
                size_bytes: self.size_bytes,
                mbid: self.mbid,
                imdb: self.imdb,
                tmdb: self.tmdb,
                tvdb: self.tvdb,
            },
            entity: self.entity_id,
            state: State::parse(&self.state),
            proof: self.proof.as_deref().and_then(Proof::parse),
        };
        (self.position as usize, item)
    }
}

pub async fn load_items(conn: &mut PgConnection, link: Uuid) -> sqlx::Result<Vec<(usize, Item)>> {
    let rows: Vec<Stored> = sqlx::query_as(
        "SELECT position,remote_item,remote_entry,entity_id,kind,title,artist,album,
            season_number,episode_number,duration_ms,path,size_bytes,mbid,imdb,tmdb,tvdb,state,proof
         FROM list_link_items WHERE link_id=$1 ORDER BY position",
    )
    .bind(link)
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().map(Stored::item).collect())
}

pub(super) async fn save_items(
    conn: &mut PgConnection,
    link: Uuid,
    items: &[Item],
) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM list_link_items WHERE link_id=$1")
        .bind(link)
        .execute(&mut *conn)
        .await?;
    for (batch, items) in items.chunks(1_000).enumerate() {
        let mut query = sqlx::QueryBuilder::new(
            "INSERT INTO list_link_items (link_id,position,remote_item,remote_entry,entity_id,kind,
                title,artist,album,season_number,episode_number,duration_ms,path,size_bytes,mbid,
                imdb,tmdb,tvdb,state,proof) ",
        );
        query.push_values(items.iter().enumerate(), |mut row, (at, item)| {
            let entry = &item.entry;
            row.push_bind(link)
                .push_bind((batch * 1_000 + at) as i32)
                .push_bind(entry.item.clone())
                .push_bind(entry.entry.clone())
                .push_bind(item.entity)
                .push_bind(entry.kind)
                .push_bind(entry.title.clone())
                .push_bind(entry.artist.clone())
                .push_bind(entry.album.clone())
                .push_bind(entry.season_number)
                .push_bind(entry.episode_number)
                .push_bind(entry.duration_ms)
                .push_bind(entry.path.clone())
                .push_bind(entry.size_bytes)
                .push_bind(entry.mbid)
                .push_bind(entry.imdb.clone())
                .push_bind(entry.tmdb.clone())
                .push_bind(entry.tvdb.clone())
                .push_bind(item.state.name())
                .push_bind(item.proof.map(Proof::name));
        });
        query.build().execute(&mut *conn).await?;
    }
    Ok(())
}

pub(super) async fn members(conn: &mut PgConnection, list: Uuid) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT entity_id FROM list_items WHERE origin='saved' AND list_id=$1 ORDER BY position,id",
    )
    .bind(list)
    .fetch_all(conn)
    .await
}

/// Write the songs of a list, if they differ from what it holds.
pub(super) async fn write_songs(
    conn: &mut PgConnection,
    account: Uuid,
    list: Uuid,
    before: &[Uuid],
    songs: &[Uuid],
) -> sqlx::Result<()> {
    if before == songs {
        return Ok(());
    }
    sqlx::query("DELETE FROM list_items WHERE origin='saved' AND list_id=$1")
        .bind(list)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "INSERT INTO list_items(origin,id,queue_removed,queue_shuffle_added,queue_dj_added,list_id,entity_id,position)
         SELECT 'saved',uuidv7(),false,false,false,$1,song,ordinality-1 FROM unnest($2::uuid[]) WITH ORDINALITY AS w(song,ordinality)",
    )
    .bind(list)
    .bind(songs)
    .execute(&mut *conn)
    .await?;
    sqlx::query("UPDATE lists SET updated_at=clock_timestamp() WHERE origin='saved' AND id=$1")
        .bind(list)
        .execute(&mut *conn)
        .await?;
    sqlx::query("UPDATE accounts SET profile_revision=profile_revision+1 WHERE id=$1")
        .bind(account)
        .execute(&mut *conn)
        .await?;
    crate::http::shared_playlist_synced(conn, list).await
}

pub(super) async fn lock_account(conn: &mut PgConnection, account: Uuid) -> sqlx::Result<()> {
    sqlx::query("SELECT FROM accounts WHERE id=$1 FOR NO KEY UPDATE")
        .bind(account)
        .execute(conn)
        .await?;
    Ok(())
}

/// Where an entry goes that follows these songs. A title can stand in a list
/// twice, so the songs are walked in order.
fn after(songs: &[Uuid], before: impl Iterator<Item = Uuid>) -> usize {
    let mut place = 0;
    for song in before {
        if let Some(at) = songs[place..].iter().position(|&held| held == song) {
            place += at + 1;
        }
    }
    place
}

// The playlist page.

/// An entry of a linked list that has no song here, shown in its place.
#[derive(Serialize, JsonSchema, Clone, Debug)]
#[schemars(rename = "PlaylistMissingRow")]
pub struct MissingRow {
    /// The song that it comes after. Null before the first one.
    pub after_item_id: Option<Uuid>,
    position: i32,
    title: String,
    artist: String,
    album: String,
    duration_ms: Option<i64>,
    /// `missing` or `unsure`.
    state: &'static str,
}

pub async fn is_linked(pool: &PgPool, account: Uuid, list: Uuid) -> sqlx::Result<bool> {
    Ok(link_of(&mut *pool.acquire().await?, account, list)
        .await?
        .is_some())
}

/// The entries without a song, each after the nearest song before it that the
/// list shows. `shown` are the songs of the whole list that the account sees.
pub async fn missing_rows(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
    shown: &HashSet<Uuid>,
) -> anyhow::Result<Vec<MissingRow>> {
    let Some(link) = link_of(&mut *pool.acquire().await?, account, list).await? else {
        return Ok(Vec::new());
    };
    let mut after = None;
    let mut missing = Vec::new();
    for (position, item) in stored(pool, account, &link).await? {
        let state = match item.state {
            State::Missing => "missing",
            State::Unsure => "unsure",
            _ => {
                after = item.held().filter(|song| shown.contains(song)).or(after);
                continue;
            }
        };
        missing.push(MissingRow {
            after_item_id: after,
            position: position as i32,
            title: item.entry.title,
            artist: item.entry.artist,
            album: item.entry.album,
            duration_ms: item.entry.duration_ms,
            state,
        });
    }
    Ok(missing)
}

// Runs into lists.

/// Where a run puts a list.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
#[schemars(rename = "ImportTarget")]
pub enum Target {
    New { op_id: Uuid, name: Option<String> },
    ListId(Uuid),
}

#[derive(sqlx::FromRow, Clone)]
pub(super) struct Link {
    pub(super) id: Uuid,
    pub(super) list_id: Uuid,
    pub(super) connection_id: Uuid,
    pub(super) remote_id: String,
    pub(super) direction: String,
    pub(super) generated: bool,
    pub(super) remote_name: String,
    pub(super) synced_at: Option<DateTime<Utc>>,
    pub(super) attempted_at: Option<DateTime<Utc>>,
    pub(super) error: Option<String>,
    pub(super) waiting: Option<String>,
    pub(super) waiting_token: Option<Uuid>,
    pub(super) waiting_added: Option<i32>,
    pub(super) waiting_removed: Option<i32>,
    pub(super) service: String,
}

macro_rules! link {
    ($condition:literal) => {
        concat!(
            "SELECT k.id,k.list_id,k.connection_id,k.remote_id,k.direction,k.generated,
                k.remote_name,k.synced_at,k.attempted_at,k.error,k.waiting,k.waiting_token,
                k.waiting_added,k.waiting_removed,c.service
             FROM list_links k JOIN service_connections c ON c.id=k.connection_id
             JOIN lists owned ON owned.origin='saved' AND owned.id=k.list_id ",
            $condition
        )
    };
}

async fn link_of(conn: &mut PgConnection, account: Uuid, list: Uuid) -> sqlx::Result<Option<Link>> {
    sqlx::query_as(link!("WHERE k.list_id=$1 AND owned.account_id=$2"))
        .bind(list)
        .bind(account)
        .fetch_optional(conn)
        .await
}

/// Whether a write of this link stopped halfway.
pub(super) async fn unfinished(conn: impl sqlx::PgExecutor<'_>, link: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT FROM list_links WHERE id=$1 AND plan IS NOT NULL)")
        .bind(link)
        .fetch_one(conn)
        .await
}

/// The link of an account's own list, or `not_linked`.
pub(super) async fn of_owner(pool: &PgPool, account: Uuid, list: Uuid) -> anyhow::Result<Link> {
    let mut conn = pool.acquire().await?;
    owned(&mut conn, account, list).await?;
    Ok(link_of(&mut conn, account, list)
        .await?
        .ok_or(Stop("not_linked"))?)
}

/// Keep a run waiting for a person. `state` names exactly what waits. Without
/// it the same counts keep the token, so what a person saw stays valid.
pub(super) async fn wait(
    conn: impl sqlx::PgExecutor<'_>,
    link: Uuid,
    reason: &str,
    added: usize,
    removed: usize,
    remote: &Playlist,
    state: Option<Uuid>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE list_links SET waiting=$2,
            waiting_token=coalesce($7,CASE WHEN waiting=$2 AND waiting_added=$3
                AND waiting_removed=$4 AND remote_changed_at IS NOT DISTINCT FROM $5
                THEN waiting_token ELSE $6 END),
            waiting_added=$3,waiting_removed=$4,remote_changed_at=$5,
            attempted_at=clock_timestamp(),error=NULL WHERE id=$1",
    )
    .bind(link)
    .bind(reason)
    .bind(added as i32)
    .bind(removed as i32)
    .bind(remote.changed_at)
    .bind(Uuid::new_v4())
    .bind(state)
    .execute(conn)
    .await?;
    Ok(())
}

/// The list here of an account, or `not_found`.
async fn owned(conn: &mut PgConnection, account: Uuid, list: Uuid) -> anyhow::Result<bool> {
    let smart: Option<bool> = sqlx::query_scalar(
        "SELECT rules IS NOT NULL FROM lists
         WHERE origin='saved' AND id=$1 AND account_id=$2 AND type IN ('playlist','list')",
    )
    .bind(list)
    .bind(account)
    .fetch_optional(conn)
    .await?;
    Ok(smart.ok_or(Stop("not_found"))?)
}

/// A name that no other list of this kind has.
async fn free_name(
    conn: &mut PgConnection,
    account: Uuid,
    kind: &str,
    wanted: &str,
) -> sqlx::Result<String> {
    let wanted: String = wanted
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(112)
        .collect();
    let base = if wanted.is_empty() || wanted.eq_ignore_ascii_case("loved songs") {
        "Imported playlist".to_owned()
    } else {
        wanted
    };
    let mut name = base.clone();
    for number in 2.. {
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM lists WHERE origin='saved' AND account_id=$1 AND type=$2 AND lower(name)=lower($3))",
        )
        .bind(account)
        .bind(kind)
        .bind(&name)
        .fetch_one(&mut *conn)
        .await?;
        if !taken {
            break;
        }
        name = format!("{base} ({number})");
    }
    Ok(name)
}

/// The list that a new run writes into: the one of the link, or the target.
async fn target_list(
    conn: &mut PgConnection,
    account: Uuid,
    connection: Uuid,
    remote: &Playlist,
    target: Option<&Target>,
) -> anyhow::Result<(Uuid, Option<Link>)> {
    let linked: Option<Link> = sqlx::query_as(link!(
        "WHERE k.connection_id=$1 AND k.remote_id=$2 AND owned.account_id=$3"
    ))
    .bind(connection)
    .bind(&remote.id)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(link) = linked {
        return match target {
            Some(Target::ListId(list)) if *list != link.list_id => {
                Err(Stop("linked_elsewhere").into())
            }
            _ => Ok((link.list_id, Some(link))),
        };
    }
    match target.ok_or(Stop("invalid_input"))? {
        Target::ListId(list) => {
            if owned(conn, account, *list).await? {
                return Err(Stop("smart_playlist").into());
            }
            match link_of(conn, account, *list).await? {
                // What an earlier file said gives way to the new source.
                Some(link) if link.service == connect::FILE => {
                    sqlx::query("DELETE FROM list_links WHERE id=$1")
                        .bind(link.id)
                        .execute(&mut *conn)
                        .await?;
                }
                Some(_) => return Err(Stop("linked_elsewhere").into()),
                None => {}
            }
            Ok((*list, None))
        }
        Target::New { op_id, name } => {
            if op_id.is_nil() {
                return Err(Stop("invalid_input").into());
            }
            // Songs make a playlist, movies and episodes a list.
            let kind = if remote.kind == "audio" {
                "playlist"
            } else {
                "list"
            };
            let name =
                free_name(conn, account, kind, name.as_deref().unwrap_or(&remote.name)).await?;
            let created = sqlx::query(
                "INSERT INTO lists(origin,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,id,account_id,type,name) VALUES ('saved',false,'off',false,now(),'{}',false,$1,$2,$3,$4)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(op_id)
            .bind(account)
            .bind(kind)
            .bind(name)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            if created == 0 {
                return Err(Stop("op_id_used").into());
            }
            sqlx::query("UPDATE accounts SET profile_revision=profile_revision+1 WHERE id=$1")
                .bind(account)
                .execute(conn)
                .await?;
            Ok((*op_id, None))
        }
    }
}

/// How a run may write.
#[derive(Clone, Copy, PartialEq)]
pub enum Consent {
    /// A removal that is large waits.
    Ask,
    /// A person accepted this state.
    Given,
}

/// Write a whole read list into its list here, in one transaction. `items` are
/// the entries with the title matched for each.
pub async fn apply(
    pool: &PgPool,
    account: Uuid,
    connection: Uuid,
    remote: &Playlist,
    items: Vec<Item>,
    target: Option<&Target>,
    consent: Consent,
) -> anyhow::Result<Uuid> {
    let mut tx = pool.begin().await?;
    lock_account(&mut tx, account).await?;
    let (list, link) = target_list(&mut tx, account, connection, remote, target).await?;
    // A list that is also written, or has a write to finish, has its own run.
    if let Some(link) = &link
        && (link.direction == "both" || unfinished(&mut *tx, link.id).await?)
    {
        return Err(Stop("writing_on").into());
    }
    let base: Vec<Item> = match &link {
        Some(link) => load_items(&mut tx, link.id)
            .await?
            .into_iter()
            .map(|(_, item)| item)
            .collect(),
        None => Vec::new(),
    };
    let local = members(&mut tx, list).await?;
    let emptied = items.is_empty() && base.iter().any(|item| item.held().is_some());
    let merged = merge::merge(&base, &local, items);
    if let Some(link) = &link
        && consent == Consent::Ask
        && (emptied || merged.large_removal(local.len()))
    {
        let reason = if emptied {
            "empty_answer"
        } else {
            "large_removal"
        };
        wait(
            &mut *tx,
            link.id,
            reason,
            merged.added,
            merged.removed,
            remote,
            None,
        )
        .await?;
        tx.commit().await?;
        return Ok(list);
    }
    write_songs(&mut tx, account, list, &local, &merged.songs).await?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO list_links
            (list_id,connection_id,remote_id,direction,generated,remote_name,remote_changed_at,
             synced_at,attempted_at)
         VALUES($1,$2,$3,'in',$4,$5,$6,clock_timestamp(),clock_timestamp())
         ON CONFLICT(list_id) DO UPDATE SET generated=excluded.generated,
            remote_name=excluded.remote_name,remote_changed_at=excluded.remote_changed_at,
            synced_at=excluded.synced_at,attempted_at=excluded.attempted_at,error=NULL,
            waiting=NULL,waiting_token=NULL,waiting_added=NULL,waiting_removed=NULL
         RETURNING id",
    )
    .bind(list)
    .bind(connection)
    .bind(&remote.id)
    .bind(remote.smart)
    .bind(&remote.name)
    .bind(remote.changed_at)
    .fetch_one(&mut *tx)
    .await?;
    save_items(&mut tx, id, &merged.items).await?;
    tx.commit().await?;
    Ok(list)
}

/// Read one list of the server and match its entries.
async fn read_matched(
    pool: &PgPool,
    account: Uuid,
    opened: &connect::Opened,
    remote_id: &str,
    catalog: &mut Option<Catalog>,
) -> anyhow::Result<(Playlist, Vec<Item>)> {
    let (remote, entries) = opened.server.read(remote_id, &|_, _| Ok(())).await?;
    let roots = roots(pool, opened.server_id).await?;
    let (matches, seen) = matching::find_with(pool, account, &entries, &roots, catalog).await?;
    save_roots(pool, opened.server_id, &seen).await?;
    let items = entries
        .into_iter()
        .zip(&matches)
        .map(|(entry, found)| Item::new(entry, found))
        .collect();
    Ok((remote, items))
}

/// Read a linked list again and write what changed.
pub async fn run(pool: &PgPool, account: Uuid, list: Uuid, consent: Consent) -> anyhow::Result<()> {
    run_with(pool, account, list, consent, &mut None).await
}

/// As `run`, one of several lists of the account in a round.
pub async fn run_with(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
    consent: Consent,
    catalog: &mut Option<Catalog>,
) -> anyhow::Result<()> {
    let link = {
        let mut conn = pool.acquire().await?;
        owned(&mut conn, account, list).await?;
        link_of(&mut conn, account, list)
            .await?
            .ok_or(Stop("not_linked"))?
    };
    let result = async {
        if link.direction == "both" || unfinished(pool, link.id).await? {
            return super::write::sync(pool, account, list, None)
                .await
                .map(drop);
        }
        let opened = connect::open(pool, account).await?;
        if opened.id != link.connection_id {
            return Err(Stop("not_linked").into());
        }
        let (remote, items) =
            read_matched(pool, account, &opened, &link.remote_id, catalog).await?;
        connect::note(pool, opened.id, None).await?;
        apply(pool, account, opened.id, &remote, items, None, consent).await?;
        Ok(())
    }
    .await;
    if let Err(error) = result {
        let code = error
            .downcast_ref::<Stop>()
            .map_or("sync_failed", |stop| stop.0);
        sqlx::query("UPDATE list_links SET attempted_at=clock_timestamp(),error=$2 WHERE id=$1")
            .bind(link.id)
            .bind(code)
            .execute(pool)
            .await?;
        if matches!(
            code,
            "sync_failed" | "not_connected" | "not_linked" | "busy"
        ) {
            return Err(error);
        }
    }
    Ok(())
}

/// Accept or refuse exactly the state that was shown.
pub async fn decide(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
    token: Uuid,
    accept: bool,
) -> anyhow::Result<()> {
    let link = {
        let mut conn = pool.acquire().await?;
        owned(&mut conn, account, list).await?;
        link_of(&mut conn, account, list)
            .await?
            .ok_or(Stop("not_linked"))?
    };
    if link.waiting_token != Some(token) {
        return Err(Stop("changed").into());
    }
    // A write that cannot go on can only be given up.
    if unfinished(pool, link.id).await? {
        if accept {
            return Err(Stop("remote_changed").into());
        }
        return super::write::stop(pool, account, list).await;
    }
    if link.direction == "both" {
        return super::write::decide(pool, account, list, token, accept).await;
    }
    if !accept {
        // Nothing is written. The next change there asks again.
        sqlx::query(
            "UPDATE list_links SET waiting=NULL,waiting_token=NULL,waiting_added=NULL,
                waiting_removed=NULL WHERE id=$1",
        )
        .bind(link.id)
        .execute(pool)
        .await?;
        return Ok(());
    }
    let opened = connect::open(pool, account).await?;
    let (remote, items) = read_matched(pool, account, &opened, &link.remote_id, &mut None).await?;
    let base: Vec<Item> = load_items(&mut *pool.acquire().await?, link.id)
        .await?
        .into_iter()
        .map(|(_, item)| item)
        .collect();
    let local = members(&mut *pool.acquire().await?, list).await?;
    let emptied = items.is_empty() && base.iter().any(|item| item.held().is_some());
    let merged = merge::merge(&base, &local, items.clone());
    let reason = if emptied {
        "empty_answer"
    } else {
        "large_removal"
    };
    let same = link.waiting.as_deref() == Some(reason)
        && link.waiting_removed == Some(merged.removed as i32)
        && link.waiting_added == Some(merged.added as i32);
    // What changed since is shown again, with a new token.
    let consent = if same { Consent::Given } else { Consent::Ask };
    apply(pool, account, opened.id, &remote, items, None, consent).await?;
    if same {
        Ok(())
    } else {
        Err(Stop("changed").into())
    }
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ListLinkWaiting")]
struct Waiting {
    /// `large_removal`, `empty_answer` or `remote_changed`: a write stopped
    /// halfway and the playlist was changed since. It can only be refused.
    reason: String,
    token: Uuid,
    added: i32,
    removed: i32,
    /// The entries of the list here now.
    entries: i64,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ListLink")]
pub struct Status {
    /// `plex`, `listenbrainz`, or `file` for a list that came from a file.
    pub service: String,
    /// `in` or `both`.
    direction: String,
    remote_id: String,
    remote_name: String,
    /// Made by the service or by rules there.
    generated: bool,
    synced_at: Option<DateTime<Utc>>,
    attempted_at: Option<DateTime<Utc>>,
    /// Why the last run stopped.
    error: Option<String>,
    found: usize,
    unsure: usize,
    missing: usize,
    left_out: usize,
    waiting: Option<Waiting>,
    /// Since when what the playlist held there is kept, to put it back.
    original_at: Option<DateTime<Utc>>,
}

/// The stored rows of a linked list, with candidates for the unsure ones.
async fn stored(pool: &PgPool, account: Uuid, link: &Link) -> anyhow::Result<Vec<(usize, Item)>> {
    let mut items = load_items(&mut *pool.acquire().await?, link.id).await?;
    // A title that was deleted or closed counts as missing.
    let ids: Vec<Uuid> = items.iter().filter_map(|(_, item)| item.held()).collect();
    let seen: HashSet<Uuid> = matching::titles(pool, account, &ids)
        .await?
        .into_keys()
        .collect();
    for (_, item) in &mut items {
        if matches!(item.state, State::Found | State::AddedHere)
            && item.held().is_none_or(|id| !seen.contains(&id))
        {
            item.state = State::Missing;
        }
    }
    Ok(items)
}

pub async fn status(pool: &PgPool, account: Uuid, list: Uuid) -> anyhow::Result<Option<Status>> {
    let link = {
        let mut conn = pool.acquire().await?;
        owned(&mut conn, account, list).await?;
        link_of(&mut conn, account, list).await?
    };
    let Some(link) = link else {
        return Ok(None);
    };
    let items = stored(pool, account, &link).await?;
    let count = |state| items.iter().filter(|(_, item)| item.state == state).count();
    let waiting = match (&link.waiting, link.waiting_token) {
        (Some(reason), Some(token)) => Some(Waiting {
            reason: reason.clone(),
            token,
            added: link.waiting_added.unwrap_or(0),
            removed: link.waiting_removed.unwrap_or(0),
            entries: sqlx::query_scalar(
                "SELECT count(*) FROM list_items WHERE origin='saved' AND list_id=$1",
            )
            .bind(list)
            .fetch_one(pool)
            .await?,
        }),
        _ => None,
    };
    let original_at = sqlx::query_scalar(
        "SELECT o.taken_at FROM service_originals o
         JOIN service_connections c ON c.server_id=o.server_id AND c.account_id=o.account_id
         WHERE c.id=$1 AND o.account_id=$2 AND o.remote_id=$3",
    )
    .bind(link.connection_id)
    .bind(account)
    .bind(&link.remote_id)
    .fetch_optional(pool)
    .await?;
    Ok(Some(Status {
        original_at,
        found: count(State::Found) + count(State::AddedHere),
        unsure: count(State::Unsure),
        missing: count(State::Missing),
        left_out: count(State::LeftOut),
        waiting,
        service: link.service,
        direction: link.direction,
        remote_id: link.remote_id,
        remote_name: link.remote_name,
        generated: link.generated,
        synced_at: link.synced_at,
        attempted_at: link.attempted_at,
        error: link.error,
    }))
}

/// The candidates of unsure entries, matched again from what was stored.
async fn candidates(
    pool: &PgPool,
    account: Uuid,
    link: &Link,
    items: &[(usize, Item)],
    catalog: &mut Option<Catalog>,
) -> anyhow::Result<Vec<Match>> {
    let entries: Vec<Entry> = items.iter().map(|(_, item)| item.entry.clone()).collect();
    let server: Option<Uuid> =
        sqlx::query_scalar("SELECT server_id FROM service_connections WHERE id=$1")
            .bind(link.connection_id)
            .fetch_one(pool)
            .await?;
    let roots = match server {
        Some(server) => roots(pool, server).await?,
        None => Vec::new(),
    };
    Ok(
        matching::find_with(pool, account, &entries, &roots, catalog)
            .await?
            .0,
    )
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ImportRows")]
pub struct Rows {
    pub total: usize,
    pub offset: usize,
    pub items: Vec<Row>,
}

pub async fn read_rows(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
    filter: Option<Filter>,
    offset: usize,
    limit: usize,
) -> anyhow::Result<Rows> {
    let link = {
        let mut conn = pool.acquire().await?;
        owned(&mut conn, account, list).await?;
        link_of(&mut conn, account, list)
            .await?
            .ok_or(Stop("not_found"))?
    };
    let mut items = stored(pool, account, &link).await?;
    items.retain(|(_, item)| filter.is_none_or(|filter| filter.takes(item.state)));
    let total = items.len();
    let page: Vec<(usize, Item)> = items.into_iter().skip(offset).take(limit).collect();
    let unsure: Vec<(usize, Item)> = page
        .iter()
        .filter(|(_, item)| item.state == State::Unsure)
        .cloned()
        .collect();
    let mut found: HashMap<usize, Vec<Uuid>> = HashMap::new();
    if !unsure.is_empty() {
        for ((position, _), matched) in unsure
            .iter()
            .zip(candidates(pool, account, &link, &unsure, &mut None).await?)
        {
            if let Match::Unsure(ids) = matched {
                found.insert(*position, ids);
            }
        }
    }
    let page: Vec<(usize, Item, Vec<Uuid>)> = page
        .into_iter()
        .map(|(position, item)| {
            let ids = found.remove(&position).unwrap_or_default();
            (position, item, ids)
        })
        .collect();
    Ok(Rows {
        total,
        offset,
        items: rows(pool, account, &page).await?,
    })
}

/// Choose for one stored entry, and put the list in order with it.
pub async fn choose_stored(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
    position: usize,
    choice: Choice,
) -> anyhow::Result<Row> {
    let link = {
        let mut conn = pool.acquire().await?;
        owned(&mut conn, account, list).await?;
        link_of(&mut conn, account, list)
            .await?
            .ok_or(Stop("not_found"))?
    };
    let items = load_items(&mut *pool.acquire().await?, link.id).await?;
    let (_, mut item) = items
        .iter()
        .find(|(at, _)| *at == position)
        .cloned()
        .ok_or(Stop("not_found"))?;
    let found = match choice {
        Choice::Automatic {} => {
            candidates(pool, account, &link, &[(position, item.clone())], &mut None)
                .await?
                .pop()
                .unwrap_or_default()
        }
        _ => Match::Missing,
    };
    let old = item.held();
    choose(pool, account, &mut item, &found, choice).await?;

    let mut tx = pool.begin().await?;
    lock_account(&mut tx, account).await?;
    let local = members(&mut tx, list).await?;
    let mut songs = local.clone();
    // The entry's own song leaves its place, and the new one takes it.
    let at = old.and_then(|old| songs.iter().position(|&song| song == old));
    if let Some(at) = at {
        songs.remove(at);
    }
    if let Some(new) = item.held() {
        // Else after the songs of the entries before it.
        let place = at.unwrap_or_else(|| {
            let before = items.iter().filter(|(other, _)| *other < position);
            after(&songs, before.filter_map(|(_, other)| other.held()))
        });
        songs.insert(place, new);
    }
    write_songs(&mut tx, account, list, &local, &songs).await?;
    sqlx::query(
        "UPDATE list_link_items SET entity_id=$3,state=$4,proof=$5 WHERE link_id=$1 AND position=$2",
    )
    .bind(link.id)
    .bind(position as i32)
    .bind(item.entity)
    .bind(item.state.name())
    .bind(item.proof.map(Proof::name))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let ids = match found {
        Match::Unsure(ids) => ids,
        _ => Vec::new(),
    };
    rows(pool, account, &[(position, item, ids)])
        .await?
        .pop()
        .ok_or_else(|| Stop("not_found").into())
}

/// Stop following. Both lists stay as they are.
pub async fn unlink(pool: &PgPool, account: Uuid, list: Uuid) -> anyhow::Result<()> {
    owned(&mut *pool.acquire().await?, account, list).await?;
    sqlx::query("DELETE FROM list_links WHERE list_id=$1")
        .bind(list)
        .execute(pool)
        .await?;
    Ok(())
}

/// Look at the missing entries again, without asking the other service. A title
/// that has arrived takes its place in the list.
pub async fn fill_missing(pool: &PgPool) -> anyhow::Result<()> {
    let links: Vec<Link> = sqlx::query_as(link!(
        "JOIN accounts a ON a.id=owned.account_id AND NOT a.disabled
         WHERE c.service IN ('plex','file') AND k.waiting IS NULL
           AND k.plan IS NULL
           AND EXISTS (SELECT FROM list_link_items i WHERE i.link_id=k.id
             AND (i.state='missing' OR (i.state='found' AND i.entity_id IS NULL)))"
    ))
    .fetch_all(pool)
    .await?;
    // The songs that are new since the last look, read once for each account.
    let mut looks: HashMap<Uuid, (Option<Catalog>, Look)> = HashMap::new();
    for link in links {
        let account: Uuid =
            sqlx::query_scalar("SELECT account_id FROM lists WHERE origin='saved' AND id=$1")
                .bind(link.list_id)
                .fetch_one(pool)
                .await?;
        let catalog = match looks.entry(account) {
            std::collections::hash_map::Entry::Occupied(look) => &mut look.into_mut().0,
            std::collections::hash_map::Entry::Vacant(look) => {
                &mut look.insert(new_songs(pool, account).await?).0
            }
        };
        let items = load_items(&mut *pool.acquire().await?, link.id).await?;
        let lost: Vec<(usize, Item)> = items
            .iter()
            .filter(|(_, item)| {
                item.state == State::Missing || item.state == State::Found && item.entity.is_none()
            })
            .cloned()
            .collect();
        let matched = candidates(pool, account, &link, &lost, catalog).await?;
        let new: HashMap<usize, (Uuid, Proof)> = lost
            .iter()
            .zip(&matched)
            .filter_map(|((position, _), found)| match found {
                Match::Found(id, proof) => Some((*position, (*id, *proof))),
                _ => None,
            })
            .collect();
        if new.is_empty() {
            continue;
        }
        let mut tx = pool.begin().await?;
        lock_account(&mut tx, account).await?;
        let local = members(&mut tx, link.list_id).await?;
        let mut songs = local.clone();
        let mut before = Vec::new();
        for (position, item) in &items {
            if let Some(&(song, proof)) = new.get(position) {
                let place = after(&songs, before.iter().copied());
                songs.insert(place, song);
                before.push(song);
                sqlx::query(
                    "UPDATE list_link_items SET entity_id=$3,state='found',proof=$4
                     WHERE link_id=$1 AND position=$2",
                )
                .bind(link.id)
                .bind(*position as i32)
                .bind(song)
                .bind(proof.name())
                .execute(&mut *tx)
                .await?;
            } else if let Some(song) = item.held() {
                before.push(song);
            }
        }
        write_songs(&mut tx, account, link.list_id, &local, &songs).await?;
        tx.commit().await?;
    }
    for (account, (_, look)) in looks {
        sqlx::query(
            "INSERT INTO config(account_id,key,value) VALUES($1,$2,$3)
             ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value",
        )
        .bind(account)
        .bind(LOOKED)
        .bind(format!("{}|{}|{}", look.upto, look.open, look.all_at))
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// The account's `config` key: up to which song missing entries were looked for,
/// what was open to the account then, and when all songs were last looked at.
const LOOKED: &str = "playlist_songs_looked";
/// A song may get its names this long after it was made.
const NAMED_WITHIN: i64 = 24 * 60 * 60;
/// All songs are looked through again after this long, for one that got its
/// right names late or came back under its old ID.
const ALL_AGAIN: i64 = 7 * 24 * 60 * 60;

struct Look {
    upto: Uuid,
    open: String,
    /// In milliseconds since 1970.
    all_at: i64,
}

/// The songs to look through. A part of them is enough: a missing entry was
/// compared with every song there was at the last look, so only those added
/// since can answer it. All of them the first time, when what is open to the
/// account has changed, and once a week.
async fn new_songs(pool: &PgPool, account: Uuid) -> anyhow::Result<(Option<Catalog>, Look)> {
    // An ID of a song begins with the time it was made.
    let at = |time: i64| Uuid::from_u128((time.max(0) as u128) << 80);
    let now = Utc::now().timestamp_millis();
    let (open, stored): (String, Option<String>) = sqlx::query_as(
        "SELECT md5(concat_ws('|',(SELECT string_agg(l.id::text,',' ORDER BY l.id)
                FROM library_access g JOIN libraries l ON l.id=g.library_id
                    AND l.removed_at IS NULL
                WHERE g.account_id=a.id),a.max_age,a.show_unrated)),
            (SELECT value FROM config WHERE account_id=a.id AND key=$2)
         FROM accounts a WHERE a.id=$1",
    )
    .bind(account)
    .bind(LOOKED)
    .fetch_one(pool)
    .await?;
    let last = stored.as_deref().and_then(|stored| {
        let mut parts = stored.split('|');
        let upto: Uuid = parts.next()?.parse().ok()?;
        let was = parts.next()?;
        let all_at: i64 = parts.next()?.parse().ok()?;
        (was == open && now - all_at < ALL_AGAIN * 1000).then_some((upto, all_at))
    });
    let (after, all_at) = last.map_or((Uuid::nil(), now), |(upto, all_at)| {
        let upto = (upto.as_u128() >> 80) as i64;
        (at(upto - NAMED_WITHIN * 1000), all_at)
    });
    let catalog = Catalog::read_between(pool, account, after, Uuid::max(), Duration::ZERO).await?;
    let look = Look {
        upto: at(now),
        open,
        all_at,
    };
    Ok((Some(catalog), look))
}
