-- The caller supplies viewer(account_id) and granted roots(id, library_id, kind).
-- Select the next episode and calculate counters over exactly the same members.
season_scope AS (
    SELECT r.id AS root, s.id, s.library_id, s.number, r.kind,
           bool_or(s.number IS DISTINCT FROM 0) OVER (PARTITION BY r.id) AS regular
    FROM roots r
    JOIN media_item s ON s.library_id=r.library_id AND s.kind='season' AND s.available
        AND ((r.kind='season' AND s.id=r.id) OR (r.kind IN ('tv','anime') AND s.parent_id=r.id))
    WHERE EXISTS (SELECT FROM browse_item b WHERE b.parent_id=s.id AND b.library_id=s.library_id AND b.kind='episode')
), members AS (
    SELECT s.root, e.id, s.number AS season, e.number, coalesce(b.duration_ms,b.runtime_ms) AS duration,
           coalesce(p.finished,false) AS done, coalesce(p.position,0) AS ms,
           p.updated_at, p.continue_hidden
    FROM season_scope s
    JOIN media_item e ON e.parent_id=s.id AND e.library_id=s.library_id AND e.kind='episode' AND e.available
    JOIN browse_item b ON b.id=e.id
    CROSS JOIN viewer v
    LEFT JOIN media_progress p ON p.item_id=e.id AND p.account_id=v.account_id
    WHERE s.kind='season' OR s.number IS DISTINCT FROM 0 OR NOT s.regular
), ordered_members AS (
    SELECT m.*, lead(id) OVER (PARTITION BY root ORDER BY season,number,id) AS following
    FROM members m
), ranked_members AS (
    SELECT m.*, first_value(following) OVER (
        PARTITION BY root ORDER BY done DESC,updated_at DESC NULLS LAST,season DESC,number DESC,id DESC
    ) AS after_latest, bool_or(done) OVER (PARTITION BY root) AS has_finished
    FROM ordered_members m
), episode_summary AS (
    SELECT root, count(*) AS total, count(*) FILTER (WHERE done) AS watched,
           count(*) FILTER (WHERE NOT done AND ms>0) AS started,
           avg(CASE WHEN done THEN 1.0::float8 WHEN duration>0 THEN least(1.0,ms::float8/duration)
               ELSE 0.0 END) AS fraction,
           max(updated_at) FILTER (WHERE done OR ms>0) AS viewed,
           max(updated_at) FILTER (WHERE done OR ms>=1000) AS shelf_time,
           (array_agg(continue_hidden ORDER BY updated_at DESC,id)
               FILTER (WHERE done OR ms>=1000))[1] AS hidden,
           (array_agg(id ORDER BY done,
               CASE WHEN NOT done AND ms>=1000 THEN updated_at END DESC NULLS LAST,
               (NOT done AND has_finished AND id=after_latest) DESC NULLS LAST,
               season, number, id))[1] AS next_id
    FROM ranked_members GROUP BY root
)
