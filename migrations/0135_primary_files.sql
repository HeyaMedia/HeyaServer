-- no-transaction
-- The server's file totals count the primary files of every library and look
-- each up among the linked files. In the order of the IDs, both are read from
-- indexes and merged.
CREATE INDEX CONCURRENTLY IF NOT EXISTS library_files_primaries ON library_files (id)
    INCLUDE (library_id, inspection_pending)
    WHERE class = 'primary' AND status <> 'missing';
