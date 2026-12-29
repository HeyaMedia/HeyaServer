-- An account can have tens of thousands of places. They are grouped by season
-- first, so that each season is looked up once and not for each episode. Collapse
-- activity from every season, including specials, before selecting titles.
-- A null account ($1) counts every account's activity.
WITH places AS MATERIALIZED (
    SELECT p.season_id AS season,NULL::uuid AS title,max(p.updated_at) AS touched
    FROM account_items p
    WHERE p.position_unit IS NOT NULL AND ($1::uuid IS NULL OR p.account_id=$1) AND NOT p.of_song AND p.season_id IS NOT NULL
      AND (p.finished OR p.position>0 OR p.reading_progression>0)
      AND p.entity_id NOT IN (SELECT id FROM entities WHERE kind='episode' AND NOT available)
    GROUP BY p.season_id
    UNION ALL
    SELECT NULL,b.id,max(p.updated_at)
    FROM (SELECT * FROM account_items WHERE position_unit IS NOT NULL) p CROSS JOIN LATERAL (SELECT id FROM entities
        WHERE id=p.entity_id AND available AND library_id=ANY($2)
          AND kind IN ('movie','book') OFFSET 0) b
    WHERE ($1::uuid IS NULL OR p.account_id=$1) AND NOT p.of_song AND p.season_id IS NULL
      AND (p.finished OR p.position>0 OR p.reading_progression>0)
    GROUP BY b.id
), activity AS (
    SELECT coalesce(p.title,s.parent_id) AS id,max(p.touched) AS touched
    FROM places p LEFT JOIN LATERAL (SELECT parent_id FROM entities
        WHERE id=p.season AND available AND kind='season' AND library_id=ANY($2) OFFSET 0) s ON true
    GROUP BY 1
), candidates AS (
    SELECT b.id,b.rating,b.added_at
    FROM entities b
    WHERE b.available AND b.library_id=ANY($2) AND b.kind=ANY($3)
      -- The age limit, as `rights::age_open!` states it.
      AND ($1::uuid IS NULL
           OR coalesce(b.min_age,(SELECT age_unrated($1)))<=(SELECT age_ceiling($1)))
      AND NOT EXISTS (SELECT FROM activity a WHERE a.id=b.id)
)
