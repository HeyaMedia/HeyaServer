//! Recover contiguous sequences when the file provider and catalog split a
//! season at different points. Never change local ordering or reuse a slot.
use super::{Binding, Child, Client, Detail, Link, Parent, PgPool, Result, Uuid, resolve};
use heya_metadata_client::api::CatalogBulk;
use std::collections::{BTreeMap, BTreeSet};

pub(super) async fn extend(
    pool: &PgPool,
    client: &Client,
    scope: Uuid,
    parent: &Parent,
    children: &[Child],
    links: &[Link],
    bindings: &mut Vec<Binding>,
) -> Result<()> {
    let Some(number) = parent.number.filter(|n| *n > 0) else {
        return Ok(());
    };
    let Some(order) = parent.record.ids.get("tmdb_order") else {
        return Ok(());
    };
    let Some((show, _)) = order.split_once('/') else {
        return Ok(());
    };
    if show.parse::<u64>().is_err() || *order != format!("{show}/{number}") {
        return Ok(());
    }
    let neighbors: Vec<(i32, Uuid)> = sqlx::query_as(
        "SELECT CASE WHEN s.id=$1 AND n.season_number BETWEEN 1900 AND 2100 THEN $2::int
                     ELSE n.season_number END,m.provider_entity_key FROM entities current_season
         JOIN entity_specs tv ON tv.kind='series' AND tv.id=current_season.parent_id AND tv.episode_order IS NULL
         JOIN entities s ON s.parent_id=tv.id AND s.available AND s.kind='season'
         JOIN entity_specs n ON n.kind='season' AND n.id=s.id JOIN entity_metadata m ON m.entity_id=s.id
         WHERE current_season.id=$1 AND (n.season_number BETWEEN greatest(1,$2-1) AND $2+1
           OR (s.id=$1 AND n.season_number BETWEEN 1900 AND 2100))
           AND m.match_state='ready' AND m.provider_entity_key IS NOT NULL AND m.season_order IS NULL
           AND m.dismissed_fingerprint IS NULL AND m.review_choice_key IS NULL",
    ).bind(scope).bind(number).fetch_all(pool).await?;
    if !neighbors.contains(&(number, parent.entity_id)) || neighbors.len() > 3 {
        return Ok(());
    }
    let ids: Vec<_> = neighbors
        .iter()
        .filter(|(n, _)| *n != number)
        .map(|p| p.1)
        .collect();
    let mut other = Vec::new();
    if !ids.is_empty() {
        let Ok(page) = client
            .bulk(&CatalogBulk {
                ids,
                depth: 0,
                language: Some(parent.language.clone()),
                queue_missing: false,
            })
            .await
        else {
            return Ok(());
        };
        for item in page.items {
            let record = item.edition.record;
            let Some(&(season, _)) = neighbors.iter().find(|p| p.1 == record.id) else {
                continue;
            };
            if matches!(record.detail, Detail::Season(_))
                && record.ids.get("tmdb_order") == Some(&format!("{show}/{season}"))
            {
                other.push((season, item.links));
            }
        }
    }
    let mut claimed: BTreeSet<_> = bindings.iter().map(|b| b.entity_id).collect();
    let existing: Vec<Uuid> = sqlx::query_scalar(
        "SELECT m.provider_entity_key FROM entities parent JOIN entities s ON s.parent_id=parent.parent_id
         JOIN entities e ON e.parent_id=s.id AND e.available
         JOIN entity_metadata m ON m.entity_id=e.id
         WHERE parent.id=$1 AND m.provider_entity_key IS NOT NULL",
    ).bind(scope).fetch_all(pool).await?;
    claimed.extend(existing);
    let mut titles = BTreeMap::new();
    for (season, entries) in std::iter::once((number, links))
        .chain(other.iter().map(|(n, links)| (*n, links.as_slice())))
    {
        for link in entries {
            let (Some(pos), Some(id), Some(target)) = (link.position, link.entity_id, &link.target)
            else {
                continue;
            };
            if link.relation != "episode"
                || target.kind != "episode"
                || target.scheme != "tmdb_order"
                || id.is_nil()
                || pos <= 0
                || target.value != format!("{show}/{season}/{pos}")
            {
                continue;
            }
            let title = resolve::episode_title(&link.title);
            if title.chars().count() >= 4 && !title.starts_with("episode ") {
                titles
                    .entry(title)
                    .and_modify(|v| *v = None)
                    .or_insert(Some((season, pos, id, link)));
            }
        }
    }
    let mut slots = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut repeated = BTreeSet::new();
    for child in children {
        let Some(n) = child.number.filter(|n| *n > 0) else {
            continue;
        };
        if child.absolute.is_some()
            || child.kind != "episode"
            || bindings.iter().any(|b| b.local_id == child.id)
        {
            continue;
        }
        let title = resolve::episode_title(&child.title);
        let Some(&Some((season, pos, id, link))) = titles.get(&title) else {
            continue;
        };
        if claimed.contains(&id) {
            continue;
        }
        if !seen.insert(id) {
            repeated.insert(id);
        }
        slots
            .entry(n)
            .and_modify(|v| *v = None)
            .or_insert(Some((season, pos, id, link, child)));
    }
    for (&n, slot) in &slots {
        let Some(&(season, pos, id, link, child)) = slot.as_ref() else {
            continue;
        };
        // Every member needs three consecutive, unambiguous exact titles,
        // with the same offset and target season. An isolated match is unsafe.
        let confirmed = (-2..=0).any(|start| {
            (start..start + 3).all(|offset| {
                n.checked_add(offset)
                    .and_then(|i| slots.get(&i))
                    .and_then(Option::as_ref)
                    .is_some_and(|(s, p, candidate, _, _)| {
                        *s == season
                            && pos.checked_add(offset) == Some(*p)
                            && !repeated.contains(candidate)
                    })
            })
        });
        if confirmed && claimed.insert(id) {
            bindings.push(Binding::new(parent, child, id, link));
        }
    }
    Ok(())
}
