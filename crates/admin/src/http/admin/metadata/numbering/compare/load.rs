//! The stored data that the comparison reads. Each statement reads plain
//! columns by an index, one at a time, so that browsing does not wait for it.

use std::collections::{BTreeMap, HashMap, HashSet};

use sqlx::PgPool;
use uuid::Uuid;

/// Keys per statement, to keep each one short.
const CHUNK: usize = 2000;

/// One episode of one file, as linked now.
pub(super) struct Linked {
    pub file_id: Uuid,
    pub episode: Uuid,
    pub number: i32,
    pub season_id: Uuid,
    pub series: Uuid,
    pub title: String,
}

/// An episode of a series of the library.
pub(super) struct Local {
    pub series: Uuid,
    pub episode: Uuid,
    pub season: i32,
    pub number: i32,
    pub title: String,
    pub record: Option<Uuid>,
    pub available: bool,
}

/// What the info file of one episode file says.
#[derive(Default)]
pub(in super::super) struct Info {
    pub title: Option<String>,
    /// TVDB first.
    pub ids: Vec<(&'static str, String)>,
}

pub(super) struct Stored {
    /// Files with a title inside the video, and that title.
    pub titled: BTreeMap<Uuid, Vec<Linked>>,
    pub tags: HashMap<Uuid, String>,
    /// Files whose info file has an ID, when none of their episodes has one of
    /// its IDs.
    pub odd: BTreeMap<Uuid, Vec<Linked>>,
    pub infos: HashMap<Uuid, Info>,
    /// Every episode of the series concerned.
    pub local: Vec<Local>,
    /// The stored episodes that hold an ID, by series, source and value.
    pub holders: HashMap<(Uuid, &'static str, String), Vec<Uuid>>,
    pub names: HashMap<Uuid, String>,
    /// IMDb IDs that say nothing about an episode: the series' own, and those
    /// that two files of the series carry.
    pub vague: HashSet<(Uuid, String)>,
}

fn source(key: &str) -> Option<&'static str> {
    match key {
        "tvdb" | "nfo_tvdb" => Some("tvdb"),
        "imdb" | "nfo_imdb" => Some("imdb"),
        _ => None,
    }
}

/// Rows of `(owner, key, value)` read by the owners in chunks.
async fn by_key(
    pool: &PgPool,
    query: &'static str,
    ids: &[Uuid],
) -> sqlx::Result<Vec<(Uuid, String, String)>> {
    let mut rows = Vec::new();
    for chunk in ids.chunks(CHUNK) {
        rows.extend(sqlx::query_as(query).bind(chunk).fetch_all(pool).await?);
    }
    Ok(rows)
}

/// What the info files beside these files say.
pub(in super::super) async fn infos(
    pool: &PgPool,
    library: Uuid,
    files: &[Uuid],
) -> sqlx::Result<HashMap<Uuid, Info>> {
    let mut sidecars: HashMap<Uuid, Uuid> = HashMap::new();
    for chunk in files.chunks(CHUNK) {
        let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT id,primary_file_id FROM library_files
             WHERE primary_file_id=ANY($1) AND library_id=$2 AND class='sidecar'
               AND status<>'missing' AND right(path,4)='.nfo'",
        )
        .bind(chunk)
        .bind(library)
        .fetch_all(pool)
        .await?;
        sidecars.extend(rows);
    }
    let mut ids: Vec<Uuid> = sidecars.keys().copied().collect();
    ids.sort_unstable();
    let rows = by_key(
        pool,
        "SELECT file_id,key,value FROM file_details
         WHERE file_id=ANY($1) AND key IN ('nfo_kind','nfo_title','nfo_tvdb','nfo_imdb')
           AND ordinal=0",
        &ids,
    )
    .await?;
    let episodes: HashSet<Uuid> = rows
        .iter()
        .filter(|(_, key, value)| key == "nfo_kind" && value == "episodedetails")
        .map(|row| row.0)
        .collect();
    let mut found: HashMap<Uuid, Info> = HashMap::new();
    for (sidecar, key, value) in rows {
        let Some(&file) = sidecars
            .get(&sidecar)
            .filter(|_| episodes.contains(&sidecar))
        else {
            continue;
        };
        let info = found.entry(file).or_default();
        match source(&key) {
            Some("tvdb") => info.ids.insert(0, ("tvdb", value)),
            Some(imdb) => info.ids.push((imdb, value)),
            None if key == "nfo_title" => info.title = Some(value),
            None => {}
        }
    }
    Ok(found)
}

/// The stored data of a library, or of one series. Files that a person placed
/// by hand are settled and left out.
pub(super) async fn read(
    pool: &PgPool,
    library: Uuid,
    series: Option<Uuid>,
) -> sqlx::Result<Stored> {
    let seasons: Vec<(Uuid, Uuid, i32)> = sqlx::query_as(
        "SELECT s.id,s.parent_id,n.season_number FROM entities s JOIN entity_specs n ON n.kind='season' AND n.id=s.id
         WHERE s.library_id=$1 AND s.kind='season' AND ($2::uuid IS NULL OR s.parent_id=$2)",
    )
    .bind(library)
    .bind(series)
    .fetch_all(pool)
    .await?;
    let seasons: HashMap<Uuid, (Uuid, i32)> = seasons
        .into_iter()
        .map(|(id, series, number)| (id, (series, number)))
        .collect();
    let season_ids: Vec<Uuid> = seasons.keys().copied().collect();
    type Episode = (Uuid, Uuid, i32, String, bool, Option<Uuid>);
    let episodes: Vec<Episode> = sqlx::query_as(
        "SELECT e.id,e.parent_id,t.episode_number,e.display_title,e.available,m.provider_entity_key
         FROM entities e JOIN entity_specs t ON t.kind='episode' AND t.id=e.id
         LEFT JOIN entity_metadata m ON m.entity_id=e.id
         WHERE e.parent_id=ANY($1) AND e.kind='episode'",
    )
    .bind(&season_ids)
    .fetch_all(pool)
    .await?;
    let by_episode: HashMap<Uuid, &Episode> = episodes.iter().map(|e| (e.0, e)).collect();

    let links: Vec<(Uuid, Uuid)> = match series {
        None => {
            sqlx::query_as("SELECT entity_id,file_id FROM entity_files WHERE library_id=$1")
                .bind(library)
                .fetch_all(pool)
                .await?
        }
        Some(_) => {
            let ids: Vec<Uuid> = episodes.iter().map(|e| e.0).collect();
            sqlx::query_as("SELECT entity_id,file_id FROM entity_files WHERE entity_id=ANY($1)")
                .bind(ids)
                .fetch_all(pool)
                .await?
        }
    };
    let mut files: Vec<Uuid> = links
        .iter()
        .filter(|(episode, _)| by_episode.get(episode).is_some_and(|e| e.4))
        .map(|link| link.1)
        .collect();
    files.sort_unstable();
    files.dedup();
    let mut present: HashSet<Uuid> = HashSet::new();
    for chunk in files.chunks(CHUNK) {
        let rows: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM library_files
             WHERE id=ANY($1) AND class='primary' AND status<>'missing'",
        )
        .bind(chunk)
        .fetch_all(pool)
        .await?;
        present.extend(rows);
    }
    // The key is a literal so that the partial index on assigned rows serves it.
    let assigned: Vec<Uuid> = sqlx::query_scalar(
        "SELECT d.file_id FROM file_details d JOIN library_files f ON f.id=d.file_id
         WHERE d.key='assigned' AND d.ordinal=0 AND f.library_id=$1",
    )
    .bind(library)
    .fetch_all(pool)
    .await?;
    for file in assigned {
        present.remove(&file);
    }
    let tags: HashMap<Uuid, String> = by_key(
        pool,
        "SELECT file_id,key,value FROM file_details
         WHERE file_id=ANY($1) AND key='probe_format_tag_title' AND ordinal=0",
        &files,
    )
    .await?
    .into_iter()
    .map(|(file, _, value)| (file, value))
    .collect();
    files.retain(|file| present.contains(file));
    let infos = infos(pool, library, &files).await?;

    let mut linked: BTreeMap<Uuid, Vec<Linked>> = BTreeMap::new();
    for (episode, file_id) in links {
        let Some(e) = by_episode.get(&episode).filter(|e| e.4) else {
            continue;
        };
        let Some(&(series, _)) = seasons.get(&e.1) else {
            continue;
        };
        if present.contains(&file_id) {
            linked.entry(file_id).or_default().push(Linked {
                file_id,
                episode,
                number: e.2,
                season_id: e.1,
                series,
                title: e.3.clone(),
            });
        }
    }
    for rows in linked.values_mut() {
        rows.sort_by_key(|row| row.number);
    }

    let mut shows: Vec<Uuid> = seasons.values().map(|season| season.0).collect();
    shows.sort_unstable();
    shows.dedup();
    let mut keyed: Vec<Uuid> = episodes.iter().map(|e| e.0).chain(shows.clone()).collect();
    keyed.sort_unstable();
    let identified = by_key(
        pool,
        "SELECT entity_id,key,value FROM entity_fields
         WHERE field_type='detail' AND entity_id=ANY($1) AND key IN ('tvdb','imdb')",
        &keyed,
    )
    .await?;
    let names: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id,display_title FROM entities WHERE id=ANY($1)")
            .bind(&shows)
            .fetch_all(pool)
            .await?;

    let mut vague = HashSet::new();
    let mut own: HashMap<Uuid, Vec<(&'static str, String)>> = HashMap::new();
    let mut holders: HashMap<(Uuid, &'static str, String), Vec<Uuid>> = HashMap::new();
    for (entity, key, value) in identified {
        let Some(source) = source(&key) else {
            continue;
        };
        match by_episode.get(&entity).and_then(|e| seasons.get(&e.1)) {
            Some(&(series, _)) => {
                holders
                    .entry((series, source, value.clone()))
                    .or_default()
                    .push(entity);
                own.entry(entity).or_default().push((source, value));
            }
            None if source == "imdb" => {
                vague.insert((entity, value));
            }
            None => {}
        }
    }
    let mut carried: HashMap<(Uuid, &str), usize> = HashMap::new();
    for (file, rows) in &linked {
        for (source, value) in infos.get(file).map_or(&[][..], |info| &info.ids) {
            if *source == "imdb" {
                *carried.entry((rows[0].series, value)).or_default() += 1;
            }
        }
    }
    vague.extend(
        carried
            .into_iter()
            .filter(|(_, files)| *files > 1)
            .map(|((series, value), _)| (series, value.to_owned())),
    );

    let mut titled = BTreeMap::new();
    let mut odd = BTreeMap::new();
    for (file, rows) in linked {
        let named_here = |(source, value): &(&str, String)| {
            rows.iter().any(|row| {
                own.get(&row.episode)
                    .is_some_and(|ids| ids.iter().any(|(s, v)| s == source && v == value))
            })
        };
        let doubted = infos
            .get(&file)
            .is_some_and(|info| !info.ids.is_empty() && !info.ids.iter().any(named_here));
        let copy = |rows: &[Linked]| {
            rows.iter()
                .map(|row| Linked {
                    title: row.title.clone(),
                    ..*row
                })
                .collect::<Vec<_>>()
        };
        if doubted {
            odd.insert(file, copy(&rows));
        }
        if tags.contains_key(&file) {
            titled.insert(file, rows);
        }
    }

    let wanted: HashSet<Uuid> = titled
        .values()
        .chain(odd.values())
        .map(|rows: &Vec<Linked>| rows[0].series)
        .collect();
    let local = episodes
        .into_iter()
        .filter_map(|(episode, season, number, title, available, record)| {
            let &(series, season) = seasons.get(&season)?;
            wanted.contains(&series).then_some(Local {
                series,
                episode,
                season,
                number,
                title,
                record,
                available,
            })
        })
        .collect();
    Ok(Stored {
        titled,
        tags,
        odd,
        infos,
        local,
        holders,
        names: names.into_iter().collect(),
        vague,
    })
}
