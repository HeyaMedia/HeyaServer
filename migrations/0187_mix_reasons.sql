-- Why each song is in a mix: a code, and the names that stand in its sentence.
-- Null for the songs of a list that an older server drew.
SET LOCAL lock_timeout = '15s';

ALTER TABLE music_mix_songs ADD COLUMN reason text, ADD COLUMN reason_values text[];
