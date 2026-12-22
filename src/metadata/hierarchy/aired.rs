//! Cross-check TVDB's aired order independently of TMDb season numbering.
use super::{Binding, Link, Result, Tx, Uuid};
use std::collections::{BTreeMap, BTreeSet};

/// The episode claim and its placement must come from the same TVDB link.
/// A TheXEM placement on a TMDb target is a crosswalk, not a TVDB ID.
pub(super) async fn extend(
    tx: &mut Tx<'_>,
    series: Uuid,
    language: &str,
    links: &[Link],
    bindings: &mut Vec<Binding>,
) -> Result<()> {
    let mut slots = BTreeMap::new();
    let mut positions = BTreeMap::new();
    for link in links {
        let (Some(target), Some(id)) = (&link.target, link.entity_id) else {
            continue;
        };
        if !matches!(link.relation.as_str(), "placement" | "episode")
            || link.source.as_deref() != Some("tvdb")
            || target.scheme != "tvdb"
            || !matches!(target.kind.as_str(), "episode" | "anime_episode")
            || id.is_nil()
            || !target.value.parse::<u64>().is_ok_and(|n| n > 0)
        {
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
            let identity = (id, target.value.as_str(), target.kind == "anime_episode");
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
    let reserved: BTreeSet<_> = bindings.iter().map(|b| b.entity_id).collect();
    let (mut seasons, mut numbers, mut keys, mut targets, mut anime) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (slot, identity) in slots {
        let Some((id, key, animated)) = identity else {
            continue;
        };
        if positions[&id] != Some(slot) || reserved.contains(&id) {
            continue;
        }
        seasons.push(slot.0);
        numbers.push(slot.1);
        keys.push(key);
        targets.push(id);
        anime.push(animated);
    }
    if targets.is_empty() {
        return Ok(());
    }
    // Use the scanner's file association and typed NFO fields. Reject shared
    // files, conflicting sidecars, alternate orders, and already occupied IDs.
    let rows: Vec<(Uuid, String, Uuid)> = sqlx::query_as(
        "WITH slots AS MATERIALIZED (
            SELECT * FROM unnest($2::int[], $3::int[], $4::text[], $5::uuid[], $6::bool[])
              AS v(season,number,tvdb,target,anime)
         ), local AS MATERIALIZED (
            SELECT e.id,e.title,e.library_id,v.* FROM entities p
            JOIN tv_series root ON root.id=p.parent_id
            JOIN tv_seasons sn ON sn.id=p.id JOIN entities e ON e.parent_id=p.id AND e.available
            JOIN tv_episodes ep ON ep.id=e.id
            JOIN slots v ON v.season=sn.season_number AND v.number=ep.episode_number AND v.anime=root.anime
            LEFT JOIN entity_metadata pm ON pm.entity_id=p.id
            LEFT JOIN entity_metadata m ON m.entity_id=e.id
            WHERE p.parent_id=$1 AND p.available AND e.library_id=p.library_id
              AND pm.season_order IS NULL AND pm.review_choice_key IS NULL AND pm.dismissed_fingerprint IS NULL
              AND pm.last_error IS DISTINCT FROM 'binding_conflict'
              AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
              AND m.lookup_request_key IS NULL AND m.refresh_request_key IS NULL AND m.season_order IS NULL
              AND (m.entity_id IS NULL OR (m.match_state='no_match' AND m.provider_entity_key IS NULL AND m.last_error IS NULL)
                OR (m.match_state='ready' AND (m.provider_entity_key=v.target OR (m.document_key IS NULL
                    AND m.last_error IN ('identity_conflict','not_cached','queue_full')))))
              AND NOT EXISTS (SELECT FROM entity_metadata used JOIN entities other ON other.id=used.entity_id
                  WHERE used.provider_entity_key=v.target AND other.id<>e.id
                    AND other.available AND other.library_id=e.library_id)
         ), evidence AS (
            SELECT l.id,l.title,l.target FROM local l JOIN entity_files ef ON ef.entity_id=l.id
            JOIN library_files f ON f.id=ef.file_id AND f.status='ok' AND f.class='primary'
              AND NOT f.rescan_needed AND NOT f.inspection_pending
              AND (f.last_error IS NULL OR (l.anime
                AND f.last_error IN ('sidecar_unverified','sidecar_conflict')))
            JOIN library_files n ON n.primary_file_id=f.id AND n.library_path_id=f.library_path_id
              AND n.path=left(f.path,length(f.path)-strpos(reverse(f.path),'.'))||'.nfo'
              AND n.class='sidecar' AND n.status='ok' AND n.last_error IS NULL
              AND NOT n.rescan_needed AND NOT n.inspection_pending
            JOIN library_files_details d ON d.file_id=n.id AND d.ordinal=0
              AND d.key IN ('nfo_tvdb','nfo_kind','nfo_episode','nfo_season')
            WHERE NOT EXISTS (SELECT FROM entity_files a JOIN entities other ON other.id=a.entity_id
                 WHERE a.file_id=f.id AND a.entity_id<>l.id AND other.available AND other.kind='episode')
              AND NOT EXISTS (SELECT FROM entity_files a JOIN library_files other ON other.id=a.file_id
                 WHERE a.entity_id=l.id AND a.file_id<>f.id AND other.class='primary' AND other.status='ok')
              AND NOT EXISTS (SELECT FROM entities_details claim WHERE claim.entity_id=l.id
                 AND claim.key='tvdb' AND claim.ordinal<10000 AND claim.value<>l.tvdb)
            GROUP BY l.id,l.title,l.target,l.tvdb,l.number,l.season,l.anime,n.id
            HAVING count(*) FILTER (WHERE d.key<>'nfo_episode')=3 AND (l.anime OR count(*)=4) AND bool_and(d.value=CASE d.key WHEN 'nfo_tvdb' THEN l.tvdb
                WHEN 'nfo_season' THEN l.season::text WHEN 'nfo_episode' THEN l.number::text
                WHEN 'nfo_kind' THEN 'episodedetails' END)
         ) SELECT id,title,target FROM (SELECT *,count(*) OVER (PARTITION BY target) AS uses FROM evidence) c
           WHERE uses=1",
    ).bind(series).bind(seasons).bind(numbers).bind(keys).bind(targets).bind(anime)
        .fetch_all(&mut **tx).await?;
    for (local_id, title, entity_id) in rows {
        bindings.push(Binding {
            local_id,
            title,
            entity_id,
            language: language.to_owned(),
            confirms_artist: false,
            preview: Vec::new(),
        });
    }
    Ok(())
}
