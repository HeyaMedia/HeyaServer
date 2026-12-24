-- The older indexes left out titles without a value. A list ends with those,
-- so it could not be read from them and sorted the whole library instead.
CREATE INDEX IF NOT EXISTS entities_by_duration
    ON entities (library_id, kind, duration_ms DESC NULLS LAST, id DESC) WHERE available;
CREATE INDEX IF NOT EXISTS entities_by_release
    ON entities (library_id, kind, release_date DESC NULLS LAST, id DESC) WHERE available;
DROP INDEX IF EXISTS entities_sort_duration;
DROP INDEX IF EXISTS entities_sort_release;
