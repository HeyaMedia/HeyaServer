-- After episode_progress.sql: the episodes of each root in order, over exactly
-- the members that its counters have. This reads every episode, so only what
-- walks through one show uses it.
members AS (
    SELECT s.root, e.id, s.number AS season, te.episode_number AS number
    FROM season_scope s
    JOIN entities e ON e.parent_id=s.id AND e.library_id=s.library_id AND e.kind='episode' AND e.available
    JOIN entity_specs te ON te.kind='episode' AND te.id=e.id
), ordered_members AS (
    SELECT m.*, lead(id) OVER (PARTITION BY root ORDER BY season,number,id) AS following
    FROM members m
)
