-- How far the account is in each show that it began. The caller supplies
-- viewer(account_id,libraries). The counters are those of
-- `episode_progress.sql`, without the next episode: that needs every episode
-- in order, this only counts them.
-- The planner expects a few places where there can be tens of thousands, so
-- each is looked up on its own and nothing is compared row by row.
shows_places AS MATERIALIZED (
    SELECT g.*,s.library_id,
           -- Whether the account may see an episode that it began here. An
           -- episode has the library and the age of its season.
           s.library_id=ANY((SELECT libraries FROM viewer)::uuid[])
             -- The age limit, as `rights::age_open!` states it.
             AND coalesce(s.min_age,(SELECT age_unrated((SELECT account_id FROM viewer))))
                 <=(SELECT age_ceiling((SELECT account_id FROM viewer))) AS seen
    FROM (
        -- The condition is that of the index `entity_progress_watched`.
        SELECT p.season_id AS parent_id,count(*) FILTER (WHERE p.finished) AS done,
               max(p.updated_at) AS viewed,
               sum(CASE WHEN p.finished THEN 1.0::float8
                        ELSE coalesce((SELECT least(1.0,p.position::float8/e.duration_ms)
                            FROM entities e WHERE e.id=p.entity_id AND e.duration_ms>0),0.0) END) AS part
        FROM account_items p
        WHERE p.position_unit IS NOT NULL AND p.account_id=(SELECT account_id FROM viewer) AND p.position_unit='ms' AND NOT p.of_song
          AND (p.finished OR p.position>0 OR p.reading_progression>0)
          AND p.season_id IS NOT NULL
          AND p.entity_id NOT IN (SELECT id FROM entities WHERE kind='episode' AND NOT available)
        GROUP BY p.season_id OFFSET 0) g
    CROSS JOIN LATERAL (SELECT library_id,min_age FROM entities WHERE id=g.parent_id OFFSET 0) s
), shows_begun AS MATERIALIZED (
    SELECT r.id,r.library_id FROM (
        SELECT DISTINCT s.parent_id AS id
        FROM (SELECT DISTINCT parent_id FROM shows_places WHERE seen) a
        CROSS JOIN LATERAL (SELECT parent_id FROM entities
            WHERE id=a.parent_id AND available AND kind='season' OFFSET 0) s) b
    CROSS JOIN LATERAL (SELECT e.id,e.library_id FROM entities e JOIN entity_specs t ON t.kind='series' AND t.id=e.id
        WHERE e.id=b.id AND e.available OFFSET 0) r
), shows_counted AS MATERIALIZED (
    SELECT r.id AS root,s.id,s.library_id,s.number,s.total FROM shows_begun r
    CROSS JOIN LATERAL (
        SELECT s.id,s.library_id,ts.season_number AS number,
               c.episodes::bigint AS total
        FROM entities s JOIN entity_specs ts ON ts.kind='season' AND ts.id=s.id JOIN season_counts c ON c.season_id=s.id
        WHERE s.parent_id=r.id AND s.library_id=r.library_id AND s.kind='season' AND s.available
        OFFSET 0) s
    WHERE s.total>0
), shows_joined AS (
    -- Grouped and not joined, which reads both sides once whatever is expected.
    SELECT id,library_id,(array_agg(root) FILTER (WHERE root IS NOT NULL))[1] AS root,
           max(number) AS number,max(total) AS total,
           max(done) AS done,max(viewed) AS viewed,max(part) AS part
    FROM (
        SELECT id,library_id,root,number,total,
               NULL::bigint AS done,NULL::timestamptz AS viewed,NULL::float8 AS part FROM shows_counted
        UNION ALL
        SELECT parent_id,library_id,NULL,NULL,NULL,done,viewed,part FROM shows_places) u
    GROUP BY id,library_id
), shows_seasons AS (
    SELECT j.*,bool_or(number<>0) OVER (PARTITION BY root) AS regular
    FROM shows_joined j WHERE root IS NOT NULL
), episode_summary AS MATERIALIZED (
    -- Specials count only for a show that has nothing else.
    SELECT root,sum(total) AS total,coalesce(sum(done),0) AS watched,
           coalesce(sum(part),0)/sum(total)::float8 AS fraction,max(viewed) AS viewed
    FROM shows_seasons WHERE number<>0 OR NOT regular GROUP BY root
)
