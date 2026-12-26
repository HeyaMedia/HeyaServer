-- The caller supplies viewer(account_id) and granted roots(id, library_id, kind).
-- Select the next episode and calculate counters over exactly the same members.
season_scope AS (
    SELECT r.id AS root, s.id, s.library_id, ts.season_number AS number, r.kind,
           bool_or(ts.season_number <> 0) OVER (PARTITION BY r.id) AS regular
    FROM roots r
    JOIN entities s ON s.library_id=r.library_id AND s.kind='season' AND s.available
        AND ((r.kind='season' AND s.id=r.id) OR (r.kind IN ('series','tv','anime') AND s.parent_id=r.id))
    JOIN tv_seasons ts ON ts.id=s.id
    WHERE EXISTS (SELECT FROM entities e WHERE e.parent_id=s.id AND e.library_id=s.library_id
                    AND e.kind='episode' AND e.available)
), episodes_seen AS MATERIALIZED (
    -- The account's few places, read once instead of asked for each episode.
    -- A place at the start says nothing. The index `entity_progress_watched`.
    SELECT p.entity_id,p.finished,p.position,p.updated_at,p.continue_hidden
    FROM entity_progress p
    WHERE p.account_id=(SELECT account_id FROM viewer) AND p.position_unit='ms' AND NOT p.of_song
      AND (p.finished OR p.position>0 OR p.reading_progression>0)
), members AS (
    SELECT s.root, e.id, s.number AS season, te.episode_number AS number, e.duration_ms AS duration,
           coalesce(p.finished,false) AS done, coalesce(p.position,0) AS ms,
           -- A place to resume: see `resume_floor` in client.rs.
           coalesce(p.position,0)>=least(30000,coalesce(nullif(e.duration_ms,0)/20,30000)) AS placed,
           p.updated_at, p.continue_hidden
    FROM season_scope s
    JOIN entities e ON e.parent_id=s.id AND e.library_id=s.library_id AND e.kind='episode' AND e.available
    JOIN tv_episodes te ON te.id=e.id
    LEFT JOIN episodes_seen p ON p.entity_id=e.id
    WHERE s.kind='season' OR s.number <> 0 OR NOT s.regular
), ordered_members AS (
    SELECT m.*, lead(id) OVER (PARTITION BY root ORDER BY season,number,id) AS following
    FROM members m
), ranked_members AS (
    SELECT m.*, first_value(following) OVER (
        PARTITION BY root ORDER BY done DESC,updated_at DESC NULLS LAST,season DESC,number DESC,id DESC
    ) AS after_latest, bool_or(done) OVER (PARTITION BY root) AS has_finished
    FROM ordered_members m
), episode_summary AS MATERIALIZED (
    -- Without this, the planner computes every summary again for each episode.
    SELECT root, count(*) AS total, count(*) FILTER (WHERE done) AS watched,
           count(*) FILTER (WHERE NOT done AND ms>0) AS started,
           avg(CASE WHEN done THEN 1.0::float8 WHEN duration>0 THEN least(1.0,ms::float8/duration)
               ELSE 0.0 END) AS fraction,
           max(updated_at) FILTER (WHERE done OR ms>0) AS viewed,
           max(updated_at) FILTER (WHERE done OR placed) AS shelf_time,
           (array_agg(continue_hidden ORDER BY updated_at DESC,id)
               FILTER (WHERE done OR placed))[1] AS hidden,
           (array_agg(id ORDER BY done,
               CASE WHEN NOT done AND placed THEN updated_at END DESC NULLS LAST,
               (NOT done AND has_finished AND id=after_latest) DESC NULLS LAST,
               season, number, id))[1] AS next_id
    FROM ranked_members GROUP BY root
)
