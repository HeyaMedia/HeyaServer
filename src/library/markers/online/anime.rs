//! The Fribb anime list maps a series, season and episode to the MyAnimeList
//! entry that AniSkip knows.
use std::{
    io::Write,
    path::PathBuf,
    sync::{Arc, LazyLock},
    time::{Duration, Instant, SystemTime},
};

use serde_json::Value;
use tokio::sync::Mutex;

use super::sources::{base, body, client};

const REFRESH: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const RETRY: Duration = Duration::from_secs(60 * 60);
const MAX_LIST: usize = 40 << 20;

static URL: LazyLock<String> = LazyLock::new(|| {
    base(
        "HEYA_ANIME_LIST_URL",
        "https://raw.githubusercontent.com/Fribb/anime-lists/master/anime-list-mini.json",
    )
});

#[derive(Debug)]
struct Entry {
    anidb: Option<u64>,
    mal: Option<u64>,
    anilist: Option<u64>,
    tvdb: Option<u64>,
    season: Option<i64>,
    offset: i64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Mapped {
    pub mal: u64,
    pub episode: i64,
    pub anilist: Option<u64>,
}

#[derive(Default)]
struct List {
    entries: Option<Arc<Vec<Entry>>>,
    fetched: Option<SystemTime>,
    failed: Option<Instant>,
}

static LIST: LazyLock<Mutex<List>> = LazyLock::new(Mutex::default);

/// An error means that the list could not be read, so the answer is unknown.
pub(super) async fn map(
    tvdb: Option<u64>,
    anidb: Option<u64>,
    season: i32,
    episode: i32,
) -> Result<Option<Mapped>, ()> {
    let entries = entries().await.ok_or(())?;
    Ok(find(&entries, tvdb, anidb, season.into(), episode.into()))
}

fn find(
    entries: &[Entry],
    tvdb: Option<u64>,
    anidb: Option<u64>,
    season: i64,
    episode: i64,
) -> Option<Mapped> {
    let pick = |mut matching: Vec<&Entry>| {
        // The last entry that starts before this episode holds it.
        matching.sort_by_key(|entry| entry.offset);
        matching.into_iter().rev().find_map(|entry| {
            let mal = entry.mal?;
            (entry.season.is_none_or(|own| own == season) && episode > entry.offset).then(|| {
                Mapped {
                    mal,
                    episode: episode - entry.offset,
                    anilist: entry.anilist,
                }
            })
        })
    };
    let by = |id: Option<u64>, of: fn(&Entry) -> Option<u64>| {
        id.and_then(|id| {
            pick(
                entries
                    .iter()
                    .filter(|entry| of(entry) == Some(id))
                    .collect(),
            )
        })
    };
    by(tvdb, |entry| entry.tvdb).or_else(|| by(anidb, |entry| entry.anidb))
}

/// Read the fields that are used. One odd entry does not spoil the list.
fn parse(bytes: &[u8]) -> Option<Vec<Entry>> {
    let rows: Vec<Value> = serde_json::from_slice(bytes).ok()?;
    let id = |value: &Value| {
        let value = value
            .as_array()
            .and_then(|all| all.first())
            .unwrap_or(value);
        value
            .as_u64()
            .or_else(|| value.as_str()?.parse().ok())
            .filter(|&id| id > 0)
    };
    let entries: Vec<_> = rows
        .iter()
        .map(|row| Entry {
            anidb: id(&row["anidb_id"]),
            mal: id(&row["mal_id"]),
            anilist: id(&row["anilist_id"]),
            tvdb: id(&row["tvdb_id"]),
            season: row["season"]["tvdb"].as_i64(),
            offset: row["episode_offset"]["tvdb"].as_i64().unwrap_or(0),
        })
        .collect();
    (!entries.is_empty()).then_some(entries)
}

fn path() -> PathBuf {
    crate::storage::dir("markers").join("anime-list-mini.json")
}

fn fresh(time: SystemTime) -> bool {
    time.elapsed().map_or(true, |age| age < REFRESH)
}

/// The list from memory, the cached file or a download, in that order. A stale
/// copy stays in use when the download fails.
async fn entries() -> Option<Arc<Vec<Entry>>> {
    let mut list = LIST.lock().await;
    if list.entries.is_none()
        && let Some((entries, fetched)) = tokio::task::spawn_blocking(cached).await.ok().flatten()
    {
        list.entries = Some(Arc::new(entries));
        list.fetched = Some(fetched);
    }
    if !list.fetched.is_some_and(fresh) && list.failed.is_none_or(|at| at.elapsed() >= RETRY) {
        match download().await {
            Some(entries) => {
                list.entries = Some(Arc::new(entries));
                list.fetched = Some(SystemTime::now());
                list.failed = None;
            }
            // Without any copy, the next lookup tries again.
            None if list.entries.is_some() => list.failed = Some(Instant::now()),
            None => {}
        }
    }
    list.entries.clone()
}

fn cached() -> Option<(Vec<Entry>, SystemTime)> {
    let path = path();
    let metadata = std::fs::metadata(&path).ok()?;
    if metadata.len() > MAX_LIST as u64 {
        return None;
    }
    let entries = parse(&std::fs::read(&path).ok()?)?;
    Some((entries, metadata.modified().ok()?))
}

async fn download() -> Option<Vec<Entry>> {
    let response = client()?.get(URL.as_str()).send().await.ok()?;
    let response = response.error_for_status().ok()?;
    let bytes = body(response, MAX_LIST).await.ok()?;
    tokio::task::spawn_blocking(move || {
        let entries = parse(&bytes)?;
        // The cache is best effort. A reader sees the old or the whole new file.
        let path = path();
        let _ = (|| -> std::io::Result<()> {
            let root = crate::storage::dir("markers");
            std::fs::create_dir_all(&root)?;
            let mut temp = tempfile::NamedTempFile::new_in(&root)?;
            temp.write_all(&bytes)?;
            temp.persist(path).map_err(|error| error.error)?;
            Ok(())
        })();
        Some(entries)
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_episode_maps_through_season_and_offset() {
        let entries = parse(
            br#"[
                {"anidb_id":1,"mal_id":10,"anilist_id":100,"tvdb_id":5,"season":{"tvdb":1}},
                {"anidb_id":2,"mal_id":20,"tvdb_id":5,"season":{"tvdb":1},"episode_offset":{"tvdb":12}},
                {"anidb_id":3,"mal_id":"30","tvdb_id":5,"season":{"tvdb":2}},
                {"anidb_id":4,"tvdb_id":"unknown"}
            ]"#,
        )
        .unwrap();
        let mapped = |season, episode| {
            find(&entries, Some(5), None, season, episode).map(|m| (m.mal, m.episode, m.anilist))
        };
        assert_eq!(mapped(1, 12), Some((10, 12, Some(100))));
        assert_eq!(mapped(1, 13), Some((20, 1, None)));
        assert_eq!(mapped(2, 3), Some((30, 3, None)));
        assert_eq!(mapped(3, 1), None);
        assert_eq!(
            find(&entries, None, Some(3), 2, 4).map(|m| (m.mal, m.episode)),
            Some((30, 4))
        );
    }
}
