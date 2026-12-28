//! Transactional catalog deltas shared by the library worker and HTTP processes.
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError},
    time::Duration,
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, postgres::PgListener};
use tokio::{sync::broadcast, time::sleep};
use uuid::Uuid;

use super::told::{self, Written};
use crate::library::progress;

pub(super) const DELTA_LIMIT: usize = 64;
const CHANNEL: &str = "heya_live_events_v1";

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct CatalogEntity {
    pub id: Uuid,
    pub parent_id: Option<Uuid>,
    pub kind: String,
}

type Delta = (Option<CatalogEntity>, Option<CatalogEntity>);

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Notice {
    Catalog {
        library_id: Uuid,
        changes: Vec<Delta>,
    },
    Reset {
        library_id: Uuid,
    },
    Watch {
        account_id: Uuid,
        id: Uuid,
    },
    /// A reading of a feed found episodes. Each socket asks which its account gets.
    Podcast {
        feed_key: String,
        found_at: DateTime<Utc>,
    },
    /// Loudness or the audible part of a song is now known.
    Measured {
        file_id: Uuid,
        /// Nothing more comes for this file.
        done: bool,
        /// Who asked, as account and item. The listening server fills it in.
        #[serde(default)]
        to: Vec<(Uuid, Uuid)>,
    },
    /// The server hears messages from now on.
    Started,
    Gap,
}

/// Who asked for which file. Only this server process knows it; a client that
/// gets no event after a restart asks again.
static ASKED: LazyLock<Mutex<HashMap<Uuid, Vec<(Uuid, Uuid)>>>> = LazyLock::new(Default::default);

pub(in crate::http) fn ask(account: Uuid, file: Uuid, item: Uuid) {
    let mut asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
    let askers = asked.entry(file).or_default();
    if !askers.contains(&(account, item)) {
        askers.push((account, item));
    }
}

/// The files that this account waits for.
pub(in crate::http) fn asked(account: Uuid) -> Vec<Uuid> {
    ASKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|(_, askers)| askers.iter().any(|(a, _)| *a == account))
        .map(|(file, _)| *file)
        .collect()
}

pub(in crate::http) fn forget(account: Uuid, files: &[Uuid]) {
    let mut asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
    for file in files {
        if let Some(askers) = asked.get_mut(file) {
            askers.retain(|(a, _)| *a != account);
        }
    }
    asked.retain(|_, askers| !askers.is_empty());
}

pub(crate) async fn notify_measured(pool: &PgPool, file_id: Uuid, done: bool) -> sqlx::Result<()> {
    let notice = Notice::Measured {
        file_id,
        done,
        to: Vec::new(),
    };
    notify(&mut *pool.acquire().await?, &notice).await
}

async fn notify(conn: &mut PgConnection, notice: &Notice) -> sqlx::Result<()> {
    let payload = serde_json::to_string(notice).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    sqlx::query("SELECT pg_notify($1,$2)")
        .bind(CHANNEL)
        .bind(payload)
        .execute(conn)
        .await?;
    Ok(())
}

/// Record committed visible before/after rows in the same transaction as the catalog write.
pub(crate) async fn notify_catalog_batch(
    conn: &mut PgConnection,
    library_id: Uuid,
    changes: Vec<(Option<CatalogEntity>, Option<CatalogEntity>)>,
) -> sqlx::Result<()> {
    // Leave room under PostgreSQL's 8000-byte limit even with two complete rows per change.
    if changes.len() > 32
        || changes
            .iter()
            .flat_map(|(before, after)| before.iter().chain(after))
            .any(|item| {
                !matches!(
                    item.kind.as_str(),
                    "movie"
                        | "series"
                        | "season"
                        | "episode"
                        | "artist"
                        | "album"
                        | "track"
                        | "book"
                        | "audiobook"
                )
            })
    {
        return notify_catalog_reset(conn, library_id).await;
    }
    if changes.is_empty() {
        return Ok(());
    }
    notify(
        conn,
        &Notice::Catalog {
            library_id,
            changes,
        },
    )
    .await
}

pub(crate) async fn notify_catalog_reset(
    conn: &mut PgConnection,
    library_id: Uuid,
) -> sqlx::Result<()> {
    notify(conn, &Notice::Reset { library_id }).await
}

pub(in crate::http) async fn notify_watch(
    conn: &mut PgConnection,
    account_id: Uuid,
    id: Uuid,
) -> sqlx::Result<()> {
    notify(conn, &Notice::Watch { account_id, id }).await
}

pub(in crate::http) async fn notify_podcast(
    conn: &mut PgConnection,
    feed_key: &str,
    found_at: DateTime<Utc>,
) -> sqlx::Result<()> {
    let feed_key = feed_key.to_owned();
    notify(conn, &Notice::Podcast { feed_key, found_at }).await
}

/// Each HTTP router shares one listener and a bounded ring across its sockets.
#[derive(Clone, Default)]
pub(super) struct Bus(Arc<OnceLock<Lines>>);

#[derive(Clone)]
struct Lines {
    notices: broadcast::Sender<Arc<Notice>>,
    written: broadcast::Sender<Written>,
}

impl Bus {
    pub(super) fn subscribe(
        &self,
        pool: &PgPool,
    ) -> (
        broadcast::Receiver<Arc<Notice>>,
        broadcast::Receiver<Written>,
    ) {
        let lines = self.0.get_or_init(|| {
            let lines = Lines {
                notices: broadcast::channel(256).0,
                written: broadcast::channel(64).0,
            };
            tokio::spawn(listen(pool.clone(), lines.clone()));
            lines
        });
        (lines.notices.subscribe(), lines.written.subscribe())
    }
}

async fn listen(pool: PgPool, lines: Lines) {
    let send = &lines.notices;
    // The sockets that opened while the server began to listen are up to date
    // but for a moment. After a lost connection all may be missing.
    let mut first = true;
    while !pool.is_closed() {
        if let Ok(mut listener) = PgListener::connect_with(&pool).await
            && listener
                .listen_all([CHANNEL, told::CHANNEL, progress::CHANNEL])
                .await
                .is_ok()
        {
            let start = if first { Notice::Started } else { Notice::Gap };
            first = false;
            let _ = send.send(Arc::new(start));
            listener.eager_reconnect(false);
            while let Ok(Some(message)) = listener.try_recv().await {
                // Worker progress feeds the administrator activity snapshot, not the sockets.
                if message.channel() == progress::CHANNEL {
                    progress::record(message.payload());
                    continue;
                }
                if message.channel() == told::CHANNEL {
                    match serde_json::from_str(message.payload()) {
                        Ok(change) => drop(lines.written.send(change)),
                        Err(_) => drop(send.send(Arc::new(Notice::Gap))),
                    }
                    continue;
                }
                let mut notice = serde_json::from_str(message.payload()).unwrap_or(Notice::Gap);
                if let Notice::Measured { file_id, done, to } = &mut notice {
                    let mut asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
                    *to = if *done {
                        asked.remove(file_id).unwrap_or_default()
                    } else {
                        asked.get(file_id).cloned().unwrap_or_default()
                    };
                }
                let _ = send.send(Arc::new(notice));
            }
        }
        let _ = send.send(Arc::new(Notice::Gap));
        sleep(Duration::from_secs(2)).await;
    }
}

#[derive(Serialize)]
pub(super) struct Change {
    op: &'static str,
    id: Uuid,
    library_id: Uuid,
    parent_id: Option<Uuid>,
    previous_parent_id: Option<Uuid>,
    kind: String,
    sections: &'static [&'static str],
}

fn sections(kind: &str) -> &'static [&'static str] {
    match kind {
        "movie" => &["home", "movies"],
        // Metadata changes can shift a series between the TV and Anime shelves.
        "series" | "season" | "episode" => &["home", "tv", "anime"],
        "artist" | "album" | "track" => &["home", "music"],
        "book" => &["home", "books"],
        "audiobook" => &["home", "audiobooks"],
        _ => &["home"],
    }
}

#[derive(Default)]
pub(super) struct Changes(BTreeMap<(Uuid, Uuid), Delta>);

impl Changes {
    pub(super) fn merge(&mut self, library: Uuid, (before, after): Delta) {
        let Some(id) = after.as_ref().or(before.as_ref()).map(|item| item.id) else {
            return;
        };
        self.0
            .entry((library, id))
            .and_modify(|entry| entry.1 = after.clone())
            .or_insert((before, after));
    }

    /// Leave out the titles that the age limit of the account closes.
    pub(super) async fn drop_closed(
        &mut self,
        conn: &mut PgConnection,
        account: Uuid,
    ) -> sqlx::Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        // The whole table: a connection for accounts below 18 does not know the
        // explicit songs that it has to leave out.
        let closed: Vec<Uuid> = sqlx::query_scalar(
            "SELECT e.id FROM public.entities e WHERE e.id=ANY($2)
               AND NOT coalesce(e.min_age,(SELECT age_unrated($1)))<=(SELECT age_ceiling($1))",
        )
        .bind(account)
        .bind(self.0.keys().map(|key| key.1).collect::<Vec<_>>())
        .fetch_all(conn)
        .await?;
        let closed: std::collections::HashSet<Uuid> = closed.into_iter().collect();
        self.0.retain(|key, _| !closed.contains(&key.1));
        Ok(())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn overflow(&self) -> bool {
        self.0.len() > DELTA_LIMIT
    }

    pub(super) fn into_wire(self) -> Vec<Change> {
        self.0
            .into_iter()
            .filter_map(|((library_id, id), (before, after))| {
                let item = after.as_ref().or(before.as_ref())?;
                Some(Change {
                    op: match (before.is_some(), after.is_some()) {
                        (true, true) => "update",
                        (true, false) => "remove",
                        (false, true) => "add",
                        (false, false) => return None,
                    },
                    id,
                    library_id,
                    parent_id: item.parent_id,
                    previous_parent_id: before.as_ref().and_then(|item| item.parent_id),
                    kind: item.kind.clone(),
                    sections: sections(&item.kind),
                })
            })
            .collect()
    }

    pub(super) async fn fallback(
        &mut self,
        conn: &mut PgConnection,
        libraries: &[Uuid],
        since: DateTime<Utc>,
        seen: &mut HashMap<(Uuid, Uuid), String>,
    ) -> sqlx::Result<bool> {
        // The per-library index starts with (library_id, changed_at). Limit before combining libraries.
        let rows: Vec<ChangedRow> = sqlx::query_as(
            "SELECT i.* FROM unnest($1::uuid[]) AS scope(id) CROSS JOIN LATERAL (
                 SELECT e.id,e.library_id,e.parent_id,e.kind,e.available,e.xmin::text AS version,
                        coalesce(uuid_extract_timestamp(e.id),e.added_at) AS made_at,e.changed_at
                 FROM public.entities e WHERE e.library_id=scope.id AND e.changed_at >= $2
                 ORDER BY e.changed_at DESC,e.id LIMIT $3
             ) i ORDER BY i.changed_at DESC,i.id LIMIT $3",
        )
        .bind(libraries)
        .bind(since)
        .bind(DELTA_LIMIT as i64 + 1)
        .fetch_all(conn)
        .await?;
        let overflow = rows.len() > DELTA_LIMIT;
        let mut current = HashMap::with_capacity(rows.len());
        for row in rows {
            let key = (row.library_id, row.id);
            let new_version = seen.get(&key) != Some(&row.version);
            current.insert(key, row.version);
            if overflow || !new_version || self.0.contains_key(&key) {
                continue;
            }
            let item = CatalogEntity {
                id: row.id,
                parent_id: row.parent_id,
                kind: row.kind,
            };
            // `added_at` is the arrival of the file, and the ID holds when Heya
            // made the row.
            let before = (row.made_at < since).then(|| item.clone());
            let after = row.available.then_some(item);
            self.merge(row.library_id, (before, after));
        }
        // Saturated polls trigger a resync; keep the observed versions for the small overlap.
        *seen = current;
        Ok(overflow || self.overflow())
    }
}

#[derive(sqlx::FromRow)]
struct ChangedRow {
    id: Uuid,
    library_id: Uuid,
    parent_id: Option<Uuid>,
    kind: String,
    available: bool,
    version: String,
    made_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reparenting_retains_the_original_parent_and_final_destination() {
        let id = Uuid::from_u128(1);
        let library = Uuid::from_u128(2);
        let item = |parent| CatalogEntity {
            id,
            parent_id: Some(Uuid::from_u128(parent)),
            kind: "episode".into(),
        };
        let mut changes = Changes::default();
        changes.merge(library, (Some(item(3)), Some(item(4))));
        changes.merge(library, (Some(item(4)), Some(item(5))));
        let changes = changes.into_wire();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].op, "update");
        assert_eq!(changes[0].previous_parent_id, Some(Uuid::from_u128(3)));
        assert_eq!(changes[0].parent_id, Some(Uuid::from_u128(5)));
    }
}
