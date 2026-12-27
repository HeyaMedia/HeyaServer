-- Performers that no tag names, taken from the record that a song is matched to.
-- The server before this one may run. Give up rather than hold its writers up.
SET LOCAL lock_timeout = '15s';

-- The record that names the performer. NULL for one that the tags name.
ALTER TABLE music_credits ADD COLUMN record uuid;
-- The place among the performers of that record.
ALTER TABLE music_credits ADD COLUMN position integer;
