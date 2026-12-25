-- The reading of the directory goes on here after a restart.
ALTER TABLE radio_directory ADD COLUMN position integer NOT NULL DEFAULT 0;
