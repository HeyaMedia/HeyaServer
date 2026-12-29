-- The caller supplies viewer(account_id) and granted roots(id, library_id, kind).
-- Counters and the next episode of each. The counts of the seasons and the
-- account's places say most of it, so only the seasons that can hold the next
-- episode are read.
season_scope AS MATERIALIZED (
    SELECT * FROM (
        SELECT r.id AS root, s.id, s.library_id, ts.season_number AS number, r.kind, n.episodes AS total,
               bool_or(ts.season_number <> 0) OVER (PARTITION BY r.id) AS regular
        FROM roots r
        JOIN entities s ON s.library_id=r.library_id AND s.kind='season' AND s.available
            AND ((r.kind='season' AND s.id=r.id) OR (r.kind IN ('series','tv','anime') AND s.parent_id=r.id))
        JOIN entity_specs ts ON ts.kind='season' AND ts.id=s.id
        JOIN season_counts n ON n.season_id=s.id AND n.episodes>0) s
    WHERE s.kind='season' OR s.number <> 0 OR NOT s.regular
), account_places AS MATERIALIZED (
    -- Read once: the index `entity_progress_watched`.
    SELECT p.season_id, p.entity_id AS id, p.finished, p.position AS ms, p.updated_at, p.continue_hidden
    FROM account_items p
    WHERE p.position_unit IS NOT NULL AND p.account_id=(SELECT account_id FROM viewer) AND p.season_id IS NOT NULL
      AND p.position_unit='ms' AND NOT p.of_song AND (p.finished OR p.position>0 OR p.reading_progression>0)
), show_places AS MATERIALIZED (
    -- A place at the start says nothing. Few are not finished, and only those
    -- need the length of their episode.
    SELECT s.root, s.id AS season, s.number, p.id, p.finished, p.ms, p.updated_at, p.continue_hidden,
           CASE WHEN NOT p.finished THEN (SELECT e.duration_ms FROM entities e WHERE e.id=p.id) END AS duration
    FROM season_scope s JOIN account_places p ON p.season_id=s.id
    WHERE p.id NOT IN (SELECT id FROM entities WHERE kind='episode' AND NOT available)
), open_season AS MATERIALIZED (
    -- The first season with an episode that is not finished, or the first of all.
    -- Added up, not joined: the planner would compare every season with every one.
    SELECT DISTINCT ON (root) root, id FROM (
        SELECT root, id, number, sum(episodes)<=0 AS done FROM (
            SELECT root, id, number, total AS episodes FROM season_scope
            UNION ALL SELECT root, season, number, -1 FROM show_places WHERE finished) x
        GROUP BY root, id, number) y
    ORDER BY root, done, number, id
), shows_seen AS MATERIALIZED (
    SELECT root, count(*) FILTER (WHERE finished) AS watched,
           count(*) FILTER (WHERE NOT finished AND ms>0) AS started,
           coalesce(sum(least(1.0,ms::float8/duration)) FILTER (WHERE NOT finished AND duration>0),0) AS parts,
           max(updated_at) FILTER (WHERE finished OR ms>0) AS viewed,
           max(updated_at) FILTER (WHERE finished OR placed) AS shelf_time,
           (array_agg(continue_hidden ORDER BY updated_at DESC,id) FILTER (WHERE finished OR placed))[1] AS hidden,
           (array_agg(id ORDER BY updated_at DESC,number,id) FILTER (WHERE NOT finished AND placed))[1] AS resumed,
           -- Many can have one time, as when a whole show was marked.
           (array_agg(season ORDER BY updated_at DESC,number DESC) FILTER (WHERE finished))[1] AS last_season,
           max(updated_at) FILTER (WHERE finished) AS last_at
    -- A place to resume: see `resume_floor` in client.rs.
    FROM (SELECT p.*,ms>=least(30000,coalesce(nullif(duration,0)/20,30000)) AS placed FROM show_places p) p
    GROUP BY root
), episode_summary AS MATERIALIZED (
    SELECT t.root, t.total, coalesce(w.watched,0) AS watched, coalesce(w.started,0) AS started,
           (coalesce(w.watched,0)+coalesce(w.parts,0))/t.total AS fraction,
           w.viewed, w.shelf_time, w.hidden,
           coalesce(w.resumed,
             -- The one after the episode that was finished last.
             CASE WHEN w.watched<t.total THEN (
               SELECT f.id FROM (
                 SELECT ts.season_number AS season, te.episode_number AS number, e.id
                 FROM entities e JOIN entity_specs te ON te.kind='episode' AND te.id=e.id JOIN entity_specs ts ON ts.kind='season' AND ts.id=e.parent_id
                 WHERE e.parent_id=w.last_season AND e.kind='episode' AND e.available AND EXISTS (
                  SELECT FROM account_items p WHERE p.position_unit IS NOT NULL AND p.account_id=(SELECT account_id FROM viewer)
                  AND p.entity_id=e.id AND p.position_unit='ms' AND p.finished AND p.updated_at=w.last_at OFFSET 0)
                 ORDER BY te.episode_number DESC,e.id DESC LIMIT 1) l
               CROSS JOIN LATERAL (
                 SELECT e.id FROM (
                    (SELECT w.last_season AS id,l.season AS number)
                    UNION ALL
                    (SELECT id,number FROM season_scope WHERE root=t.root AND number>l.season ORDER BY number LIMIT 1)) s
                 CROSS JOIN LATERAL (SELECT e.id,te.episode_number AS number FROM entities e JOIN entity_specs te ON te.kind='episode' AND te.id=e.id
                    WHERE e.parent_id=s.id AND e.kind='episode' AND e.available OFFSET 0) e
                 WHERE (s.number,e.number,e.id)>(l.season,l.number,l.id)
                 ORDER BY s.number,e.number,e.id LIMIT 1) f
               WHERE NOT EXISTS (
                  SELECT FROM account_items p WHERE p.position_unit IS NOT NULL AND p.account_id=(SELECT account_id FROM viewer)
                  AND p.entity_id=f.id AND p.position_unit='ms' AND p.finished OFFSET 0)) END,
             -- The first one that is not finished, or of all.
             (SELECT e.id FROM entities e JOIN entity_specs te ON te.kind='episode' AND te.id=e.id
              WHERE e.parent_id=(SELECT id FROM open_season WHERE root=t.root) AND e.kind='episode' AND e.available
                AND (coalesce(w.watched,0)>=t.total OR NOT EXISTS (
                  SELECT FROM account_items p WHERE p.position_unit IS NOT NULL AND p.account_id=(SELECT account_id FROM viewer)
                  AND p.entity_id=e.id AND p.position_unit='ms' AND p.finished OFFSET 0))
              ORDER BY te.episode_number,e.id LIMIT 1)) AS next_id
    FROM (SELECT root,sum(total)::bigint AS total FROM season_scope GROUP BY root) t
    LEFT JOIN shows_seen w ON w.root=t.root
)
