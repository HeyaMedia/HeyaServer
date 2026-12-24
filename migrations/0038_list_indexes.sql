-- Finding the items that share a record reads only this index.
CREATE INDEX IF NOT EXISTS entity_metadata_matched
    ON entity_metadata (provider_entity_key, entity_id) INCLUDE (kind)
    WHERE match_state = 'ready' AND provider_entity_key IS NOT NULL;

-- Songs by year follow the year of their album, which is that of its release.
CREATE INDEX IF NOT EXISTS entities_album_year
    ON entities (library_id, (coalesce(extract(year FROM release_date)::integer, year)) DESC NULLS LAST, id)
    WHERE available AND kind = 'album';

-- No query has used it.
DROP INDEX IF EXISTS entities_lossless;

-- An edited year goes into entities.year, where lists sort and filter by it.
-- `original` is the value to return to when the edit is removed.
ALTER TABLE entity_overrides ADD COLUMN original text;
UPDATE entity_overrides o SET original = e.year::text
FROM entities e WHERE e.id = o.entity_id AND o.key = 'year';
UPDATE entities e SET year = o.value::integer, changed_at = now()
FROM entity_overrides o
WHERE o.entity_id = e.id AND o.key = 'year' AND o.value ~ '^[1-9][0-9]{0,3}$';

-- Matching updates these rows all the time. An index alone can answer a query
-- only for pages that were vacuumed since their last change.
ALTER TABLE entities SET (autovacuum_vacuum_scale_factor = 0.01, autovacuum_analyze_scale_factor = 0.02);
ALTER TABLE entity_metadata SET (autovacuum_vacuum_scale_factor = 0.01, autovacuum_analyze_scale_factor = 0.02);
ANALYZE entities;
