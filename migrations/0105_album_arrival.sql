-- The newest album of every artist is read from the index alone. The old index
-- lacked the ID, so each album's row was read to leave hidden titles out.
SET LOCAL lock_timeout = '15s';
CREATE INDEX IF NOT EXISTS entities_album_arrival ON entities (library_id, kind, parent_id, added_at)
    INCLUDE (id) WHERE available AND kind = 'album';
DROP INDEX IF EXISTS entities_arrival;
