//! Playlists that stay equal to, or follow, a ListenBrainz playlist.
//!
//! The link keeps the songs of the last sync. A side that did not change since
//! then takes the changes of the other side, removals included. When both
//! changed, the result is the local order with the remote additions, and nothing
//! is removed. A song that one side cannot hold stays on the other side. A
//! followed playlist is only read.
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use history::{Catalog, Heard, Stop};
use reqwest::Method;

use super::*;

const PLAYLIST: &str = "https://listenbrainz.org/playlist/";
const RECORDING: &str = "https://musicbrainz.org/recording/";
const EXTENSION: &str = "https://musicbrainz.org/doc/jspf#playlist";
const MAX_PAGE: usize = 8 << 20;
/// The most recordings that one `item/add` accepts.
const ADD: usize = 100;
/// The longest playlist that is read, so a sync never writes a partial copy.
const MAX_TRACKS: usize = 10_000;
/// How often an unchanged link reads the service.
const INTERVAL_MINUTES: i32 = 15;

/// Why a sync stopped, when it has a public reason.
pub(crate) fn code(error: &anyhow::Error) -> Option<&'static str> {
    error.downcast_ref::<Stop>().map(|stop| stop.0)
}

/// One read or change of the service, repeated while it asks for a pause.
async fn api(token: &Token, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
    for _ in 0..5 {
        let mut call = request(method.clone(), path, token).map_err(|_| Stop("token_refused"))?;
        if let Some(body) = body {
            call = call.json(body);
        }
        let mut response = call.send().await.map_err(|_| Stop("service_unavailable"))?;
        let pause = reset_in(&response);
        match response.status().as_u16() {
            200 => {}
            400 => return Err(Stop("remote_rejected").into()),
            401 => return Err(Stop("token_refused").into()),
            403 => return Err(Stop("remote_forbidden").into()),
            404 => return Err(Stop("remote_missing").into()),
            429 => {
                let pause = pause.unwrap_or(Duration::from_secs(10));
                tokio::time::sleep(pause.min(Duration::from_secs(30))).await;
                continue;
            }
            _ => return Err(Stop("service_unavailable").into()),
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > MAX_PAGE {
                return Err(Stop("service_unavailable").into());
            }
            body.extend_from_slice(&chunk);
        }
        return serde_json::from_slice(&body).map_err(|_| Stop("service_unavailable").into());
    }
    Err(Stop("service_unavailable").into())
}

async fn connection(pool: &PgPool, account: Uuid) -> Result<(Token, String)> {
    history::connection(pool, account)
        .await?
        .ok_or_else(|| Stop("not_connected").into())
}

/// The ID at the end of a playlist or recording address.
fn address(value: &Value, prefix: &str) -> Option<Uuid> {
    let one = |value: &Value| {
        value
            .as_str()?
            .strip_prefix(prefix)?
            .trim_matches('/')
            .parse()
            .ok()
    };
    match value {
        Value::Array(values) => values.iter().find_map(one),
        value => one(value),
    }
}

fn clip(text: &str, limit: usize) -> String {
    text.trim().chars().take(limit).collect()
}

struct Track {
    recording: Uuid,
    title: String,
    artist: String,
    duration_ms: Option<i64>,
}

struct Remote {
    name: String,
    description: String,
    owned: bool,
    public: Value,
    collaborators: Value,
    tracks: Vec<Track>,
}

async fn fetch(token: &Token, user: &str, id: Uuid) -> Result<Remote> {
    let answer = api(token, Method::GET, &format!("/1/playlist/{id}"), None).await?;
    let list = &answer["playlist"];
    let extension = &list["extension"][EXTENSION];
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let listed = list["track"]
        .as_array()
        .ok_or(Stop("service_unavailable"))?;
    if listed.len() > MAX_TRACKS {
        return Err(Stop("remote_too_long").into());
    }
    let tracks: Vec<Track> = listed
        .iter()
        .filter_map(|track| {
            Some(Track {
                recording: address(&track["identifier"], RECORDING)?,
                title: text(&track["title"]),
                artist: text(&track["creator"]),
                duration_ms: track["duration"].as_i64(),
            })
        })
        .collect();
    // A rewrite of the list would drop what cannot be read.
    if tracks.len() != listed.len() {
        return Err(Stop("remote_unreadable").into());
    }
    let owns = |name: &Value| {
        name.as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(user))
    };
    Ok(Remote {
        name: clip(&text(&list["title"]), 120),
        description: clip(&text(&list["annotation"]), 2000),
        owned: owns(&list["creator"])
            || extension["collaborators"]
                .as_array()
                .is_some_and(|names| names.iter().any(owns)),
        public: extension["public"].clone(),
        collaborators: extension["collaborators"].clone(),
        tracks,
    })
}

#[derive(Clone, Serialize, Deserialize)]
struct Slot {
    /// The recording MBID, or `local:<song>` for a song without one.
    key: String,
    /// The song here. Absent when the library does not have it.
    id: Option<Uuid>,
    /// The listener added it here to a followed playlist.
    #[serde(default)]
    added: bool,
}

impl Slot {
    /// Whether the service can hold the song.
    fn pushable(&self) -> bool {
        !self.key.starts_with("local:")
    }
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PlaylistSyncMissingSong")]
pub(crate) struct Missing {
    recording_mbid: String,
    title: String,
    artist: String,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    name: String,
    description: String,
    slots: Vec<Slot>,
    missing: Vec<Missing>,
}

/// Insert each wanted song of `from` after the song that precedes it there.
fn weave(result: &mut Vec<Slot>, from: &[Slot], wanted: impl Fn(&Slot) -> bool) {
    let mut held: HashSet<String> = result.iter().map(|slot| slot.key.clone()).collect();
    for (index, slot) in from.iter().enumerate() {
        if !wanted(slot) || !held.insert(slot.key.clone()) {
            continue;
        }
        let at = from[..index]
            .iter()
            .rev()
            .find_map(|before| result.iter().rposition(|other| other.key == before.key))
            .map_or(0, |found| found + 1);
        result.insert(at, slot.clone());
    }
}

/// The songs that both sides should hold. `base_ids` are the songs of the last
/// sync that still exist here.
fn merge(
    base: &[Slot],
    base_ids: &HashSet<Uuid>,
    local: &[Slot],
    remote: &[Slot],
    follow: bool,
) -> Vec<Slot> {
    if follow {
        let mut result = remote.to_vec();
        let mut held: HashSet<String> = result.iter().map(|slot| slot.key.clone()).collect();
        for slot in local {
            let added = base
                .iter()
                .find(|old| old.key == slot.key)
                .is_none_or(|old| old.added);
            if added && held.insert(slot.key.clone()) {
                result.push(Slot {
                    added: true,
                    ..slot.clone()
                });
            }
        }
        return result;
    }
    let local_changed = !local.iter().filter_map(|slot| slot.id).eq(base
        .iter()
        .filter_map(|slot| slot.id)
        .filter(|id| base_ids.contains(id)));
    let remote_changed = !remote.iter().map(|slot| &slot.key).eq(base
        .iter()
        .filter(|slot| slot.pushable())
        .map(|slot| &slot.key));
    match (local_changed, remote_changed) {
        // The remote list, plus the songs that it cannot hold.
        (false, true) => {
            let mut result = remote.to_vec();
            weave(&mut result, local, |slot| !slot.pushable());
            result
        }
        (true, true) => {
            let mut result = Vec::new();
            let mut held = HashSet::new();
            result.extend(local.iter().filter(|s| held.insert(s.key.clone())).cloned());
            weave(&mut result, remote, |_| true);
            result
        }
        // The local list, plus the songs that the library did not have.
        (_, false) => {
            let mut result = local.to_vec();
            let had: HashSet<&str> = base
                .iter()
                .filter(|slot| slot.id.is_some_and(|id| base_ids.contains(&id)))
                .map(|slot| slot.key.as_str())
                .collect();
            weave(&mut result, remote, |slot| {
                slot.id.is_none() || !had.contains(slot.key.as_str())
            });
            result
        }
    }
}

#[derive(sqlx::FromRow)]
struct Member {
    entity_id: Uuid,
    recording: Option<String>,
}

async fn members(conn: &mut PgConnection, list: Uuid) -> sqlx::Result<Vec<Member>> {
    sqlx::query_as(
        "SELECT i.entity_id,(SELECT value FROM entities_details d
            WHERE d.entity_id=i.entity_id AND d.key='musicbrainz' ORDER BY d.ordinal LIMIT 1) AS recording
         FROM list_items i WHERE i.list_id=$1 ORDER BY i.position,i.id",
    )
    .bind(list)
    .fetch_all(conn)
    .await
}

/// The remote songs, each paired with a song of the library where one matches.
fn pair(
    tracks: &[Track],
    catalog: &Catalog,
    base: &[Slot],
    base_ids: &HashSet<Uuid>,
    local: &[Member],
) -> Vec<Slot> {
    let here: HashSet<Uuid> = local.iter().map(|member| member.entity_id).collect();
    let mut used = HashSet::new();
    tracks
        .iter()
        .map(|track| {
            let key = track.recording.to_string();
            let known = base
                .iter()
                .filter(|slot| slot.key == key)
                .find_map(|slot| slot.id.filter(|id| base_ids.contains(id)));
            let id = known.or_else(|| {
                let found = catalog.find(&Heard {
                    at: DateTime::<Utc>::default(),
                    artist: track.artist.clone(),
                    title: track.title.clone(),
                    recording: Some(track.recording),
                    duration_ms: track.duration_ms,
                });
                found
                    .iter()
                    .find(|(id, _)| here.contains(id) && !used.contains(id))
                    .or_else(|| found.iter().find(|(id, _)| !used.contains(id)))
                    .or_else(|| found.first())
                    .map(|(id, _)| *id)
            });
            used.extend(id);
            Slot {
                key,
                id,
                added: false,
            }
        })
        .collect()
}

/// The local songs under the keys that the remote side knows them by.
fn keyed(local: &[Member], base: &[Slot], remote: &[Slot]) -> Vec<Slot> {
    local
        .iter()
        .map(|member| {
            let id = member.entity_id;
            let key = remote
                .iter()
                .chain(base)
                .find(|slot| slot.id == Some(id))
                .map(|slot| slot.key.clone())
                .or_else(|| {
                    member
                        .recording
                        .as_deref()
                        .and_then(tag_mbid)
                        .map(|mbid| mbid.to_string())
                })
                .unwrap_or_else(|| format!("local:{id}"));
            Slot {
                key,
                id: Some(id),
                added: false,
            }
        })
        .collect()
}

fn recordings(keys: &[String]) -> Value {
    let tracks: Vec<Value> = keys
        .iter()
        .map(|key| json!({ "identifier": format!("{RECORDING}{key}") }))
        .collect();
    json!({ "playlist": { "track": tracks } })
}

/// Make the remote songs equal to `wanted`. The new songs are appended before
/// the old ones are removed, so a failure between the two loses nothing.
async fn push(token: &Token, id: Uuid, old: &[String], wanted: &[String]) -> Result<()> {
    if old == wanted {
        return Ok(());
    }
    let (add, remove) = match wanted.strip_prefix(old) {
        Some(tail) => (tail, 0),
        None => (wanted, old.len()),
    };
    for chunk in add.chunks(ADD) {
        api(
            token,
            Method::POST,
            &format!("/1/playlist/{id}/item/add"),
            Some(&recordings(chunk)),
        )
        .await?;
    }
    if remove > 0 {
        api(
            token,
            Method::POST,
            &format!("/1/playlist/{id}/item/delete"),
            Some(&json!({ "index": 0, "count": remove })),
        )
        .await?;
    }
    Ok(())
}

async fn name_taken(
    conn: &mut PgConnection,
    account: Uuid,
    list: Uuid,
    name: &str,
) -> sqlx::Result<bool> {
    if name.is_empty() || name.eq_ignore_ascii_case("loved songs") {
        return Ok(true);
    }
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM lists
         WHERE account_id=$1 AND type='playlist' AND id<>$2 AND lower(name)=lower($3))",
    )
    .bind(account)
    .bind(list)
    .bind(name)
    .fetch_one(conn)
    .await
}

async fn bump(conn: &mut PgConnection, account: Uuid) -> sqlx::Result<()> {
    sqlx::query("UPDATE accounts SET profile_revision=profile_revision+1 WHERE id=$1")
        .bind(account)
        .execute(conn)
        .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Link {
    remote_id: Uuid,
    follow: bool,
    series: Option<String>,
    state: sqlx::types::Json<State>,
}

#[derive(sqlx::FromRow)]
struct Local {
    name: String,
    description: Option<String>,
    smart: bool,
}

/// The songs of one account, read once for a round of syncs.
type Catalogs = HashMap<Uuid, Arc<Catalog>>;

/// Sync one linked playlist and record how it went.
async fn sync(pool: &PgPool, account: Uuid, list: Uuid, catalogs: &mut Catalogs) -> Result<()> {
    let mut lock = pool.begin().await?;
    let free: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1::text,7))")
            .bind(list)
            .fetch_one(&mut *lock)
            .await?;
    if !free {
        return Err(Stop("busy").into());
    }
    let result = reconcile(pool, account, list, catalogs).await;
    if let Err(error) = &result {
        let code = error
            .downcast_ref::<Stop>()
            .map_or("sync_failed", |stop| stop.0);
        sqlx::query(
            "UPDATE playlist_links SET attempted_at=clock_timestamp(),error=$2 WHERE list_id=$1",
        )
        .bind(list)
        .bind(code)
        .execute(pool)
        .await?;
    }
    lock.commit().await?;
    result
}

async fn reconcile(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
    catalogs: &mut Catalogs,
) -> Result<()> {
    let (token, user) = connection(pool, account).await?;
    let mut link: Link =
        sqlx::query_as("SELECT remote_id,follow,series,state FROM playlist_links WHERE list_id=$1")
            .bind(list)
            .fetch_optional(pool)
            .await?
            .ok_or(Stop("not_linked"))?;
    // A generated playlist is replaced by its next edition.
    if link.follow
        && let Some(series) = &link.series
        && let Some(newest) = generated(&token, &user)
            .await?
            .into_iter()
            .filter(|list| list.series.as_ref() == Some(series))
            .max_by(|a, b| a.date.cmp(&b.date))
    {
        link.remote_id = newest.remote_id;
    }
    let read_at: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(pool)
        .await?;
    let local: Local = sqlx::query_as(
        "SELECT name,description,rules IS NOT NULL AS smart FROM lists WHERE id=$1 AND account_id=$2",
    )
    .bind(list)
    .bind(account)
    .fetch_one(pool)
    .await?;
    if local.smart {
        return Err(Stop("smart_playlist").into());
    }
    let songs = members(&mut *pool.acquire().await?, list).await?;
    let remote = fetch(&token, &user, link.remote_id).await?;
    let base = &link.state.0;
    // An empty answer for a list that had songs is not taken as a removal.
    if remote.tracks.is_empty() && base.slots.iter().any(|s| s.pushable() && !s.added) {
        return Err(Stop("remote_emptied").into());
    }
    let catalog = match catalogs.get(&account) {
        Some(catalog) => catalog.clone(),
        None => {
            let catalog = Arc::new(Catalog::read(pool, account).await?);
            catalogs.insert(account, catalog.clone());
            catalog
        }
    };
    let base_ids: Vec<Uuid> = base.slots.iter().filter_map(|slot| slot.id).collect();
    let base_ids: HashSet<Uuid> = sqlx::query_scalar("SELECT id FROM entities WHERE id=ANY($1)")
        .bind(base_ids)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
    let theirs = pair(&remote.tracks, &catalog, &base.slots, &base_ids, &songs);
    let ours = keyed(&songs, &base.slots, &theirs);
    let slots = merge(&base.slots, &base_ids, &ours, &theirs, link.follow);

    let description = local.description.clone().unwrap_or_default();
    let mut name = local.name.clone();
    let mut new_description = description.clone();
    let pull_name = local.name == base.name && remote.name != base.name;
    let pull_description =
        description == base.description && remote.description != base.description;
    if pull_description {
        new_description.clone_from(&remote.description);
    }
    if pull_name && !name_taken(&mut *pool.acquire().await?, account, list, &remote.name).await? {
        name.clone_from(&remote.name);
    }
    if !link.follow {
        let old: Vec<String> = theirs.iter().map(|slot| slot.key.clone()).collect();
        let wanted: Vec<String> = slots
            .iter()
            .filter(|slot| slot.pushable())
            .map(|slot| slot.key.clone())
            .collect();
        push(&token, link.remote_id, &old, &wanted).await?;
        // A change made here wins over one made there.
        let push_name = local.name != base.name && local.name != remote.name;
        let push_description = description != base.description && description != remote.description;
        if push_name || push_description {
            let mut extension = json!({ "public": remote.public.as_bool().unwrap_or(false) });
            if remote.collaborators.is_array() {
                extension["collaborators"] = remote.collaborators.clone();
            }
            api(
                &token,
                Method::POST,
                &format!("/1/playlist/edit/{}", link.remote_id),
                Some(&json!({ "playlist": {
                    "title": if push_name { &local.name } else { &remote.name },
                    "annotation": if push_description { &description } else { &remote.description },
                    "extension": { EXTENSION: extension },
                }})),
            )
            .await?;
        }
    }

    let titles: HashMap<String, &Track> = remote
        .tracks
        .iter()
        .map(|track| (track.recording.to_string(), track))
        .collect();
    let missing = slots
        .iter()
        .filter(|slot| slot.id.is_none())
        .filter_map(|slot| {
            let track = titles.get(&slot.key)?;
            Some(Missing {
                recording_mbid: slot.key.clone(),
                title: track.title.clone(),
                artist: track.artist.clone(),
            })
        })
        .collect();
    let wanted: Vec<Uuid> = slots.iter().filter_map(|slot| slot.id).collect();
    let changed = !songs.iter().map(|m| m.entity_id).eq(wanted.iter().copied())
        || name != local.name
        || new_description != description;

    let mut tx = pool.begin().await?;
    sqlx::query("SELECT FROM accounts WHERE id=$1 FOR NO KEY UPDATE")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    let mut synced_at = read_at;
    if changed {
        // An edit made during the sync is merged by the next one.
        let same = members(&mut tx, list)
            .await?
            .iter()
            .map(|m| m.entity_id)
            .eq(songs.iter().map(|m| m.entity_id));
        if !same {
            return Err(Stop("local_changed").into());
        }
        sqlx::query("DELETE FROM list_items WHERE list_id=$1")
            .bind(list)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO list_items (list_id,entity_id,position)
             SELECT $1,song,ordinality-1 FROM unnest($2::uuid[]) WITH ORDINALITY AS w(song,ordinality)",
        )
        .bind(list)
        .bind(&wanted)
        .execute(&mut *tx)
        .await?;
        synced_at = sqlx::query_scalar(
            "UPDATE lists SET name=$2,description=nullif($3,''),updated_at=clock_timestamp()
             WHERE id=$1 RETURNING updated_at",
        )
        .bind(list)
        .bind(&name)
        .bind(&new_description)
        .fetch_one(&mut *tx)
        .await?;
        bump(&mut tx, account).await?;
    }
    // A name that could not be taken stays as the base, so it is not sent back.
    let state = State {
        name: if pull_name && name == local.name {
            local.name.clone()
        } else {
            name
        },
        description: new_description,
        slots,
        missing,
    };
    sqlx::query(
        "UPDATE playlist_links SET remote_id=$2,state=$3,synced_at=$4,attempted_at=clock_timestamp(),error=NULL
         WHERE list_id=$1",
    )
    .bind(list)
    .bind(link.remote_id)
    .bind(sqlx::types::Json(state))
    .bind(synced_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Sync the links that changed here or were not read for a while.
pub(super) async fn sync_due(pool: &PgPool) -> Result<()> {
    let due: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT l.account_id,l.id FROM playlist_links k
         JOIN lists l ON l.id=k.list_id
         JOIN accounts a ON a.id=l.account_id AND NOT a.disabled
         WHERE EXISTS (SELECT FROM config WHERE account_id=l.account_id AND key=$1)
           AND (k.attempted_at IS NULL
             OR k.attempted_at<now()-make_interval(mins=>$2)
             OR (NOT k.follow AND l.updated_at>k.synced_at AND l.updated_at>k.attempted_at))
         ORDER BY k.attempted_at NULLS FIRST LIMIT 50",
    )
    .bind(TOKEN)
    .bind(INTERVAL_MINUTES)
    .fetch_all(pool)
    .await?;
    let mut catalogs = Catalogs::new();
    for (account, list) in due {
        if let Err(error) = sync(pool, account, list, &mut catalogs).await {
            tracing::warn!(%error, %list, "playlist sync stopped");
        }
    }
    Ok(())
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "PlaylistSync")]
pub(crate) struct Status {
    service: &'static str,
    /// `sync` changes both sides. `follow` only reads the remote playlist.
    mode: &'static str,
    remote_id: Uuid,
    url: String,
    synced_at: Option<DateTime<Utc>>,
    /// Why the last attempt stopped.
    error: Option<String>,
    /// Songs of the playlist that the service also holds or that came from it.
    songs: usize,
    /// Songs of the remote playlist that the library does not have. They stay
    /// in the remote playlist.
    missing: Vec<Missing>,
    /// Songs without a recording MBID. They stay here and are not sent.
    not_sent: usize,
}

/// The playlist of the account, and whether rules pick its songs.
async fn owned(pool: &PgPool, account: Uuid, list: Uuid) -> Result<(String, bool)> {
    sqlx::query_as(
        "SELECT name,rules IS NOT NULL FROM lists WHERE id=$1 AND account_id=$2 AND type='playlist'",
    )
    .bind(list)
    .bind(account)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Stop("not_found").into())
}

pub(crate) async fn status(pool: &PgPool, account: Uuid, list: Uuid) -> Result<Option<Status>> {
    owned(pool, account, list).await?;
    let link: Option<(
        Uuid,
        bool,
        sqlx::types::Json<State>,
        Option<DateTime<Utc>>,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT remote_id,follow,state,synced_at,error FROM playlist_links WHERE list_id=$1",
    )
    .bind(list)
    .fetch_optional(pool)
    .await?;
    Ok(
        link.map(|(remote_id, follow, state, synced_at, error)| Status {
            service: "listenbrainz",
            mode: if follow { "follow" } else { "sync" },
            remote_id,
            url: format!("{PLAYLIST}{remote_id}"),
            synced_at,
            error,
            songs: state.slots.iter().filter(|s| s.id.is_some()).count(),
            not_sent: state
                .slots
                .iter()
                .filter(|s| !s.pushable() && !follow)
                .count(),
            missing: state.0.missing,
        }),
    )
}

/// Sync now. The status keeps the reason when the service stops it.
pub(crate) async fn run(pool: &PgPool, account: Uuid, list: Uuid) -> Result<Option<Status>> {
    owned(pool, account, list).await?;
    if let Err(error) = sync(pool, account, list, &mut Catalogs::new()).await {
        match error.downcast_ref::<Stop>() {
            Some(stop) if matches!(stop.0, "busy" | "not_linked" | "not_connected") => {
                return Err(error);
            }
            Some(_) => {}
            None => return Err(error),
        }
    }
    status(pool, account, list).await
}

async fn save_link(
    pool: &PgPool,
    list: Uuid,
    remote_id: Uuid,
    follow: bool,
    series: Option<&str>,
    state: State,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO playlist_links(list_id,service,remote_id,follow,series,state)
         VALUES($1,'listenbrainz',$2,$3,$4,$5)
         ON CONFLICT(list_id) DO UPDATE SET remote_id=excluded.remote_id,follow=excluded.follow,
           series=excluded.series,state=excluded.state,synced_at=NULL,attempted_at=NULL,error=NULL",
    )
    .bind(list)
    .bind(remote_id)
    .bind(follow)
    .bind(series)
    .bind(sqlx::types::Json(state))
    .execute(pool)
    .await?;
    Ok(())
}

/// Link a playlist to a new private ListenBrainz playlist, or to one that the
/// account can edit, and sync it.
pub(crate) async fn link(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
    remote_id: Option<Uuid>,
) -> Result<Option<Status>> {
    let (name, smart) = owned(pool, account, list).await?;
    if smart {
        return Err(Stop("smart_playlist").into());
    }
    let (token, user) = connection(pool, account).await?;
    let current: Option<Uuid> =
        sqlx::query_scalar("SELECT remote_id FROM playlist_links WHERE list_id=$1 AND NOT follow")
            .bind(list)
            .fetch_optional(pool)
            .await?;
    if current.is_some() && (remote_id.is_none() || remote_id == current) {
        return run(pool, account, list).await;
    }
    let (remote_id, state) = match remote_id {
        Some(id) => {
            if !fetch(&token, &user, id).await?.owned {
                return Err(Stop("remote_forbidden").into());
            }
            (id, State::default())
        }
        None => {
            let answer = api(
                &token,
                Method::POST,
                "/1/playlist/create",
                Some(&json!({ "playlist": {
                    "title": name,
                    "track": [],
                    "extension": { EXTENSION: { "public": false } },
                }})),
            )
            .await?;
            let id = answer["playlist_mbid"]
                .as_str()
                .and_then(|id| id.parse().ok())
                .ok_or(Stop("service_unavailable"))?;
            // The description is sent by the first sync.
            let state = State {
                name,
                ..State::default()
            };
            (id, state)
        }
    };
    save_link(pool, list, remote_id, false, None, state).await?;
    run(pool, account, list).await
}

/// Stop syncing. Both playlists stay as they are.
pub(crate) async fn unlink(pool: &PgPool, account: Uuid, list: Uuid) -> Result<()> {
    owned(pool, account, list).await?;
    sqlx::query("DELETE FROM playlist_links WHERE list_id=$1")
        .bind(list)
        .execute(pool)
        .await?;
    Ok(())
}

pub(super) async fn unlink_all(conn: &mut PgConnection, account: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM playlist_links k USING lists l WHERE l.id=k.list_id AND l.account_id=$1",
    )
    .bind(account)
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ListenBrainzPlaylist")]
pub(crate) struct Offered {
    remote_id: Uuid,
    name: String,
    /// The kind of a generated playlist, such as `weekly-jams`.
    series: Option<String>,
    date: Option<String>,
    /// The playlist here that already syncs or follows it.
    playlist_id: Option<Uuid>,
}

async fn offers(token: &Token, user: &str, path: &str) -> Result<Vec<Offered>> {
    let mut url = reqwest::Url::parse("http://listenbrainz/")?;
    url.path_segments_mut()
        .map_err(|()| Stop("service_unavailable"))?
        .extend(["1", "user", user]);
    let answer = api(
        token,
        Method::GET,
        &format!("{}/{path}?count=100", url.path()),
        None,
    )
    .await?;
    Ok(answer["playlists"]
        .as_array()
        .ok_or(Stop("service_unavailable"))?
        .iter()
        .filter_map(|entry| {
            let list = &entry["playlist"];
            Some(Offered {
                remote_id: address(&list["identifier"], PLAYLIST)?,
                name: clip(list["title"].as_str()?, 120),
                series: list["extension"][EXTENSION]["additional_metadata"]["algorithm_metadata"]
                    ["source_patch"]
                    .as_str()
                    .map(|series| clip(series, 80)),
                date: list["date"].as_str().map(str::to_owned),
                playlist_id: None,
            })
        })
        .collect())
}

/// The playlists that ListenBrainz generates for the account.
async fn generated(token: &Token, user: &str) -> Result<Vec<Offered>> {
    offers(token, user, "playlists/createdfor").await
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ListenBrainzPlaylists")]
pub(crate) struct Available {
    /// The account's own playlists. An import of one syncs both ways.
    own: Vec<Offered>,
    /// Playlists that ListenBrainz made for the account. An import follows.
    generated: Vec<Offered>,
}

pub(crate) async fn available(pool: &PgPool, account: Uuid) -> Result<Available> {
    let (token, user) = connection(pool, account).await?;
    let mut own = offers(&token, &user, "playlists").await?;
    let mut made = generated(&token, &user).await?;
    made.sort_by(|a, b| b.date.cmp(&a.date));
    let links: Vec<(Uuid, Option<String>, Uuid)> = sqlx::query_as(
        "SELECT k.remote_id,k.series,l.id FROM playlist_links k JOIN lists l ON l.id=k.list_id
         WHERE l.account_id=$1",
    )
    .bind(account)
    .fetch_all(pool)
    .await?;
    for offered in own.iter_mut().chain(&mut made) {
        offered.playlist_id = links
            .iter()
            .find(|(remote, series, _)| {
                *remote == offered.remote_id || (series.is_some() && *series == offered.series)
            })
            .map(|(_, _, list)| *list);
    }
    Ok(Available {
        own,
        generated: made,
    })
}

/// Create a playlist here from a remote one. A generated playlist, or one of
/// another listener, is followed. The playlist takes the ID `op_id`, so a
/// repeated request creates nothing.
pub(crate) async fn import(
    pool: &PgPool,
    account: Uuid,
    remote_id: Uuid,
    op_id: Uuid,
) -> Result<Uuid> {
    let (token, user) = connection(pool, account).await?;
    let linked: Option<Uuid> = sqlx::query_scalar(
        "SELECT l.id FROM playlist_links k JOIN lists l ON l.id=k.list_id
         WHERE l.account_id=$1 AND (k.remote_id=$2 OR l.id=$3) LIMIT 1",
    )
    .bind(account)
    .bind(remote_id)
    .bind(op_id)
    .fetch_optional(pool)
    .await?;
    if let Some(list) = linked {
        return Ok(list);
    }
    let series = generated(&token, &user)
        .await?
        .into_iter()
        .find(|list| list.remote_id == remote_id);
    let remote = fetch(&token, &user, remote_id).await?;
    let follow = series.is_some() || !remote.owned;
    let series = series.and_then(|list| list.series);
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT FROM accounts WHERE id=$1 FOR NO KEY UPDATE")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    let base = clip(
        if remote.name.is_empty() {
            "ListenBrainz playlist"
        } else {
            &remote.name
        },
        112,
    );
    let mut name = base.clone();
    let mut number = 1;
    while name_taken(&mut tx, account, op_id, &name).await? {
        number += 1;
        name = format!("{base} ({number})");
    }
    let created = sqlx::query(
        "INSERT INTO lists (id,account_id,type,name,description) VALUES ($1,$2,'playlist',$3,nullif($4,''))
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(op_id)
    .bind(account)
    .bind(&name)
    .bind(&remote.description)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if created == 0 {
        return Err(Stop("op_id_used").into());
    }
    bump(&mut tx, account).await?;
    tx.commit().await?;
    let state = State {
        // A number added here must not rename the remote playlist.
        name: name.clone(),
        description: remote.description.clone(),
        ..State::default()
    };
    save_link(pool, op_id, remote_id, follow, series.as_deref(), state).await?;
    run(pool, account, op_id).await?;
    Ok(op_id)
}
