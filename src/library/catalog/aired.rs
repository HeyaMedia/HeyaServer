//! Give an episode that is named by its air date a season and episode number.
//! The numbers come from the episode lists in the series document. A date
//! without exactly one episode keeps the file out of the catalog, for review.
use std::collections::HashMap;

use anyhow::Result;
use serde::Deserialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{super::parse::Entry, plan::series_key};
use crate::metadata::SeasonList;

/// The file issue of a dated episode that no list places.
pub const UNMATCHED: &str = "unmatched_air_date";

/// Regular episodes win over specials of the same day. Two episodes of one day
/// cannot be told apart by date.
fn find(lists: &[SeasonList], entry: &Entry) -> Option<(i32, i32)> {
    let date = entry.aired?;
    let found: Vec<_> = lists
        .iter()
        .filter(|list| entry.season.is_none_or(|season| season == list.number))
        .flat_map(|list| {
            list.episodes
                .iter()
                .filter(|episode| episode.date == Some(date))
                .map(|episode| (list.number, episode.number))
        })
        .collect();
    let regular: Vec<_> = found.iter().filter(|slot| slot.0 > 0).collect();
    match (regular.as_slice(), found.as_slice()) {
        ([slot], _) => Some(**slot),
        ([], [slot]) => Some(*slot),
        _ => None,
    }
}

async fn lists(conn: &mut PgConnection, library: Uuid, key: &str) -> Result<Vec<SeasonList>> {
    let document: Option<String> = sqlx::query_scalar(
        "SELECT m.document_key FROM entities e JOIN entity_specs s ON s.kind='series' AND s.id=e.id
         JOIN entity_metadata m ON m.entity_id=e.id
         WHERE e.library_id=$1 AND e.entity_key=$2 AND NOT s.anime AND s.episode_order IS NULL
           AND m.match_state='ready' AND m.season_order IS NULL AND m.document_key IS NOT NULL",
    )
    .bind(library)
    .bind(key)
    .fetch_optional(conn)
    .await?;
    let Some(document) = document else {
        return Ok(Vec::new());
    };
    match crate::metadata::document(&document).await {
        Ok(document) => {
            Ok(Vec::<SeasonList>::deserialize(&document["season_lists"]).unwrap_or_default())
        }
        Err(error) => {
            tracing::warn!(%error, "could not read episode lists");
            Ok(Vec::new())
        }
    }
}

/// Return the replacement of each dated entry, and the files without a place. A
/// file that the lists cannot place now keeps the episode that it already has.
pub(super) async fn place(
    conn: &mut PgConnection,
    library: Uuid,
    entries: &[(Uuid, Option<Entry>)],
) -> Result<(HashMap<Uuid, Option<Entry>>, Vec<Uuid>)> {
    let mut placed = HashMap::new();
    let mut unmatched = Vec::new();
    let mut series = HashMap::new();
    for (file, entry) in entries {
        let Some(entry) = entry.as_ref().filter(|entry| entry.aired.is_some()) else {
            continue;
        };
        let key = series_key(false, entry);
        if !series.contains_key(&key) {
            let found = lists(conn, library, &key).await?;
            series.insert(key.clone(), found);
        }
        let mut slot = find(&series[&key], entry);
        if slot.is_none() {
            slot = sqlx::query_as(
                "SELECT s.season_number,t.episode_number FROM entity_files ef
                 JOIN entity_specs t ON t.kind='episode' AND t.id=ef.entity_id JOIN entities e ON e.id=t.id
                 JOIN entity_specs s ON s.kind='season' AND s.id=e.parent_id
                 WHERE ef.file_id=$1 ORDER BY 1,2 LIMIT 1",
            )
            .bind(file)
            .fetch_optional(&mut *conn)
            .await?;
        }
        let replacement = slot.map(|(season, number)| Entry {
            season: Some(season),
            episodes: vec![number],
            ..entry.clone()
        });
        if replacement.is_none() {
            unmatched.push(*file);
        }
        placed.insert(*file, replacement);
    }
    Ok((placed, unmatched))
}

/// Try the unplaced dated files of these libraries again, after their episode
/// lists changed. The processing queue picks them up.
pub async fn retry(pool: &sqlx::PgPool, libraries: &[Uuid]) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE library_files SET inspection_pending=true,retry_count=0,last_error=NULL
         WHERE library_id=ANY($1) AND class='primary' AND status='ok' AND NOT rescan_needed
           AND last_error=$2",
    )
    .bind(libraries)
    .bind(UNMATCHED)
    .execute(pool)
    .await?;
    Ok(())
}
