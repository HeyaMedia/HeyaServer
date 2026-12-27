-- no-transaction
-- The titles with HDR10+, for the filter of each list.
CREATE INDEX CONCURRENTLY IF NOT EXISTS entities_hdr10_plus ON entities (library_id, kind, id)
    WHERE available AND hdr10_plus;
