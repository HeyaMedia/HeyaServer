//! The live connection of an app. It says when the account's marks or its
//! libraries changed, so that an app reads its lists again, and brings the
//! orders of the account's other apps. It takes no orders itself.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::{LazyLock, Mutex},
    time::Duration,
};

use axum::{
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use uuid::Uuid;

use super::{
    SWITCH,
    answer::{Answer, id},
    item::{self, Parts},
    lists,
    params::Params,
    remote,
    session::Caller,
};
use crate::{Timestamp, rights::age_open};

/// How often the marks are looked at.
const MARKS: Duration = Duration::from_secs(3);
/// Some apps read their whole first page again for each message about a library.
const LIBRARIES: Duration = Duration::from_secs(60);
/// A player reports its place again and again. A place counts when it rests.
const REST: chrono::TimeDelta = chrono::TimeDelta::seconds(15);
/// Changes are looked for this far back, because a time is that of the start
/// of a change and not of its end.
const OVERLAP: chrono::TimeDelta = chrono::TimeDelta::seconds(5);
/// Apps send a sign of life twice in this time.
const ALIVE: u64 = 60;
/// How many titles one message names.
const MOST: usize = 50;
/// Apps only send short texts.
const LARGEST: usize = 64 * 1024;

/// Open connections by account, with a limit for each and for all.
static OPEN: LazyLock<Mutex<HashMap<Uuid, usize>>> = LazyLock::new(Mutex::default);

struct Place(Uuid);

impl Place {
    fn take(account: Uuid) -> Option<Self> {
        let mut open = OPEN.lock().unwrap_or_else(|error| error.into_inner());
        if open.values().sum::<usize>() >= 64 || open.get(&account).is_some_and(|n| *n >= 8) {
            return None;
        }
        *open.entry(account).or_default() += 1;
        Some(Self(account))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut open = OPEN.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(count) = open.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.0);
            }
        }
    }
}

pub(super) async fn open(
    caller: Caller,
    State(pool): State<PgPool>,
    headers: HeaderMap,
    params: Params,
    socket: WebSocketUpgrade,
) -> Response {
    let Some(place) = Place::take(caller.rights.account) else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    socket
        .max_message_size(LARGEST)
        .max_frame_size(LARGEST)
        .on_upgrade(move |mut socket| async move {
            let _place = place;
            let (_line, orders) = remote::Line::open(&caller, &headers, &params);
            if let Err(error) = serve(&mut socket, &pool, caller, orders).await {
                tracing::debug!(target: "heya::http::jellyfin::socket", ?error, "a live connection of a Jellyfin app ended");
            }
            let _ = timeout(MARKS, socket.send(Message::Close(None))).await;
        })
}

fn message(kind: &str, data: Value) -> Message {
    let mut fields = json!({"MessageType": kind, "MessageId": id(Uuid::new_v4())});
    if !data.is_null() {
        fields["Data"] = data;
    }
    Message::Text(fields.to_string().into())
}

async fn send(socket: &mut WebSocket, message: Message) -> bool {
    matches!(timeout(MARKS, socket.send(message)).await, Ok(Ok(())))
}

async fn serve(
    socket: &mut WebSocket,
    pool: &PgPool,
    caller: Caller,
    mut orders: mpsc::Receiver<remote::Order>,
) -> Answer<()> {
    if !send(socket, message("ForceKeepAlive", ALIVE.into())).await {
        return Ok(());
    }
    let mut marks = Marks::start(pool, &caller).await?;
    let mut shelves = Shelves::start(pool).await?;
    let mut look = interval(MARKS);
    look.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut shelf = interval(LIBRARIES);
    shelf.set_missed_tick_behavior(MissedTickBehavior::Delay);
    shelf.tick().await;
    let mut caller = caller;
    let mut heard = Instant::now();
    loop {
        tokio::select! {
            _ = look.tick() => {
                // An ended sign-in, a changed right and the switch all count at once.
                caller = caller.again(pool).await?;
                if !SWITCH.enabled(pool).await? || heard.elapsed().as_secs() > 2 * ALIVE {
                    return Ok(());
                }
                let changed = marks.changed(pool, &caller).await?;
                for titles in with_parents(pool, changed).await?.chunks(MOST) {
                    if let Some(news) = marks_message(pool, &caller, titles).await?
                        && !send(socket, news).await
                    {
                        return Ok(());
                    }
                }
            }
            _ = shelf.tick() => {
                if let Some(news) = shelves.changed(pool, &caller).await?
                    && !send(socket, news).await
                {
                    return Ok(());
                }
            }
            // None: the app has a newer connection, which gets them.
            Some((kind, data)) = orders.recv() => {
                if !send(socket, message(kind, data)).await {
                    return Ok(());
                }
            }
            received = socket.recv() => match received {
                Some(Ok(Message::Text(text))) => {
                    heard = Instant::now();
                    let sent: Value = serde_json::from_str(&text).unwrap_or_default();
                    if sent["MessageType"] == "KeepAlive"
                        && !send(socket, message("KeepAlive", Value::Null)).await
                    {
                        return Ok(());
                    }
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => return Ok(()),
                Some(Ok(_)) => heard = Instant::now(),
            },
        }
    }
}

/// What was last told about a title: whether it was watched, and how often.
type Mark = (bool, i32);

/// The marks of the account since the last look.
struct Marks {
    since: Timestamp,
    /// The last mark of a title, and the time of the change that was told.
    known: HashMap<Uuid, (Mark, Option<Timestamp>)>,
    /// Titles whose place moves, and when it last did.
    moving: HashMap<Uuid, Timestamp>,
    saved: BTreeSet<Uuid>,
}

impl Marks {
    async fn start(pool: &PgPool, caller: &Caller) -> Answer<Self> {
        Ok(Self {
            since: sqlx::query_scalar("SELECT now()").fetch_one(pool).await?,
            known: HashMap::new(),
            moving: HashMap::new(),
            saved: saved(pool, caller).await?,
        })
    }

    async fn changed(&mut self, pool: &PgPool, caller: &Caller) -> Answer<HashSet<Uuid>> {
        let now: Timestamp = sqlx::query_scalar("SELECT now()").fetch_one(pool).await?;
        let rows: Vec<(Uuid, Timestamp, bool, i32)> = sqlx::query_as(
            "SELECT entity_id,updated_at,finished,play_count FROM account_items
             WHERE position_unit IS NOT NULL AND account_id=$1 AND updated_at>$2",
        )
        .bind(caller.rights.account)
        .bind(self.since - OVERLAP)
        .fetch_all(pool)
        .await?;
        let mut news = self.read(now, rows);
        let saved = saved(pool, caller).await?;
        news.extend(self.saved.symmetric_difference(&saved));
        self.saved = saved;
        self.since = now;
        Ok(news)
    }

    /// Which of these rows an app should hear of now.
    fn read(&mut self, now: Timestamp, rows: Vec<(Uuid, Timestamp, bool, i32)>) -> HashSet<Uuid> {
        let mut news = HashSet::new();
        for (title, at, finished, plays) in rows {
            let mark = (finished, plays);
            let before = self.known.get(&title);
            // A title that is new here can have its mark for long.
            if before.map_or(finished, |(known, _)| *known != mark) {
                self.known.insert(title, (mark, Some(at)));
                self.moving.remove(&title);
                news.insert(title);
            } else if before.is_none_or(|(_, told)| told.is_none_or(|told| at > told)) {
                self.known.entry(title).or_insert((mark, None));
                self.moving.insert(title, at);
            }
        }
        let rested: Vec<Uuid> = self
            .moving
            .iter()
            .filter(|(_, at)| now - **at > REST)
            .map(|(title, _)| *title)
            .collect();
        for title in rested {
            let at = self.moving.remove(&title);
            if let Some((_, told)) = self.known.get_mut(&title) {
                *told = at;
            }
            news.insert(title);
        }
        news
    }
}

/// The account's own list, which apps show as its favourites.
async fn saved(pool: &PgPool, caller: &Caller) -> Answer<BTreeSet<Uuid>> {
    let found = lists::saved(pool, caller.rights.account).await?;
    Ok(found.into_iter().collect())
}

/// These films and episodes, and the seasons and shows that they are in.
async fn with_parents(pool: &PgPool, changed: HashSet<Uuid>) -> Answer<Vec<Uuid>> {
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    let changed: Vec<Uuid> = changed.into_iter().collect();
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT x.id FROM entities e LEFT JOIN entities p ON p.id=e.parent_id
         CROSS JOIN LATERAL (VALUES (e.id),(p.id),(p.parent_id)) x(id)
         WHERE e.id=ANY($1) AND e.kind IN ('movie','series','season','episode') AND x.id IS NOT NULL",
    )
    .bind(&changed)
    .fetch_all(pool)
    .await?)
}

/// The marks of those of these titles that the account can open.
async fn marks_message(pool: &PgPool, caller: &Caller, titles: &[Uuid]) -> Answer<Option<Message>> {
    let marks: Vec<item::UserData> = item::read(pool, caller, titles, Parts::Card)
        .await?
        .into_iter()
        .map(|item| item.user_data)
        .collect();
    if marks.is_empty() {
        return Ok(None);
    }
    let axum::Json(marks) = item::json(&marks)?;
    let data = json!({"UserId": id(caller.rights.account), "UserDataList": marks});
    Ok(Some(message("UserDataChanged", data)))
}

/// What came to the libraries since the last look, and what went.
struct Shelves {
    since: Timestamp,
}

impl Shelves {
    async fn start(pool: &PgPool) -> Answer<Self> {
        let since = sqlx::query_scalar("SELECT now()").fetch_one(pool).await?;
        Ok(Self { since })
    }

    /// An app reads its lists again after any of these, so it needs no complete
    /// message: a title of a scan that took longer to save comes with the next.
    ///
    /// New texts and pictures of a title that was there before are not told:
    /// they come by the thousand while the server learns about its titles.
    async fn changed(&mut self, pool: &PgPool, caller: &Caller) -> Answer<Option<Message>> {
        let now: Timestamp = sqlx::query_scalar("SELECT now()").fetch_one(pool).await?;
        let rows: Vec<(Uuid, Uuid, bool)> = sqlx::query_as(concat!(
            "SELECT e.id,e.library_id,e.available FROM unnest($1::uuid[]) l(id)
             CROSS JOIN LATERAL (SELECT * FROM entities x
                 WHERE x.library_id=l.id AND x.changed_at>$2) e
             WHERE e.kind IN ('movie','series','season','episode')
               AND (e.added_at>$2 OR NOT e.available)",
            age_open!("e", "$3"),
            " ORDER BY e.changed_at DESC LIMIT $4"
        ))
        .bind(&caller.rights.libraries)
        .bind(self.since - OVERLAP)
        .bind(caller.rights.account)
        .bind(MOST as i64)
        .fetch_all(pool)
        .await?;
        self.since = now;
        if rows.is_empty() {
            return Ok(None);
        }
        let titles = |there: bool| -> Vec<String> {
            let found = rows.iter().filter(|(_, _, available)| *available == there);
            found.map(|(title, _, _)| id(*title)).collect()
        };
        let places: BTreeSet<Uuid> = rows.iter().map(|(_, library, _)| *library).collect();
        let places: Vec<String> = places.into_iter().map(id).collect();
        Ok(Some(message(
            "LibraryChanged",
            json!({
                "FoldersAddedTo": [], "FoldersRemovedFrom": [],
                "ItemsAdded": titles(true), "ItemsRemoved": titles(false), "ItemsUpdated": [],
                "CollectionFolders": places, "IsEmpty": false,
            }),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_is_told_when_it_rests_and_a_mark_at_once() {
        let at = |s: i64| chrono::DateTime::from_timestamp(1_000 + s, 0).unwrap();
        let title = Uuid::from_u128(1);
        let mut marks = Marks {
            since: at(0),
            known: HashMap::new(),
            moving: HashMap::new(),
            saved: BTreeSet::new(),
        };
        let told = |set: HashSet<Uuid>| set.contains(&title);
        assert!(!told(marks.read(at(1), vec![(title, at(1), false, 0)])));
        assert!(!told(marks.read(at(11), vec![(title, at(10), false, 0)])));
        assert!(!told(marks.read(at(20), vec![])));
        assert!(told(marks.read(at(26), vec![])));
        assert!(!told(marks.read(at(29), vec![])));
        // The end of the film.
        assert!(told(marks.read(at(31), vec![(title, at(30), true, 1)])));
        // The same row is read twice, and told once.
        assert!(!told(marks.read(at(33), vec![(title, at(30), true, 1)])));
        assert!(!told(marks.read(at(60), vec![])));
        // The mark is taken back.
        assert!(told(marks.read(at(64), vec![(title, at(63), false, 1)])));
    }

    #[test]
    fn an_account_has_a_number_of_places() {
        let own = Uuid::from_u128(77);
        let held: Vec<Place> = std::iter::from_fn(|| Place::take(own)).take(20).collect();
        assert_eq!(held.len(), 8);
        drop(held);
        assert!(Place::take(own).is_some());
    }
}
