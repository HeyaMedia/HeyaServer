-- The account's history is usually much smaller than its library. Collapse
-- activity from every season, including specials, before selecting titles.
WITH activity AS (
    SELECT CASE WHEN b.kind='episode' THEN season.parent_id ELSE b.id END AS id,
           max(p.updated_at) AS touched
    FROM media_progress p
    JOIN browse_item b ON b.id=p.item_id
    LEFT JOIN browse_item season ON b.kind='episode' AND season.id=b.parent_id
        AND season.library_id=b.library_id AND season.kind='season'
    WHERE p.account_id=$1 AND b.library_id=ANY($2)
      AND (p.finished OR p.position>0 OR p.reading_state->'active'='true'::jsonb)
      AND b.kind IN ('movie','episode','book')
    GROUP BY 1
), candidates AS (
    SELECT b.id,b.genres,b.rating,b.added_at
    FROM browse_item b
    WHERE b.library_id=ANY($2) AND b.kind=ANY($3)
      AND NOT EXISTS (SELECT FROM activity a WHERE a.id=b.id)
)
