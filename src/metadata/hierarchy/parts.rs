//! Embedded segment titles belong to one physical file. Resolve the segment
//! from all its local slots, even if some siblings already have metadata.
use super::resolve::{episode_title, episode_words};
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(crate) fn same_title(left: &str, right: &str) -> bool {
    let left = episode_title(&left.replace('&', " and "));
    let right = episode_title(&right.replace('&', " and "));
    !left.is_empty() && episode_words(&left) == episode_words(&right)
}

pub(crate) async fn titles(
    pool: &PgPool,
    ids: &[Uuid],
) -> sqlx::Result<BTreeMap<Uuid, BTreeSet<String>>> {
    let mut titles = BTreeMap::<Uuid, BTreeSet<String>>::new();
    if ids.is_empty() {
        return Ok(titles);
    }
    let rows: Vec<(Vec<Uuid>, String)> = sqlx::query_as(
        "WITH tagged AS MATERIALIZED (
            SELECT DISTINCT f.id,d.value FROM entity_files link
            JOIN library_files f ON f.id=link.file_id AND f.status='ok' AND f.class='primary'
              AND NOT f.rescan_needed AND NOT f.inspection_pending
            JOIN library_files_details d ON d.file_id=f.id AND d.key='probe_format_tag_title'
              AND d.ordinal=0 AND length(d.value)<=1024 AND strpos(d.value,'/')>0
            WHERE link.entity_id=ANY($1)
         ) SELECT array_agg(e.id ORDER BY ep.episode_number), t.value
           FROM tagged t JOIN entity_files link ON link.file_id=t.id
           JOIN entities e ON e.id=link.entity_id AND e.available
           JOIN tv_episodes ep ON ep.id=e.id
           GROUP BY t.id,t.value
           HAVING count(*) BETWEEN 2 AND 16 AND count(DISTINCT e.parent_id)=1
              AND count(DISTINCT ep.episode_number)=count(*)
              AND max(ep.episode_number)-min(ep.episode_number)+1=count(*)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    // All siblings determine the part order. Only requested slots may use it.
    let requested: BTreeSet<_> = ids.iter().copied().collect();
    for (slots, value) in rows {
        let parts: Vec<_> = value.split('/').map(str::trim).collect();
        if parts.len() != slots.len()
            || parts.iter().any(|part| {
                let key = episode_title(part);
                key.chars().count() < 3
                    || key.starts_with("episode ")
                    || part.chars().any(char::is_control)
            })
        {
            continue;
        }
        for (slot, part) in slots.into_iter().zip(parts) {
            if requested.contains(&slot) {
                titles.entry(slot).or_default().insert(part.to_owned());
            }
        }
    }
    Ok(titles)
}
