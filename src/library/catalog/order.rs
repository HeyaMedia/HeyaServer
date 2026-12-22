//! Translate scanner identities into published season slots without changing file ownership.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use heya_metadata_client::api::{Link, SeasonRange};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    plan::{episode_key, season_key},
    project,
};
use crate::http::{CatalogEntity, notify_catalog_batch};

type Slot = (i32, i32);
type Binding = (Uuid, String, Uuid);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Destination {
    slot: Slot,
    episode: Option<Uuid>,
    season: Option<Uuid>,
}

// Duplicate evidence is fine. Never choose between incompatible placements by arrival order.
fn claim<K: Ord, V: Copy + Eq>(map: &mut BTreeMap<K, Option<V>>, key: K, value: V) {
    map.entry(key)
        .and_modify(|saved| {
            if *saved != Some(value) {
                *saved = None;
            }
        })
        .or_insert(Some(value));
}

fn index(
    series: &str,
    anime: bool,
    links: &[Link],
    ranges: &[SeasonRange],
) -> BTreeMap<String, Option<Destination>> {
    let mut seasons = BTreeMap::new();
    let mut slots = BTreeMap::new();
    let season_kind = if anime { "anime_season" } else { "season" };
    let episode_kind = if anime { "anime_episode" } else { "episode" };
    for link in links
        .iter()
        .filter(|l| l.source.as_deref() == Some("thexem") && l.relation == "season")
    {
        if let (Some(n), Some(id)) = (link.position, link.entity_id)
            && n > 0
            && !id.is_nil()
            && link.target.as_ref().is_some_and(|t| t.kind == season_kind)
        {
            claim(&mut seasons, n, id);
        }
    }
    let absolute_key = season_key(series, None);
    let continuous = season_key(series, Some(1));
    let mut identities = BTreeMap::new();
    for link in links
        .iter()
        .filter(|l| l.source.as_deref() == Some("thexem") && l.relation == "placement")
    {
        let episode = link.entity_id.filter(|id| !id.is_nil());
        if !link.target.as_ref().is_some_and(|t| t.kind == episode_kind) {
            continue;
        }
        let mut canonical = link.placements.iter().filter(|p| p.scheme == "thexem");
        let Some(p) = canonical.next() else { continue };
        let Ok(n) = p.episode.parse::<i32>() else {
            continue;
        };
        if p.season <= 0 || n <= 0 || canonical.next().is_some() {
            continue;
        }
        let slot = (p.season, n);
        if let Some(id) = episode {
            claim(&mut identities, slot, id);
        }
        if !ranges.is_empty() {
            continue;
        }
        let Some(&season) = seasons.get(&p.season) else {
            continue;
        };
        let target = Destination {
            slot,
            episode,
            season,
        };
        // Only the canonical absolute number spans all seasons. Other providers
        // can restart their absolute numbering with each new season.
        if let Some(abs) = p
            .absolute
            .as_deref()
            .and_then(|s| s.parse().ok())
            .filter(|n| *n > 0)
        {
            claim(&mut slots, episode_key(&absolute_key, abs), target);
            claim(&mut slots, episode_key(&continuous, abs), target);
        }
        for source in &link.placements {
            if source.season > 0
                && let Ok(number) = source.episode.parse::<i32>()
                && number > 0
            {
                let key = season_key(series, Some(source.season));
                claim(&mut slots, episode_key(&key, number), target);
            }
        }
    }
    // A series can publish its definitive ranges before each episode page exists.
    // Use those boundaries even when the episode has no provider UUID yet.
    let mut next = 1;
    for (offset, range) in ranges.iter().enumerate() {
        if range.season != offset as i32 + 1
            || range.first_episode != next
            || !(next..=10_000).contains(&range.last_episode)
        {
            return BTreeMap::new();
        }
        let canonical = season_key(series, Some(range.season));
        let season = range
            .entity_id
            .filter(|id| !id.is_nil())
            .or_else(|| seasons.get(&range.season).copied().flatten());
        for absolute in range.first_episode..=range.last_episode {
            let number = absolute - range.first_episode + 1;
            let slot = (range.season, number);
            let episode = identities.get(&slot).copied().flatten();
            let target = Destination {
                slot,
                episode,
                season,
            };
            claim(&mut slots, episode_key(&absolute_key, absolute), target);
            claim(&mut slots, episode_key(&continuous, absolute), target);
            claim(&mut slots, episode_key(&canonical, number), target);
        }
        next = range.last_episode + 1;
    }
    slots
}

// Absolute positions that the metadata service verified against the provider's
// own seasons.
fn published(anime: bool, links: &[Link]) -> BTreeMap<i32, Option<Destination>> {
    let season_kind = if anime { "anime_season" } else { "season" };
    let episode_kind = if anime { "anime_episode" } else { "episode" };
    let mut seasons = BTreeMap::new();
    for link in links.iter().filter(|l| l.relation == "season") {
        if let (Some(n), Some(id)) = (link.position, link.entity_id)
            && n > 0
            && !id.is_nil()
            && link.target.as_ref().is_some_and(|t| t.kind == season_kind)
        {
            claim(&mut seasons, n, id);
        }
    }
    let mut positions = BTreeMap::new();
    for link in links.iter().filter(|l| l.relation == "placement") {
        if !link.target.as_ref().is_some_and(|t| t.kind == episode_kind) {
            continue;
        }
        for p in &link.placements {
            if p.scheme == "heya_absolute"
                && let Ok(n) = p.episode.parse::<i32>()
                && let Some(absolute) = p.absolute.as_deref().and_then(|a| a.parse().ok())
                && let Some(&season) = seasons.get(&p.season)
            {
                let target = Destination {
                    slot: (p.season, n),
                    episode: link.entity_id.filter(|id| !id.is_nil()),
                    season,
                };
                claim(&mut positions, absolute, target);
            }
        }
    }
    positions
}

/// Episodes in season 1 of an anime series, or of that season, whose files
/// give only an absolute number.
pub(crate) async fn absolute_only(
    conn: &mut PgConnection,
    scope: Uuid,
) -> sqlx::Result<BTreeSet<Uuid>> {
    let files: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT e.id,f.path FROM entities s
         JOIN tv_seasons n ON n.id=s.id AND n.season_number=1
         JOIN tv_series tv ON tv.id=s.parent_id AND tv.anime
         JOIN entities e ON e.parent_id=s.id JOIN tv_episodes t ON t.id=e.id
         JOIN entity_files ef ON ef.entity_id=e.id
         JOIN library_files f ON f.id=ef.file_id AND f.class='primary' AND f.status<>'missing'
         WHERE (s.id=$1 OR s.parent_id=$1) AND t.absolute_number=t.episode_number",
    )
    .bind(scope)
    .fetch_all(conn)
    .await?;
    // One file that names the season is enough to keep its slot.
    let mut episodes = BTreeMap::new();
    for (id, path) in files {
        *episodes.entry(id).or_insert(true) &= crate::library::parse::absolute_only(&path);
    }
    Ok(episodes
        .into_iter()
        .filter_map(|(id, only)| only.then_some(id))
        .collect())
}

#[derive(sqlx::FromRow)]
struct Local {
    id: Uuid,
    parent_id: Uuid,
    entity_key: String,
    title: String,
    season: i32,
    number: i32,
    absolute: Option<i32>,
    protected: bool,
}

fn event(id: Uuid, parent: Uuid, kind: &str) -> CatalogEntity {
    CatalogEntity {
        id,
        parent_id: Some(parent),
        kind: kind.to_owned(),
    }
}

/// The caller has locked the verified series and its library after all remote reads.
pub(crate) async fn place_episodes(
    conn: &mut PgConnection,
    series: Uuid,
    links: &[Link],
    ranges: &[SeasonRange],
) -> Result<Vec<Binding>> {
    let (library, key, anime): (Uuid, String, bool) = sqlx::query_as(
        "SELECT e.library_id,e.entity_key,s.anime FROM entities e JOIN tv_series s ON s.id=e.id WHERE e.id=$1",
    ).bind(series).fetch_one(&mut *conn).await?;
    let slots = index(&key, anime, links, ranges);
    let positions = published(anime, links);
    if slots.is_empty() && positions.is_empty() {
        return Ok(Vec::new());
    }
    let bare = if positions.is_empty() {
        BTreeSet::new()
    } else {
        absolute_only(&mut *conn, series).await?
    };
    let episodes: Vec<Local> = sqlx::query_as(
        "SELECT e.id,e.parent_id,e.entity_key,e.title,s.season_number AS season,t.episode_number AS number,t.absolute_number AS absolute,
            (sm.season_order IS NOT NULL OR sm.review_choice_key IS NOT NULL OR sm.dismissed_fingerprint IS NOT NULL
             OR m.review_choice_key IS NOT NULL OR m.dismissed_fingerprint IS NOT NULL
             OR coalesce(m.match_state NOT IN ('ready','no_match'),false) OR coalesce(m.last_error='deleted',false)) AS protected
         FROM entities p JOIN tv_seasons s ON s.id=p.id JOIN entities e ON e.parent_id=p.id
         JOIN tv_episodes t ON t.id=e.id LEFT JOIN entity_metadata sm ON sm.entity_id=p.id
         LEFT JOIN entity_metadata m ON m.entity_id=e.id
         WHERE p.parent_id=$1 AND e.available ORDER BY e.id FOR UPDATE OF e",
    ).bind(series).fetch_all(&mut *conn).await?;
    let mut occupied = BTreeSet::new();
    let mut moves = Vec::new();
    for local in &episodes {
        let dest = match slots.get(&local.entity_key) {
            Some(slot) => *slot,
            None => local
                .absolute
                .filter(|_| bare.contains(&local.id))
                .and_then(|n| positions.get(&n).copied().flatten()),
        }
        .filter(|_| !local.protected);
        let slot = dest.map_or((local.season, local.number), |d| d.slot);
        if !occupied.insert(slot) {
            // Mixed source orders must never collapse two local files into one episode.
            return Ok(Vec::new());
        }
        if let Some(target) = dest {
            moves.push((local, target));
        }
    }
    if moves.is_empty() {
        return Ok(Vec::new());
    }
    let mut seasons = BTreeMap::new();
    let mut bindings = Vec::new();
    let mut affected = BTreeSet::from([series]);
    let mut events = Vec::new();
    let (mut ids, mut parents, mut numbers) = (Vec::new(), Vec::new(), Vec::new());
    for (local, target) in moves {
        let (season, number) = target.slot;
        let parent = match seasons.get(&season) {
            Some(&id) => id,
            None => {
                let label = format!("Season {season}");
                let (id, title, available): (Uuid, String, bool) = sqlx::query_as(
                    "WITH inserted AS (
                        INSERT INTO entities(library_id,entity_key,kind,parent_id,title,display_title,sort_title,search_terms,available)
                        VALUES ($1,$2,'season',$3,$4,$4,lower($4),heya_search_fold($4),false)
                        ON CONFLICT(library_id,entity_key) DO NOTHING RETURNING id,title,available
                     ) SELECT * FROM inserted UNION ALL
                     SELECT id,title,available FROM entities WHERE library_id=$1 AND entity_key=$2
                        AND kind='season' AND parent_id=$3",
                ).bind(library).bind(season_key(&key, Some(season))).bind(series).bind(label)
                    .fetch_one(&mut *conn).await?;
                sqlx::query("INSERT INTO tv_seasons(id,season_number) VALUES ($1,$2) ON CONFLICT(id) DO NOTHING")
                    .bind(id).bind(season).execute(&mut *conn).await?;
                if !available {
                    events.push((None, Some(event(id, series, "season"))));
                }
                if let Some(provider) = target.season {
                    bindings.push((id, title, provider));
                }
                seasons.insert(season, id);
                id
            }
        };
        if let Some(provider) = target.episode {
            bindings.push((local.id, local.title.clone(), provider));
        }
        if local.parent_id != parent || local.number != number {
            ids.push(local.id);
            parents.push(parent);
            numbers.push(number);
            affected.extend([parent, local.parent_id]);
            events.push((
                Some(event(local.id, local.parent_id, "episode")),
                Some(event(local.id, parent, "episode")),
            ));
        }
    }
    // A position that keeps its slot is not another episode order.
    if !slots.is_empty() || !ids.is_empty() {
        sqlx::query("UPDATE tv_series SET episode_order='thexem' WHERE id=$1 AND episode_order IS DISTINCT FROM 'thexem'")
        .bind(series).execute(&mut *conn).await?;
    }
    if !ids.is_empty() {
        sqlx::query(
            "UPDATE entities e SET parent_id=x.parent,changed_at=now()
            FROM unnest($1::uuid[],$2::uuid[]) x(id,parent) WHERE e.id=x.id",
        )
        .bind(&ids)
        .bind(parents)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "UPDATE tv_episodes t SET episode_number=x.number
            FROM unnest($1::uuid[],$2::integer[]) x(id,number) WHERE t.id=x.id",
        )
        .bind(ids)
        .bind(numbers)
        .execute(&mut *conn)
        .await?;
        let affected: Vec<_> = affected.into_iter().collect();
        project::refresh(conn, library, Some(&affected)).await?;
        sqlx::query("UPDATE entities SET changed_at=now() WHERE id=ANY($1)")
            .bind(&affected)
            .execute(&mut *conn)
            .await?;
        notify_catalog_batch(conn, library, events).await?;
    }
    Ok(bindings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(season: i32, first_episode: i32, last_episode: i32) -> SeasonRange {
        SeasonRange {
            entity_id: None,
            season,
            first_episode,
            last_episode,
            anidb_id: None,
            date: None,
            poster: None,
        }
    }

    #[test]
    fn published_ranges_work_before_episode_ids_are_available() {
        let ranges = [range(1, 1, 11), range(2, 12, 23)];
        let slots = index("86", true, &[], &ranges);
        let mapped = |season, episode| {
            let key = episode_key(&season_key("86", season), episode);
            slots.get(&key).copied().flatten().map(|dest| dest.slot)
        };
        assert_eq!(mapped(Some(1), 11), Some((1, 11)));
        assert_eq!(mapped(Some(1), 12), Some((2, 1)));
        assert_eq!(mapped(Some(2), 1), Some((2, 1)));
        assert_eq!(mapped(None, 23), Some((2, 12)));
        assert_eq!(mapped(Some(0), 1), None);
        assert_eq!(mapped(Some(1), 24), None);
    }

    #[test]
    fn invalid_ranges_do_not_publish_a_partial_order() {
        for start in [11, 13] {
            assert!(index("show", false, &[], &[range(1, 1, 11), range(2, start, 23)]).is_empty());
        }
    }
}
