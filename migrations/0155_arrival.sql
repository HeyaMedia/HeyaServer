-- When the storage made the file. The time of change is no arrival: other
-- programs set it to the day of release. Scans fill this in.
ALTER TABLE library_files ADD COLUMN created_at timestamptz;

-- Whether the name of a season only repeats its series, with or without a year.
CREATE FUNCTION heya_season_repeats(season text, series text) RETURNS boolean
LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT heya_search_fold(regexp_replace(season, '\s*\(\d{4}\)\s*$', ''))
         = heya_search_fold(regexp_replace(series, '\s*\(\d{4}\)\s*$', ''))
$$;

-- Such a season is called by its number, as the scan named it.
UPDATE entities e SET display_title=e.title, sort_title=heya_search_fold(e.title),
    changed_at=clock_timestamp()
FROM entities s
WHERE e.kind='season' AND s.id=e.parent_id AND e.display_title<>e.title
  AND heya_season_repeats(e.display_title, s.display_title)
  AND NOT heya_season_repeats(e.title, s.display_title)
  AND NOT EXISTS (SELECT FROM entity_overrides o WHERE o.entity_id=e.id AND o.key='title');
