-- An album and a song are of the year of their first release. Tags of files name
-- the year of the edition at hand. No song came out after its album. A later
-- year than that of the tags proves nothing. A year that a person set stays.
UPDATE entities e SET year = w.year, changed_at = now()
FROM (
    SELECT t.id, extract(year FROM least(t.release_date, a.release_date))::integer AS year
    FROM entities t LEFT JOIN entities a ON a.id = t.parent_id AND t.kind = 'track'
    WHERE t.kind IN ('album', 'track') AND t.release_date IS NOT NULL
) w
WHERE e.id = w.id AND (e.year IS NULL OR e.year > w.year)
    AND NOT EXISTS (SELECT FROM entity_overrides o WHERE o.entity_id = e.id AND o.key = 'year');
