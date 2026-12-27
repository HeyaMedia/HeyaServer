-- The year of a record that came out earlier replaces the year of the folder.
-- Note the year from before, so that an undo puts it back. Rows from before
-- this migration have none, and there an undo leaves the year alone.
SET LOCAL lock_timeout = '15s';
ALTER TABLE metadata_undo ADD COLUMN year integer;
