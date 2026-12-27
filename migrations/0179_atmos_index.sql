-- no-transaction
-- The titles with Dolby Atmos, for the filter of each list.
CREATE INDEX CONCURRENTLY IF NOT EXISTS entities_atmos ON entities (library_id, kind, id)
    WHERE available AND atmos;
