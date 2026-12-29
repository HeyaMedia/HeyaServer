//! What the metadata service said about candidates. A request starts the
//! reads that are missing and waits a short time for them. The reads go on, so
//! that the next request has them.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use heya_metadata_client::{
    Client, Read,
    api::{Detail, Hit, LinkQuery, Record, ReleaseEdition, Search},
};
use sqlx::PgPool;
use tokio::{sync::Semaphore, time::Instant};
use uuid::Uuid;

use crate::metadata::{review_candidates, review_client, sure_album::held};

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Key {
    /// The candidates of an item, by item and lookup receipt.
    Hits(Uuid, Uuid),
    Record(Uuid),
    /// The names of the artists that answer to one name.
    Artist(String),
    /// The edition of a record that is nearest to an album here.
    Songs(Uuid, Uuid),
}

#[derive(Clone)]
enum Value {
    Hits(Arc<Vec<Hit>>),
    Record(Arc<Details>),
    Artist(Arc<Vec<Vec<String>>>),
    /// `None` when no edition with songs is saved.
    Songs(Option<Arc<Nearest>>),
}

/// One edition of a candidate, and which of its songs are here.
pub(super) struct Nearest {
    pub edition: ReleaseEdition,
    pub held: HashSet<usize>,
}

/// The parts of a saved record that help a person choose.
pub(super) struct Details {
    pub title: String,
    /// The title, the original title and the other names.
    pub names: Vec<String>,
    pub year: Option<i32>,
    /// Its picture, or the address of the front cover of a music record, which
    /// the archive may not have.
    pub poster: Option<String>,
    /// The first album that has this recording.
    pub album: Option<String>,
    pub duration_ms: Option<i64>,
    pub runtime: Option<i32>,
    /// The songs of one release. A release group lists none.
    pub songs: Option<i32>,
    pub note: Option<String>,
    /// The credited artists of a music record.
    pub artists: Vec<String>,
    /// The names that the service lists for each credited artist.
    pub artist_names: Vec<Vec<String>>,
}

enum Fetched {
    Done(Value),
    Failed,
    /// The service is still reading the record.
    Later,
}

// Candidate tokens last 15 minutes.
const HITS_TTL: Duration = Duration::from_secs(300);
const TTL: Duration = Duration::from_secs(3600);
const FAILED_TTL: Duration = Duration::from_secs(30);
const ENTRIES_MAX: usize = 20_000;

type Entries = HashMap<Key, (Instant, Option<Value>)>;
static ENTRIES: LazyLock<Mutex<Entries>> = LazyLock::new(Default::default);
static RUNNING: LazyLock<Mutex<HashSet<Key>>> = LazyLock::new(Default::default);
static SLOTS: Semaphore = Semaphore::const_new(12);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The outer `None` means unknown, the inner one a read that failed.
fn get(key: &Key) -> Option<Option<Value>> {
    let entries = lock(&ENTRIES);
    let (at, value) = entries.get(key)?;
    let ttl = match (key, value) {
        (_, None) => FAILED_TTL,
        (Key::Hits(..), _) => HITS_TTL,
        _ => TTL,
    };
    (at.elapsed() < ttl).then(|| value.clone())
}

tokio::task_local! {
    static UNATTENDED: bool;
}

/// Run `work` so that the reads it starts give way to what a person asks for.
pub(super) async fn unattended<F: Future>(work: F) -> F::Output {
    UNATTENDED.scope(true, work).await
}

/// Start reading what is not known yet.
pub(super) fn want(pool: &PgPool, key: Key) {
    let unattended = UNATTENDED.try_with(|v| *v).unwrap_or(false);
    want_as(pool, key, unattended, true);
}

/// Read candidates without their records, for a list that shows no more than
/// what the search said.
pub(super) fn want_alone(pool: &PgPool, key: Key) {
    want_as(pool, key, false, false);
}

fn want_as(pool: &PgPool, key: Key, unattended: bool, records: bool) {
    if get(&key).is_some() || !lock(&RUNNING).insert(key.clone()) {
        return;
    }
    let pool = pool.clone();
    tokio::spawn(async move {
        let fetched = {
            let _slot = SLOTS.acquire().await;
            tokio::time::timeout(
                Duration::from_secs(15),
                fetch(&pool, &key, unattended, records),
            )
            .await
            .unwrap_or(Fetched::Failed)
        };
        let value = match fetched {
            Fetched::Done(value) => Some(Some(value)),
            // A refusal for lack of room says nothing about the record.
            Fetched::Failed if unattended => None,
            Fetched::Failed => Some(None),
            Fetched::Later => None,
        };
        if let Some(value) = value {
            let mut entries = lock(&ENTRIES);
            if entries.len() >= ENTRIES_MAX {
                entries.clear();
            }
            entries.insert(key.clone(), (Instant::now(), value));
        }
        lock(&RUNNING).remove(&key);
    });
}

/// Wait until these reads are over, but no longer than `until`.
pub(super) async fn wait(keys: &[Key], until: Instant) {
    while Instant::now() < until {
        let busy = {
            let running = lock(&RUNNING);
            keys.iter().any(|key| running.contains(key))
        };
        if !busy {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Tell the clients of administrators when the reads that a page did not wait
/// for are over. Without anything new nothing is told, or a client that reads
/// again would never stop.
pub(super) fn tell_later(pool: &PgPool, item: Uuid, mut keys: Vec<Key>) {
    if UNATTENDED.try_with(|v| *v).unwrap_or(false) {
        return;
    }
    {
        let running = lock(&RUNNING);
        keys.retain(|key| running.contains(key));
    }
    if keys.is_empty() {
        return;
    }
    let pool = pool.clone();
    tokio::spawn(async move {
        wait(&keys, Instant::now() + Duration::from_secs(20)).await;
        if keys.iter().all(|key| get(key).is_none()) {
            return;
        }
        let library: Result<Option<Uuid>, _> =
            sqlx::query_scalar("SELECT library_id FROM entities WHERE id=$1")
                .bind(item)
                .fetch_optional(&pool)
                .await;
        if let Ok(Some(library)) = library {
            let of = format!("/v1/admin/libraries/{library}/review");
            crate::http::tell_administrators(&pool, &of).await;
        }
    });
}

pub(super) fn hits(item: Uuid, receipt: Uuid) -> Option<Option<Arc<Vec<Hit>>>> {
    get(&Key::Hits(item, receipt)).map(|value| match value {
        Some(Value::Hits(hits)) => Some(hits),
        _ => None,
    })
}

pub(super) fn record(id: Uuid) -> Option<Option<Arc<Details>>> {
    get(&Key::Record(id)).map(|value| match value {
        Some(Value::Record(details)) => Some(details),
        _ => None,
    })
}

pub(super) fn artist(name: &str) -> Option<Option<Arc<Vec<Vec<String>>>>> {
    get(&Key::Artist(name.to_owned())).map(|value| match value {
        Some(Value::Artist(names)) => Some(names),
        _ => None,
    })
}

/// The outer `None` means unknown, the inner one that no songs are known.
pub(super) fn songs(album: Uuid, record: Uuid) -> Option<Option<Arc<Nearest>>> {
    get(&Key::Songs(album, record)).map(|value| match value {
        Some(Value::Songs(found)) => found,
        _ => None,
    })
}

/// The edition that has most of our songs, and then the one whose number of
/// songs is nearest.
fn nearest(
    ours: &[(String, Option<i64>)],
    editions: Vec<ReleaseEdition>,
    record: Uuid,
) -> Option<Nearest> {
    editions
        .into_iter()
        .filter(|e| (e.id == record || e.group == Some(record)) && !e.songs.is_empty())
        .map(|edition| Nearest {
            held: held(ours, &edition.songs),
            edition,
        })
        // The first of equal ones: the service puts the best edition first.
        .rev()
        .max_by_key(|found| {
            let more = found.edition.songs.len().abs_diff(ours.len());
            (found.held.len(), std::cmp::Reverse(more))
        })
}

async fn fetch(pool: &PgPool, key: &Key, unattended: bool, records: bool) -> Fetched {
    if let Key::Hits(item, _) = key {
        return match review_candidates(pool, *item).await {
            Ok(hits) => {
                for id in hits.iter().filter_map(|hit| hit.id).filter(|_| records) {
                    want_as(pool, Key::Record(id), unattended, true);
                }
                Fetched::Done(Value::Hits(Arc::new(hits)))
            }
            Err(error) => {
                tracing::warn!(target: "heya::http::admin::metadata::cache", item = %item, %error, "could not read metadata review candidates");
                Fetched::Failed
            }
        };
    }
    let client = if unattended {
        super::grouping::unattended_client().cloned()
    } else {
        review_client().ok()
    };
    let Some(client) = client else {
        return Fetched::Failed;
    };
    match key {
        Key::Record(id) => match client.record(*id, None, None).await {
            Ok(Read::Found { value, .. }) => Fetched::Done(Value::Record(Arc::new(
                details(&client, value.record).await,
            ))),
            Ok(Read::Pending(_)) => Fetched::Later,
            _ => Fetched::Failed,
        },
        Key::Artist(name) => {
            let search = Search {
                q: name.clone(),
                kind: Some("artist".into()),
                limit: Some(5),
                ..Default::default()
            };
            let Ok(found) = client.search(&search).await else {
                return Fetched::Failed;
            };
            let mut names = Vec::new();
            for id in found.iter().filter_map(|hit| hit.id) {
                if let Ok(Read::Found { value, .. }) = client.record(id, None, None).await {
                    names.push(all_names(&value.record));
                }
            }
            Fetched::Done(Value::Artist(Arc::new(names)))
        }
        Key::Songs(album, record) => {
            let ours: Vec<(String, Option<i64>)> = match sqlx::query_as(
                "SELECT title,duration_ms FROM entities
                 WHERE parent_id=$1 AND kind='track' AND available",
            )
            .bind(album)
            .fetch_all(pool)
            .await
            {
                Ok(ours) => ours,
                Err(_) => return Fetched::Failed,
            };
            match client.editions(*record, ours.len()).await {
                Ok(found) => Fetched::Done(Value::Songs(
                    nearest(&ours, found.editions, *record).map(Arc::new),
                )),
                Err(_) => Fetched::Failed,
            }
        }
        Key::Hits(..) => Fetched::Failed,
    }
}

/// The archive's front cover of a release or release group.
pub(super) fn front_cover(kind: &str, id: Uuid) -> String {
    format!("https://coverartarchive.org/{kind}/{id}/front-500")
}

/// The earliest release that a recording is on, with its title.
async fn first_release(client: &Client, recording: Uuid) -> Option<(Uuid, String)> {
    let query = LinkQuery {
        relation: Some("release".into()),
        limit: Some(100),
        ..Default::default()
    };
    let page = client.links(recording, &query).await.ok()?;
    page.links
        .into_iter()
        .filter_map(|link| {
            let target = link.target.filter(|t| t.scheme == "musicbrainz")?;
            Some((link.date, target.value.parse().ok()?, link.title))
        })
        .min_by_key(|(date, ..)| (date.is_none(), date.clone()))
        .map(|(_, id, title)| (id, title))
}

fn all_names(record: &Record) -> Vec<String> {
    let mut names = vec![record.title.clone()];
    names.extend(record.original_title.clone());
    names.extend(record.aliases.iter().cloned());
    names
}

fn year(date: Option<&str>) -> Option<i32> {
    date?.get(..4)?.parse().ok()
}

fn note(record: &Record) -> Option<String> {
    let mut parts: Vec<Option<String>> = Vec::new();
    match &record.detail {
        Detail::Artist(artist) => {
            parts.push(artist.category.clone());
            parts.push(artist.country.clone().or_else(|| artist.area.clone()));
            parts.push(artist.disambiguation.clone());
            parts.push(year(record.date.as_deref()).map(|year| format!("from {year}")));
        }
        Detail::ReleaseGroup(album) => {
            parts.push(album.primary_type.clone());
            parts.extend(album.secondary_types.iter().cloned().map(Some));
            parts.push(album.disambiguation.clone());
        }
        Detail::Release(release) => parts.push(release.country.clone()),
        Detail::Recording(recording) => parts.push(recording.disambiguation.clone()),
        _ => {}
    }
    let parts: Vec<_> = parts
        .into_iter()
        .flatten()
        .filter(|part| !part.trim().is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

async fn details(client: &Client, record: Record) -> Details {
    let mut artists = Vec::new();
    let mut artist_names = Vec::new();
    if matches!(
        record.detail,
        Detail::ReleaseGroup(_) | Detail::Release(_) | Detail::Recording(_)
    ) {
        let query = LinkQuery {
            relation: Some("artist_credit".into()),
            ..Default::default()
        };
        if let Ok(page) = client.links(record.id, &query).await {
            for link in page.links.into_iter().take(4) {
                if let Some(id) = link.entity_id
                    && let Ok(Read::Found { value, .. }) = client.record(id, None, None).await
                {
                    artist_names.push(all_names(&value.record));
                }
                artists.push(link.title);
            }
        }
    }
    let musicbrainz = record
        .ids
        .get("musicbrainz")
        .and_then(|id| id.parse::<Uuid>().ok());
    let mut cover = None;
    let mut album = None;
    match (&record.detail, musicbrainz) {
        (Detail::ReleaseGroup(_), Some(id)) => cover = Some(front_cover("release-group", id)),
        (Detail::Release(_), Some(id)) => cover = Some(front_cover("release", id)),
        (Detail::Recording(_), _) => {
            if let Some((id, title)) = first_release(client, record.id).await {
                cover = Some(front_cover("release", id));
                album = Some(title);
            }
        }
        _ => {}
    }
    Details {
        title: record.title.clone(),
        names: all_names(&record),
        year: year(record.date.as_deref()),
        poster: serde_json::to_value(&record.artwork)
            .ok()
            .and_then(|images| crate::http::choose_artwork(&images, "poster"))
            .or(cover),
        album,
        duration_ms: match &record.detail {
            Detail::Recording(recording) => recording.duration_ms,
            _ => None,
        },
        runtime: match &record.detail {
            Detail::Movie(film) => film.runtime.filter(|minutes| *minutes > 0),
            _ => None,
        },
        songs: match &record.detail {
            Detail::Release(release) => release
                .media
                .iter()
                .map(|medium| medium.track_count)
                .sum::<Option<i32>>()
                .filter(|songs| *songs > 0),
            _ => None,
        },
        note: note(&record),
        artists,
        artist_names,
    }
}

#[cfg(test)]
mod tests {
    use heya_metadata_client::api::EditionSong;

    use super::*;

    fn edition(group: Uuid, title: &str, songs: &[(&str, i64)]) -> ReleaseEdition {
        ReleaseEdition {
            id: Uuid::now_v7(),
            group: Some(group),
            title: title.into(),
            songs: songs
                .iter()
                .map(|(title, seconds)| EditionSong {
                    title: (*title).into(),
                    duration_ms: Some(seconds * 1000),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn the_edition_with_our_songs_is_the_nearest() {
        let group = Uuid::now_v7();
        let ours = [
            ("One".to_owned(), Some(200_000)),
            ("Two".to_owned(), Some(240_000)),
        ];
        let live = edition(group, "live", &[("One", 300), ("Two", 400)]);
        let long = edition(group, "long", &[("One", 200), ("Two", 240), ("Three", 180)]);
        let plain = edition(group, "plain", &[("One", 200), ("Two", 240)]);
        let again = edition(group, "again", &[("One", 200), ("Two", 240)]);
        let other = edition(Uuid::now_v7(), "other", &[("One", 200), ("Two", 240)]);
        let found = nearest(&ours, vec![other, live, long, plain, again], group).unwrap();
        assert_eq!(found.edition.title, "plain");
        assert_eq!(found.held, HashSet::from([0, 1]));
        assert!(nearest(&ours, vec![edition(group, "empty", &[])], group).is_none());
    }
}
