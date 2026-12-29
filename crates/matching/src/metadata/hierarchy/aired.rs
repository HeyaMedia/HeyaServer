//! Cross-check TVDB's aired order independently of TMDb season numbering.
use super::{Binding, Link, Result, Tx, Uuid, resolve::episode_title};
use std::collections::BTreeMap;

pub(super) mod titled;

/// The files whose sidecar states a TVDB episode, and the matches by number
/// that give way to them.
#[derive(Default)]
pub(super) struct Stated {
    pub(super) bindings: Vec<Binding>,
    /// Automatic matches to an episode that another file states, held by files
    /// that state another one.
    pub(super) released: Vec<Uuid>,
    /// Records that a match by number must not give to a file.
    pub(super) proof: titled::Proof,
}

#[derive(sqlx::FromRow)]
struct Claim {
    id: Uuid,
    title: String,
    shown: String,
    tvdb: String,
    target: Uuid,
    current: Option<Uuid>,
}

/// The TVDB ID of the episode that a link gives TVDB's place for. A published
/// link has no source and names its target by TMDb, with TVDB's ID beside it.
pub(super) fn identity(link: &Link) -> Option<&str> {
    let target = link.target.as_ref()?;
    if !matches!(link.relation.as_str(), "placement" | "episode")
        || !matches!(link.source.as_deref(), None | Some("tvdb"))
        || !matches!(target.kind.as_str(), "episode" | "anime_episode")
        || !link.placements.iter().any(|p| p.scheme == "tvdb")
    {
        return None;
    }
    let id = match link.external_ids.get("tvdb") {
        Some(id) => id,
        None if target.scheme == "tvdb" => &target.value,
        None => return None,
    };
    id.parse::<u64>().is_ok_and(|n| n > 0).then_some(id)
}

/// A title as one file and one record can spell it: "Lookin'" is "Looking".
fn spelled(title: &str) -> String {
    let words: Vec<_> = title
        .split_whitespace()
        .map(|word| {
            let word = word.trim_end_matches([',', '.', '!', '?', ':', ';', ')']);
            match word
                .strip_suffix("in'")
                .or_else(|| word.strip_suffix("in’"))
            {
                Some(start) => format!("{start}ing"),
                None => word.to_owned(),
            }
        })
        .collect();
    episode_title(&words.join(" "))
}

/// The title is one of another episode of the series, and not of `target`.
fn names_another(links: &[Link], target: Uuid, title: &str) -> bool {
    let title = spelled(title);
    if title
        .strip_prefix("episode ")
        .is_some_and(|number| number.parse::<u32>().is_ok())
    {
        return false;
    }
    let mut another = false;
    for link in links.iter().filter(|link| identity(link).is_some()) {
        let mut names = std::iter::once(&link.title).chain(link.titles.values());
        if names.any(|name| spelled(name) == title) {
            if link.entity_id == Some(target) {
                return false;
            }
            another = true;
        }
    }
    another
}

/// An ID that a file states beats a place counted by number, also where the
/// number matched first.
///
/// The episode ID and its TVDB place must come from the same link. A TheXEM
/// link is a crosswalk and is not read.
pub(super) async fn extend(
    tx: &mut Tx<'_>,
    series: Uuid,
    language: &str,
    links: &[Link],
) -> Result<Stated> {
    let mut slots = BTreeMap::new();
    let mut positions = BTreeMap::new();
    for link in links {
        let (Some(tvdb), Some(target), Some(id)) = (identity(link), &link.target, link.entity_id)
        else {
            continue;
        };
        if id.is_nil() {
            continue;
        }
        for p in &link.placements {
            let Ok(n) = p.episode.parse::<i32>() else {
                continue;
            };
            if p.scheme != "tvdb" || p.season < 0 || n < 1 {
                continue;
            }
            let slot = (p.season, n);
            let identity = (id, tvdb, target.kind == "anime_episode");
            slots
                .entry(slot)
                .and_modify(|old| {
                    if *old != Some(identity) {
                        *old = None;
                    }
                })
                .or_insert(Some(identity));
            positions
                .entry(id)
                .and_modify(|old| {
                    if *old != Some(slot) {
                        *old = None;
                    }
                })
                .or_insert(Some(slot));
        }
    }
    let (mut seasons, mut numbers, mut keys, mut targets, mut anime) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (slot, identity) in slots {
        let Some((id, key, animated)) = identity else {
            continue;
        };
        if positions[&id] != Some(slot) {
            continue;
        }
        seasons.push(slot.0);
        numbers.push(slot.1);
        keys.push(key);
        targets.push(id);
        anime.push(animated);
    }
    if targets.is_empty() {
        let mut stated = Stated::default();
        titled::extend(tx, series, language, links, &mut stated).await?;
        return Ok(stated);
    }
    // Use the scanner's file association and typed NFO fields. Reject shared
    // files, conflicting sidecars, alternate orders and matches made by hand.
    let claims: Vec<Claim> = sqlx::query_as(
        "WITH slots AS MATERIALIZED (
            SELECT * FROM unnest($2::int[], $3::int[], $4::text[], $5::uuid[], $6::bool[])
              AS v(season,number,tvdb,target,anime)
         ), local AS MATERIALIZED (
            SELECT e.id,e.title,e.display_title AS shown,e.library_id,m.provider_entity_key AS current,
                   v.season,v.number,v.tvdb,v.target,root.anime FROM entities p
            JOIN entity_specs root ON root.kind='series' AND root.id=p.parent_id
            JOIN entities e ON e.parent_id=p.id AND e.available
            JOIN tvdb_episodes ep ON ep.id=e.id
            JOIN slots v ON v.season=ep.season AND v.number=ep.number
            LEFT JOIN entity_metadata pm ON pm.entity_id=p.id
            LEFT JOIN entity_metadata m ON m.entity_id=e.id
            WHERE p.parent_id=$1 AND p.available AND e.library_id=p.library_id
              AND pm.season_order IS NULL AND pm.review_choice_key IS NULL AND pm.dismissed_fingerprint IS NULL
              AND pm.last_error IS DISTINCT FROM 'binding_conflict'
              AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
              -- A finished search keeps its key; only a running one is left alone.
              AND (m.lookup_request_key IS NULL OR m.match_state IN ('ready','no_match'))
              AND m.refresh_request_key IS NULL AND m.season_order IS NULL
              AND (m.entity_id IS NULL OR m.match_state='ready'
                OR (m.match_state='no_match' AND m.provider_entity_key IS NULL AND m.last_error IS NULL))
              -- A record that states the same ID is that episode already.
              AND (m.provider_entity_key IS NULL OR m.provider_entity_key=v.target
                OR NOT EXISTS (SELECT FROM entity_fields own WHERE own.field_type='detail' AND own.entity_id=e.id
                    AND own.key='tvdb' AND own.ordinal>=10000 AND own.value=v.tvdb))
         ), evidence AS (
            SELECT l.id,l.title,l.shown,l.tvdb,l.target,l.current FROM local l JOIN entity_files ef ON ef.entity_id=l.id
            JOIN library_files f ON f.id=ef.file_id AND f.status='ok' AND f.class='primary'
              AND NOT f.rescan_needed AND NOT f.inspection_pending
              -- A conflict is about the name or year of the show, which the
              -- ID from that show's own list answers.
              AND (f.last_error IS NULL OR f.last_error='sidecar_conflict'
                OR (l.anime AND f.last_error='sidecar_unverified'))
            JOIN library_files n ON n.primary_file_id=f.id AND n.library_path_id=f.library_path_id
              AND n.path=left(f.path,length(f.path)-strpos(reverse(f.path),'.'))||'.nfo'
              AND n.class='sidecar' AND n.status='ok' AND n.last_error IS NULL
              AND NOT n.rescan_needed AND NOT n.inspection_pending
            JOIN file_details d ON d.file_id=n.id AND d.ordinal=0
              AND d.key IN ('nfo_tvdb','nfo_kind','nfo_episode','nfo_season')
            WHERE NOT EXISTS (SELECT FROM entity_files a JOIN entities other ON other.id=a.entity_id
                 WHERE a.file_id=f.id AND a.entity_id<>l.id AND other.available AND other.kind='episode')
              AND NOT EXISTS (SELECT FROM entity_files a JOIN library_files other ON other.id=a.file_id
                 WHERE a.entity_id=l.id AND a.file_id<>f.id AND other.class='primary' AND other.status='ok')
              AND NOT EXISTS (SELECT FROM entity_fields claim WHERE claim.field_type='detail' AND claim.entity_id=l.id
                 AND claim.key='tvdb' AND claim.ordinal<10000 AND claim.value<>l.tvdb)
            GROUP BY l.id,l.title,l.shown,l.current,l.target,l.tvdb,l.number,l.season,l.anime,n.id
            HAVING count(*) FILTER (WHERE d.key<>'nfo_episode')=3 AND (l.anime OR count(*)=4) AND bool_and(d.value=CASE d.key WHEN 'nfo_tvdb' THEN l.tvdb
                WHEN 'nfo_season' THEN l.season::text WHEN 'nfo_episode' THEN l.number::text
                WHEN 'nfo_kind' THEN 'episodedetails' END)
         ) SELECT id,title,shown,tvdb,target,current
           FROM (SELECT *,count(*) OVER (PARTITION BY target) AS uses FROM evidence) c
           WHERE uses=1",
    ).bind(series).bind(seasons).bind(numbers).bind(keys).bind(targets).bind(anime)
        .fetch_all(&mut **tx).await?;
    // Another record with the file's own title is the same episode.
    let claims: Vec<_> = claims
        .into_iter()
        .filter(|claim| {
            claim.current.is_none_or(|current| current == claim.target)
                || episode_title(&claim.shown) != episode_title(&claim.title)
        })
        .collect();
    // A file that has the title of another episode contradicts the ID that it
    // states, and stays as it is. A number for a title names no episode.
    let claims: Vec<_> = claims
        .into_iter()
        .filter(|claim| {
            claim.current == Some(claim.target) || !names_another(links, claim.target, &claim.title)
        })
        .collect();
    // Who holds the episodes that a file is to move to. A holder gives way only
    // if the match was automatic, its file holds one episode and states another
    // ID, and the record's title is not the file's own. The records lead: a library has far more episodes than there are
    // records to look for.
    let wanted: Vec<Uuid> = claims
        .iter()
        .filter(|claim| claim.current != Some(claim.target))
        .map(|claim| claim.target)
        .collect();
    let holders: Vec<(Uuid, Uuid, String, String, bool, Vec<String>)> = if wanted.is_empty() {
        Vec::new()
    } else {
        sqlx::query_as(
            "WITH held AS MATERIALIZED (
            SELECT m.entity_id,m.provider_entity_key,
                   m.match_state='ready' AND m.review_choice_key IS NULL
                     AND m.dismissed_fingerprint IS NULL AND m.refresh_request_key IS NULL
                     AND m.season_order IS NULL AS automatic
            FROM entity_metadata m WHERE m.provider_entity_key=ANY($2)
         )
         SELECT h.entity_id,h.provider_entity_key,e.title,e.display_title,
                h.automatic AND NOT EXISTS (SELECT FROM entity_files a JOIN entity_files b
                    ON b.file_id=a.file_id AND b.entity_id<>a.entity_id
                    WHERE a.entity_id=h.entity_id),
                ARRAY(SELECT d.value FROM entity_files a
                    JOIN library_files n ON n.primary_file_id=a.file_id AND n.class='sidecar'
                    JOIN file_details d ON d.file_id=n.id AND d.ordinal=0 AND d.key='nfo_tvdb'
                    WHERE a.entity_id=h.entity_id)
         FROM held h CROSS JOIN LATERAL (
            SELECT e.title,e.display_title FROM entities e WHERE e.id=h.entity_id AND e.available
              AND e.library_id=(SELECT library_id FROM entities WHERE id=$1) OFFSET 0
         ) e",
        )
        .bind(series)
        .bind(wanted)
        .fetch_all(&mut **tx)
        .await?
    };
    let mut stated = Stated::default();
    for claim in claims {
        let mut others = holders.iter().filter(|(id, held, ..)| {
            claim.current != Some(claim.target) && *held == claim.target && *id != claim.id
        });
        if others.clone().any(|(_, _, title, shown, gives_way, ids)| {
            !gives_way
                || ids.is_empty()
                || ids.contains(&claim.tvdb)
                || episode_title(shown) == episode_title(title)
        }) {
            continue;
        }
        stated
            .released
            .extend(others.by_ref().map(|holder| holder.0));
        stated.bindings.push(Binding {
            local_id: claim.id,
            title: claim.title,
            entity_id: claim.target,
            language: language.to_owned(),
            confirms_artist: false,
            preview: Vec::new(),
        });
    }
    titled::extend(tx, series, language, links, &mut stated).await?;
    Ok(stated)
}

#[cfg(test)]
mod tests {
    use super::{Link, identity};

    /// The page that the metadata service wrote in its own test of these links.
    #[test]
    fn a_published_placement_gives_the_tvdb_id() {
        let page: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../tests/fixtures/placement_links.json"
        ))
        .unwrap();
        let links: Vec<Link> = serde_json::from_value(page["links"].clone()).unwrap();
        let found: Vec<_> = links.iter().filter_map(identity).collect();
        assert_eq!(links.len(), 5);
        assert_eq!(found.len(), 5, "{found:?}");
        assert!(found.contains(&"298001"), "{found:?}");
    }
}
