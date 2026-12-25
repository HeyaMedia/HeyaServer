-- The account's history is usually much smaller than its library. Collapse
-- activity from every season, including specials, before selecting titles.
-- A null account ($1) counts every account's activity.
WITH activity AS (
    SELECT CASE WHEN b.kind='episode' THEN season.parent_id ELSE b.id END AS id,
           max(p.updated_at) AS touched
    FROM entity_progress p
    JOIN entities b ON b.id=p.entity_id AND b.available
    LEFT JOIN entities season ON b.kind='episode' AND season.id=b.parent_id
        AND season.available AND season.kind='season'
    WHERE ($1::uuid IS NULL OR p.account_id=$1) AND b.library_id=ANY($2)
      AND NOT p.of_song
      AND (p.finished OR p.position>0 OR p.reading_progression>0)
      AND b.kind IN ('movie','episode','book')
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
