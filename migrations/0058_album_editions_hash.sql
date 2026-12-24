-- The hash of the editions an album was judged against, so that the metadata
-- service can answer that nothing changed.
ALTER TABLE album_editions ADD COLUMN editions_hash text;
