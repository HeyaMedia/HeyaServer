-- no-transaction
-- The titles with Dolby Vision, for the filter of each list.
CREATE INDEX CONCURRENTLY IF NOT EXISTS entities_dolby_vision ON entities (library_id, kind, id)
    WHERE available AND dolby_vision;
